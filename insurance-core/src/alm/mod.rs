//! Asset-Liability Management (ALM) orchestration module.
//!
//! Runs liabilities and assets together at monthly timesteps with feedback
//! between them. The credited rate for month N comes from month N-1's ending
//! asset state. Each month, liability cash flows flow into assets for
//! reinvestment, liquidation, and rebalancing.
//!
//! # 6-Phase Monthly Loop
//!
//! For each month, for each block:
//!
//! 1. **Credited Rate**: Determine via the block's `CreditedRateStrategy`
//! 2. **Step Liabilities**: Run all policies one month forward
//! 3. **Process Cash Flows**: Aggregate net flows into the asset portfolio
//! 4. **Month-End Valuation**: Mark portfolio to market
//! 5. **Reserves** (periodic): Inner-loop reserve calculations at configured frequency
//! 6. **Earned Rate + Record Results**: Capture block-month summary
//!
//! Months are sequential (credited rate dependency), but blocks within a month
//! and policies within a block are parallelizable via Rayon.

pub mod accounting_bridge;
pub mod accounting_reconciliation;
pub mod asset_model;
pub mod asset_reconciliation;
pub mod asset_scaling;
pub mod assurance_timing;
pub mod block_adjustments;
pub mod block_product;
pub mod bond_portfolio;
mod carry;
pub mod cash_flow_aggregator;
pub mod contract_value;
pub mod credit_spread;
pub mod credited_rate;
pub mod derived_reserve;
pub mod direction_change;
mod duration;
pub mod events;
pub mod features;
pub mod gpvad_block;
mod hedging;
pub mod holdings;
mod indexed_inner_loop;
mod inner_loop;
pub mod inner_loop_init;
pub mod krd_optimizer;
pub mod liability_step;
pub mod logging_handler;
pub mod mbs;
mod policy_loan;
pub mod population;
pub mod reinsurance;
pub(crate) mod reinsurance_reconciliation;
pub mod reinvestment;
pub mod reserve_backstops;
mod reserve_coverage;
pub mod reserve_dispatch;
mod run_state;
pub mod scenario_reserve;
pub mod scenario_runner;
mod stochastic_dispatch;
pub mod swap;
#[cfg(test)]
pub(crate) mod test_fixtures;
pub mod transaction_generator;
pub mod types;
mod va_inner_loop;
mod validation;
pub mod valuation;
pub mod yield_curve;

pub use accounting_bridge::{
    AlmAccountingConfig, AlmAccountingError, prepare_transactions_with_chart,
};
pub use accounting_reconciliation::{
    AlmAccountingReconciliationOptions, build_alm_accounting_input,
    build_mappings_from_product_config, reconcile_alm_accounting,
    reconcile_alm_accounting_with_evidence, reconcile_multi_scenario_alm_accounting,
};
// PreparedTransactions and PostingSummary are now defined in projection_accounting_bridge
pub use crate::projection_accounting_bridge::{PostingSummary, PreparedTransactions};
pub use asset_model::{AssetModel, SimpleAssetModel};
pub use asset_scaling::{
    AssetScalingMethod, ScalingInput, ScalingResult, compute_scaling, scale_portfolio,
};
pub use assurance_timing::{
    AssuranceComponentTimings, ComponentTimer, ComponentTiming, CpuTimeSample,
    FamilyAssuranceTiming, RetainedEvidence, drop_evidence_in_parallel,
};
pub use block_adjustments::{
    BlockAdjustments, ExpenseAdjustment, ReserveAdjustment, ScheduleEntry,
};
pub use block_product::{
    ACCOUNT_VALUE_BASIS, BlockProduct, DeferredAnnuityBlockProduct, FixedBlockProduct,
    FixedReserveSchedule, IswlBlockProduct, IswlReserveSchedule, ParWlBlockProduct, ParWlReserve,
    ParWlReserveSchedule, accumulate_account_value_liability, accumulate_fixed_reserves,
    accumulate_iswl_reserves, accumulate_par_wl_reserves, accumulate_par_wl_reserves_and_levels,
    fixed_monthly_period, fixed_reserve_for, fixed_reserve_for_checked, fixed_reserve_schedule_key,
    iswl_guaranteed_cash_value_in_force, iswl_monthly_period, iswl_policy_reserve,
    par_wl_block_levels, par_wl_expense, par_wl_monthly_period, par_wl_opening_liabilities,
    par_wl_policy_reserve, schedules_have_cohort_keys,
};
pub use bond_portfolio::{BondHolding, BondPortfolioAssetModel, ReinvestmentAllocation};
pub use cash_flow_aggregator::{
    aggregate_block_and_by_product, aggregate_cash_flows, aggregate_cash_flows_from,
};
pub use credit_spread::{CreditSpreadTable, GradedCreditSpreads, GradingMethod, NaicRating};
pub use credited_rate::{
    Capped, CreditedRateContext, CreditedRateStrategy, CreditedRateStrategySpec, DeclaredSchedule,
    EarnedMinusSpread, FloorWrapped, IndexLinked, NewMoneyProductConfig, NewMoneyStrategy,
    PeriodicReset, PriorMonthEarned, RollingAverage,
};
pub use derived_reserve::{
    BlockAggregates, DerivedComponent, DerivedFormula, DerivedReserve, PolicyAggregate,
    apply_derived_reserves, us_tax_reserve,
};
pub use direction_change::{
    DirectionChange, DirectionChangeDetector, DirectionChangeEmitter, DirectionChangeThresholds,
    NoopEmitter,
};
pub use duration::{
    BEST_ESTIMATE_BASIS, fixed_cash_flows_key_rate_durations_ad, resolve_executed_krd_method,
    va_cash_flows_key_rate_durations_ad,
};
pub use events::{AlmEvent, AlmEventDispatcher, AlmEventHandler};
pub use features::{AlmFeatures, AlmFeaturesBuilder};
pub use gpvad_block::GpvadReserveConfig;
pub use holdings::{AssetClass, HoldingRecord, HoldingsFile, HoldingsSummary};
pub use inner_loop::{
    extract_roll_forward_portfolio, recipe_gpvad_fan_out_set, recipe_is_gpvad_shaped,
};
pub use inner_loop_init::{
    InnerLoopInitContext, InnerLoopInitializer, PassThroughInitializer, ScalarOverrides,
};
pub use krd_optimizer::{
    CandidateMetrics, KrdOptimizeInput, KrdOptimizeOutcome, bond_cash_flows, bond_cash_flows_raw,
    candidate_unit_par_krd_and_yield, mbs_cash_flows, optimize_krd_reinvestment,
    portfolio_par_dollar_krd, resolve_valuation_spread,
};
pub use liability_step::{LiabilityStepRequest, Phase2LiabilitiesOutcome};
pub use logging_handler::LoggingHandler;
pub use mbs::{DefaultModel, MbsHolding, MbsMonthlyCashFlow, PrepaymentModel};
pub use population::{reconcile_alm_population, reported_totals_from_block_results};
pub use reinsurance::{
    ReinsuranceValidationReport, ReinsuranceValidationWarning, validate_reinsurance_run,
};
pub use reinvestment::{
    AllocationBucket, AllocationRule, AssetClassSpec, CashFlowStructure, CashTargetContext,
    CashTargetMethod, DurationStatistic, DurationTargeting, DynamicStrategyConfig, KrdCandidate,
    KrdFallbackReason, KrdImmunizationConfig, KrdOptimizationBlockSummary, KrdOptimizationEvent,
    LEGACY_THRESHOLD_LABEL, LiabilityKrdSource, LiquidationConfig, LiquidityTier, PhnyFlag,
    PhnyMeasure, PhnyThresholds, PikConfig, PublishedLiabilityKrd, ReinvestmentConfig,
    ReinvestmentStrategy, SaleEvent, SalePriority, StochasticDurationConfig, TenorSpread, Trigger,
    TriggerMetric, TriggerOp, evaluate_phny, krd_optimization_block_summary,
};
pub use reserve_backstops::{
    FallbackSupport, KernelRefusalReason, StochasticKernelFamily, fallback_capability,
};
pub use reserve_dispatch::{
    BatchResult, HybridDispatcher, LocalDispatcher, PolicySnapshot, RemoteDispatcher, ReserveBatch,
    ReserveDispatcher, TableSet, TableSetCache, partition_policies,
};
pub use run_state::EvidenceLockPoisoned;
pub use scenario_reserve::{
    ConsumptionMode, ScenarioBasedReserve, ScenarioRate, pv_at_earned_rate,
};
pub use scenario_runner::{ScenarioRunConfig, ScenarioRunResult, ScenarioRunner};
pub use swap::{FloatingRateIndex, IrsHolding, SwapDirection, SwapMonthlySettlement};
pub use transaction_generator::{AlmTransactionConfig, generate_alm_transactions};
pub use types::{
    AlmRunConfig, AlmRunResult, AlmRunValidation, AlmValidationError, AlmValidationWarning,
    AssetPortfolio, AssetPortfolioSummary, BlockCashFlows, BlockState, ContractState,
    DividendScaleBook, DividendScaleOpening, EconomicScenario, MonthlyBlockResult,
    MonthlyEconomicData, ParWlBlockTotals, PolicyLoan, PolicyReserveProvenance, PolicyStateEntry,
    ReserveMovement, ReserveSource, ReserveTimingSplit, UlBlockGreeks, UlGreeksConfig,
    VaBlockGreeks, VaGreeksConfig, YearToDate, ul_greeks_manifest_provenance,
};
pub use validation::{
    maturity_past_mortality_table, validate_alm_run, validate_alm_run_with_decrement_mode,
};
pub use valuation::{BlockValuationOutcome, BlockValuationRequest, ValuationCoordinator};
pub use yield_curve::YieldCurve;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock};

use actuarial_math::fixed::ProjectionAssumptions as FixedAssumptions;
use actuarial_math::gpvad::AggregateReserveProvenance;
use actuarial_math::policy_month::par_wl::ParWlInputs;
use actuarial_math::policy_month::{PolicyClock, PolicyMonthState, PremiumTerms};
use chrono::{Months, NaiveDate};
use flexible_engine::duration_stats::EffectiveDurationConfig;
use flexible_engine::earned_rate_spec::EarnedRateSpec;
use flexible_engine::reserve_grading::GradeBasisConfig;
use flexible_engine::{
    FlexibleAssumptions, FlexibleProductEngine, InnerLoopConfig, MonthlyPeriod, PolicyState,
};
use rayon::prelude::*;

use liability_step::ReserveCohortFlags;
use run_state::{AlmRunCaches, ScenarioRunState};

#[cfg(test)]
use actuarial_math::gpvad::{CashFlowTiming, StartingAssetBasis, StartingAssets, aggregate_cte};
#[cfg(test)]
use actuarial_math::interest::DiscountSource;
#[cfg(test)]
use carry::CarryEntry;
#[cfg(test)]
use duration::{
    DurationPassInputs, EffectivePvAccumulator, LiabilityDurationAccumulator,
    key_rate_shifted_pair, pair_key_rate_gaps, par_shifted_pair,
};
#[cfg(test)]
use flexible_engine::UniversalLifeProduct;
#[cfg(test)]
use flexible_engine::breakdown::ReserveBreakdown;
#[cfg(test)]
use flexible_engine::discount_spec::DiscountDeriveParams;
#[cfg(test)]
use flexible_engine::duration_stats::ConvergenceRule;
#[cfg(test)]
use flexible_engine::inner_loop::{CarryKind, CarryPath};
#[cfg(test)]
use flexible_engine::reserve_recipe::{ReserveComponent, ReserveRecipe};
#[cfg(test)]
use inner_loop::{
    GpvadSource, ScenarioSet, StochasticBlockInputs, build_credited_rate_series,
    build_proxy_vul_returns, build_stochastic_scenario_sets, emit_reserve_components,
    generate_inner_scenarios, net_inner_vul_returns, resolve_derive_discount_from_econ,
    scenario_assumptions_for, scenario_valuation_for,
};

/// Insurance in force and cash surrender value in force for one month, from
/// that month's periods.
///
/// Both are weighted by inforce, and that is the whole content of this
/// function. `MonthlyPeriod` does not use one convention for its levels:
/// `eom_account_value` is already pool-level (`account_value * inforce`), while
/// `death_benefit` and `surrender_value` are PER POLICY — the amount for one
/// whole life. Summing the latter two directly would report the face amount of
/// a fractionally-in-force cohort as though every policy in it were whole.
///
/// The third total is the guaranteed cash value in force, per policy on the
/// period as well, and non-zero only for ISWL.
#[cfg(test)]
fn inforce_weighted_exposure<'a>(
    periods: impl IntoIterator<Item = &'a MonthlyPeriod>,
) -> (f64, f64, f64) {
    periods
        .into_iter()
        .fold((0.0, 0.0, 0.0), |(face, csv, gcv), p| {
            (
                face + p.death_benefit * p.eom_inforce,
                csv + p.surrender_value * p.eom_inforce,
                gcv + p.guaranteed_cash_value * p.eom_inforce,
            )
        })
}

use crate::diagnostics::{DiagnosticCollector, DiagnosticSummary};

/// Parallelism configuration for the ALM orchestrator.
#[derive(Debug, Clone)]
pub struct AlmParallelConfig {
    /// Minimum number of blocks before parallelizing across blocks.
    /// Set to `usize::MAX` to force sequential block processing.
    pub block_parallel_threshold: usize,
    /// Minimum number of in-force policies before parallelizing within a block.
    /// Set to `usize::MAX` to force sequential policy processing.
    pub policy_parallel_threshold: usize,
}

impl Default for AlmParallelConfig {
    fn default() -> Self {
        Self {
            block_parallel_threshold: 2,
            policy_parallel_threshold: 50,
        }
    }
}

impl AlmParallelConfig {
    /// Force fully sequential execution (no Rayon).
    pub fn sequential() -> Self {
        Self {
            block_parallel_threshold: usize::MAX,
            policy_parallel_threshold: usize::MAX,
        }
    }
}

/// ALM orchestrator that runs the monthly liability-asset feedback loop.
pub struct AlmOrchestrator {
    /// Product registry: product_key → shared product definition.
    pub products: HashMap<String, Arc<BlockProduct>>,
    /// Reserve schedules for fixed products, by affinity key. Computed once
    /// at setup on the product's `statutory` basis; a fixed product with no
    /// such basis has no entry and carries no reserve.
    pub fixed_reserves: HashMap<String, Arc<FixedReserveSchedule>>,
    /// ISWL's statutory reserve schedules, keyed as `fixed_reserves`
    /// (`spec/iswl` D-9). Read only through `iswl_policy_reserve`.
    pub iswl_reserves: HashMap<String, Arc<IswlReserveSchedule>>,
    /// Par WL's schedules and dividend bases, keyed as `fixed_reserves`
    /// (`spec/par-wl` D-12). Read only through `par_wl_policy_reserve` and
    /// the par WL step.
    pub par_wl_reserves: HashMap<String, Arc<ParWlReserveSchedule>>,
    /// The flexible product engine used for stepping policies.
    engine: FlexibleProductEngine,
    /// Parallelism configuration.
    pub parallel_config: AlmParallelConfig,
    /// Event dispatcher for observability. Default is empty (zero overhead).
    event_dispatcher: AlmEventDispatcher,
    /// Optional pluggable reserve dispatcher (remote/hybrid). When set,
    /// stochastic inner-loop firings are batched through it using the
    /// SIMPLIFIED A/L model (see `reserve_dispatch`); when `None`, the
    /// recipe-aware per-policy stochastic path runs in-process
    /// (byte-identical to pre-feature behavior).
    reserve_dispatcher: Option<std::sync::Arc<dyn ReserveDispatcher>>,
    /// Valuation horizon (in months) inside which stochastic reserves must use
    /// `ReserveModelTier::FullEngine` regardless of whether a kernel
    /// `reserve_dispatcher` is attached (`spec/gpu-kernel-parity` A6).
    full_mechanics_horizon_months: Option<u32>,
    /// Company election for stochastic CTE aggregation grouping within each
    /// ALM block (`Block`, `ProductFamily`, or `ProductKey`) (F3).
    cte_aggregation_grouping: actuarial_math::gpvad::CteAggregationGrouping,
    /// Requested reconciliation execution mode (`InlineInvariants` default vs
    /// `FullAudit` opt-in, `#781`).
    reconciliation_mode: actuarial_math::common::ReconciliationMode,
    /// Outer-loop decrement mode (`ExpectedFractional` default vs
    /// `DiscreteStochastic { seed }`, `#451`). Phase-5 inner loops stay
    /// `ExpectedFractional`.
    decrement_mode: actuarial_math::policy_month::DecrementMode,
    /// Policy IDs selected for audit detail output.
    /// When non-empty, these policies get `assumptions.audit = true` and
    /// their individual `MonthlyPeriod`s are collected in `audit_periods`.
    pub audit_policy_ids: HashSet<String>,
    /// Collected per-policy monthly periods for audit policies (outer loop).
    /// Key = policy_id, value = chronological periods.
    ///
    /// Wrapped in `Arc` so streaming handlers can hold a clone for
    /// per-month draining (Plan 2 Phase 2b — see `docs/planning/scaling.md`).
    pub audit_periods: Arc<Mutex<HashMap<String, Vec<MonthlyPeriod>>>>,
    /// Block-level adjustments keyed by block_id. Expense adjustments fire
    /// every month; reserve adjustments fire on reserve-computation months.
    pub block_adjustments: HashMap<String, block_adjustments::BlockAdjustments>,
    /// Derived reserve definitions (computed from existing reserves + aggregates).
    pub derived_reserves: Vec<derived_reserve::DerivedReserve>,
    /// Run-level credit spreads, used by Mode 3 (`derive_from_yield`) discounting
    /// to add per-tenor rating spreads onto the scenario par curve. `None` leaves
    /// Mode 3 on its flat `spread_bps` fallback. Set from the same
    /// `load_credit_spreads` result that feeds the asset portfolio.
    pub credit_spreads: Option<GradedCreditSpreads>,
    /// stochastic-liability-duration: the resolved
    /// `[reinvestment.dynamic.duration_targeting.stochastic]` block. When set,
    /// best-estimate firings on stochastic products run the scenario-major
    /// duration pass and, from `from_month`, write its mean; `None` leaves
    /// the deterministic R6 value and every firing byte-identical (NFR-001).
    stochastic_duration: Option<StochasticDurationConfig>,
    /// stochastic-effective-duration PR-2: the par-shift effective-duration
    /// leg. `None` — the only value production sets until PR-3 threads it from
    /// config — leaves the pass exactly as `stochastic-liability-duration`
    /// left it (NFR-001), and setting it must not move the written duration
    /// either (NFR-401).
    effective_duration: Option<EffectiveDurationConfig>,
    /// Validated opt-in feature bundle (`va_greeks`, `ul_greeks`,
    /// `dynamic_hedging`, `reinsurance`, `key_rate`) (`#601`).
    features: AlmFeatures,
    /// asset-effective-duration: which measure the firing writes back, so the
    /// write-back and the tilt cannot disagree about which pair is compared.
    /// `Macaulay` (default) ⇒ byte-identical.
    duration_statistic: DurationStatistic,
    /// recipe-path-gpvad PR-2: opts the run's GPVAD-eligible bases onto the
    /// block-level statistic (`inner_loop.gpvad`). `None` ⇒ pre-feature rules.
    gpvad: Option<GpvadReserveConfig>,
    /// **Earned-rate feature** — resolved outer-loop earned-rate spec. `None`
    /// or `FromAssets` (the default) keeps the asset-portfolio earned rate at
    /// Phase 6 (byte-identical); an explicit `Flat` / `Vector` substitutes a
    /// controlled earned-rate path for verification / illustration runs. Set
    /// from the run's resolved outer-loop bundle's `[earned_rate]` section.
    pub outer_loop_earned_rate: Option<EarnedRateSpec>,
    /// **per-product-assumptions Phase 2** — per-block outer-loop earned-rate
    /// specs, keyed by `block_id`: each block substitutes its own product's
    /// outer `[earned_rate]` at Phase 6. A block absent here falls back to the
    /// run-global `outer_loop_earned_rate`. Empty (the default) ⇒ single-spec
    /// behavior, byte-identical.
    pub block_outer_earned_rates: HashMap<String, EarnedRateSpec>,
    /// **per-product-assumptions Phase 2** — per-block credited-rate seeds,
    /// keyed by `block_id`: the month-0 inception rate, the month-1 seed, and
    /// the empty-history fallbacks use each block's own product's outer
    /// credited rate. A block absent here falls back to
    /// `AlmRunConfig.seed_credited_rate`. Empty (the default) ⇒ the global
    /// scalar, byte-identical.
    pub block_seed_credited_rates: HashMap<String, f64>,
    /// **reserve-horizon-grading** — per-basis grade settings, keyed by
    /// `basis_name`. Empty (the default) ⇒ no grading ⇒ the reserve path is
    /// byte-identical. A basis present here has its stochastic reserve graded to
    /// a deterministic spine past the configured horizon `M` (PR-3b wires this
    /// into `compute_block_reserves`; PR-3a ships the API + `grade_reserve`).
    pub grade_configs: HashMap<String, GradeBasisConfig>,
    /// Cross-scenario immutable-key caches and counters preserved across
    /// [`Self::run_preserving_caches`] and cleared by [`Self::reset_run_state`] (`#601`).
    caches: AlmRunCaches,
    /// Per-scenario mutable state replaced with a fresh `Arc<ScenarioRunState>`
    /// at the start of every scenario run (`#601`).
    scenario_state: RwLock<Arc<ScenarioRunState>>,
    /// When `true`, VA inner-loop seeding intentionally reuses Common Random
    /// Numbers (`seed + alm_month * 10_000`) across outer scenarios (B2).
    /// Default `false`: each outer scenario receives an independent seed stream.
    va_common_random_numbers: bool,
    /// **new-money-crediting** — per-product new-money rate strategy + guarantee
    /// (keyed by product_key = block_id). When a block's product has an entry, a
    /// premium deposited that month starts a new-money cohort at this strategy's
    /// rate. Empty (default) ⇒ no new-money crediting.
    new_money_configs: HashMap<String, credited_rate::NewMoneyStrategy>,
    /// **Slice 5b** — Per-policy, per-ALM-month, per-basis reserve breakdown
    /// for audit policies. Key = (policy_id, alm_month, basis_name).
    /// Populated only for policies in `audit_policy_ids` when the inner loop
    /// takes the recipe-dispatch path (non-identity recipe). Used by the
    /// tracestore flush to persist comparison-value data to
    /// `policy_reserve_breakdown` (components: crvm_reserve, alt_min via
    /// deficiency, floor values, NSL, selected). Empty on production runs
    /// without an audit set.
    ///
    /// Wrapped in `Arc` for the same reason as `audit_periods`.
    #[expect(clippy::type_complexity)]
    pub audit_reserve_breakdowns:
        Arc<Mutex<HashMap<(String, u32, String), flexible_engine::breakdown::ReserveBreakdown>>>,
    /// `spec/reserve-carry-path` FR-4 per policy: for each audit policy,
    /// ALM month and basis, the reserve with its provenance and movement
    /// split — fired, carried, carried flat, or released on leaving. Filled by
    /// the carry helpers on every month the block's reserve pass touches the
    /// policy; drained per month by the tracestore streaming handler into
    /// `policy_reserve_breakdown` component rows. Empty without an audit set.
    #[expect(clippy::type_complexity)]
    pub audit_reserve_provenance:
        Arc<Mutex<HashMap<(String, u32, String), PolicyReserveProvenance>>>,
    /// Calculation-trace collector shared with the embedded flexible
    /// engine. Stored on the orchestrator as well so asset-side and
    /// block-level records (which the orchestrator emits directly, not
    /// via the engine) can reach the same sink as per-policy records.
    /// `None` when tracing is off.
    trace: Option<actuarial_math::trace::TraceCollector>,
    /// Whether retained per-month [`MonthlyBlockResult::ending_asset_portfolio`]
    /// snapshots clone full holding vectors (`bonds`, `mbs`, `swaps`).
    ///
    /// Defaults to `true` for API compatibility with tests and demos that
    /// inspect per-month holdings. Set to `false` via
    /// [`Self::with_monthly_holdings_snapshot`] in production pipelines to
    /// store compact [`AssetPortfolioSummary`] scalars instead and eliminate
    /// O(M²) holding-vector cloning while keeping live `block.asset_portfolio`
    /// holdings intact.
    retain_monthly_holdings: bool,
    /// Numerical comparison policy governing Phase-2 population reconciliation (`#642`, `#633`).
    numerical_policy: actuarial_math::common::NumericalPolicy,
}

/// Intermediate state produced by Phases 1–4 of a block-month and consumed by
/// Phases 5–6 so multi-block months can insert a cross-block VA GPU barrier
/// between outer stepping and reserve finalization (#445).
struct BlockMonthOuterState {
    block_id: String,
    credited_rate: f64,
    parallel_policies: bool,
    cash_flows: BlockCashFlows,
    by_product: types::CashFlowsByProduct,
    total_account_value: f64,
    inforce_after: usize,
    fractional_inforce: f64,
    total_face_amount: f64,
    total_surrender_value: f64,
    total_guaranteed_cash_value: f64,
    total_side_fund: f64,
    total_side_fund_owed: f64,
    par_wl_flows: ParWlBlockTotals,
    realized_gains: f64,
    sale_events_start: usize,
    dynamic_events_start: usize,
    phny_events_start: usize,
    shortfalls_start: usize,
    hedge_settlement: Option<actuarial_math::hedging::HedgeStepOutcome>,
    monthly_reinsurance: Option<Box<actuarial_math::reinsurance::MonthlyBlockReinsurance>>,
    population_observations: Vec<actuarial_math::common::PolicyMonthPopulationObservation>,
    population_inline: Option<actuarial_math::common::PopulationChunkPartial>,
    population_evaluated_count: u64,
    contract_value_observations: Vec<actuarial_math::common::PolicyMonthContractValueObservation>,
    contract_value_inline: Option<actuarial_math::common::ContractValueChunkPartial>,
    contract_value_evaluated_count: u64,
    reinsurance_observations: Vec<actuarial_math::common::PolicyMonthReinsuranceObservation>,
    reinsurance_roster: Vec<actuarial_math::common::ReinsuranceCoveredObservation>,
    opening_cash: f64,
    phase3_asset_telemetry: Option<asset_reconciliation::Phase3AssetTelemetry>,
    phase4_valuation_telemetry: Option<asset_reconciliation::Phase4ValuationTelemetry>,
    hedge_phase3a_cash_delta: f64,
}

/// Phase 1 output passed into Phases 2–3.
struct Phase1CreditingOutcome {
    products_here: Vec<String>,
    inforce_count: usize,
    credited_rate: f64,
}

/// Phase 3 liability cash-flow aggregation output.
struct Phase3CashFlowsOutcome {
    cash_flows: BlockCashFlows,
    by_product: types::CashFlowsByProduct,
    total_face_amount: f64,
    total_surrender_value: f64,
    total_guaranteed_cash_value: f64,
    par_wl_flows: ParWlBlockTotals,
}

/// Event-vector start cursors captured prior to `asset_model.process_cash_flows`
/// so month-end diagnostics inspect only events appended during this month.
struct AssetEventCursors {
    sale_events_start: usize,
    dynamic_events_start: usize,
    phny_events_start: usize,
    shortfalls_start: usize,
    krd_events_start: usize,
    had_va_discount_only: bool,
    had_pre_firing: bool,
}

impl AssetEventCursors {
    fn capture(portfolio: &AssetPortfolio) -> Self {
        Self {
            sale_events_start: portfolio.sale_events.len(),
            dynamic_events_start: portfolio.dynamic_events.len(),
            phny_events_start: portfolio.phny_events.len(),
            shortfalls_start: portfolio.liquidation_shortfalls.len(),
            krd_events_start: portfolio.krd_opt_events.len(),
            had_va_discount_only: portfolio.krd_opt_events.iter().any(|e| {
                matches!(
                    e,
                    KrdOptimizationEvent::Optimized {
                        source: LiabilityKrdSource::VaDiscountOnly,
                        ..
                    }
                )
            }),
            had_pre_firing: portfolio
                .krd_opt_events
                .iter()
                .any(|e| matches!(e, KrdOptimizationEvent::PreFirstFiring { .. })),
        }
    }
}

impl AlmOrchestrator {
    /// Create a new orchestrator with the given product registry.
    pub fn new(products: HashMap<String, Arc<BlockProduct>>) -> Self {
        Self::with_parallel_config(products, AlmParallelConfig::default())
    }

    /// Create a new orchestrator with explicit parallelism configuration.
    pub fn with_parallel_config(
        products: HashMap<String, Arc<BlockProduct>>,
        parallel_config: AlmParallelConfig,
    ) -> Self {
        Self {
            products,
            engine: FlexibleProductEngine::new(),
            fixed_reserves: HashMap::new(),
            iswl_reserves: HashMap::new(),
            par_wl_reserves: HashMap::new(),
            parallel_config,
            event_dispatcher: AlmEventDispatcher::default(),
            reserve_dispatcher: None,
            full_mechanics_horizon_months: None,
            cte_aggregation_grouping: actuarial_math::gpvad::CteAggregationGrouping::default(),
            reconciliation_mode: actuarial_math::common::ReconciliationMode::default(),
            decrement_mode: actuarial_math::policy_month::DecrementMode::default(),
            audit_policy_ids: HashSet::new(),
            audit_periods: Arc::new(Mutex::new(HashMap::new())),
            audit_reserve_breakdowns: Arc::new(Mutex::new(HashMap::new())),
            audit_reserve_provenance: Arc::new(Mutex::new(HashMap::new())),
            block_adjustments: HashMap::new(),
            derived_reserves: Vec::new(),
            credit_spreads: None,
            stochastic_duration: None,
            effective_duration: None,
            features: AlmFeatures::default(),
            duration_statistic: DurationStatistic::Macaulay,
            gpvad: None,
            outer_loop_earned_rate: None,
            block_outer_earned_rates: HashMap::new(),
            block_seed_credited_rates: HashMap::new(),
            grade_configs: HashMap::new(),
            caches: AlmRunCaches::default(),
            scenario_state: RwLock::new(Arc::new(ScenarioRunState::default())),
            va_common_random_numbers: false,
            new_money_configs: HashMap::new(),
            trace: None,
            retain_monthly_holdings: true,
            numerical_policy: actuarial_math::common::NumericalPolicy::default_policy(),
        }
    }

    /// Override the numerical comparison policy applied to ALM population reconciliation (`#633`).
    pub fn with_numerical_policy(
        mut self,
        policy: actuarial_math::common::NumericalPolicy,
    ) -> Self {
        self.numerical_policy = policy;
        self
    }

    /// Control whether retained per-month `ending_asset_portfolio` snapshots
    /// clone full holding vectors (`bonds`, `mbs`, `swaps`) or store compact
    /// [`AssetPortfolioSummary`] scalars.
    pub fn with_monthly_holdings_snapshot(mut self, retain: bool) -> Self {
        self.retain_monthly_holdings = retain;
        self
    }

    /// Opt in to Common Random Numbers (CRN) across outer scenarios for VA
    /// inner-loop seeding (`seed + alm_month * 10_000`). Default `false` mixes
    /// the outer scenario index into the inner seed so distinct outer scenarios
    /// draw independent inner risk-neutral paths (B2).
    pub fn with_va_common_random_numbers(mut self, enabled: bool) -> Self {
        self.va_common_random_numbers = enabled;
        self
    }

    /// Attach a pre-validated opt-in [`AlmFeatures`] bundle in one step (`#601`).
    pub fn with_features(mut self, features: AlmFeatures) -> Self {
        self.features = features;
        self
    }

    /// Read the validated opt-in feature bundle attached to this orchestrator.
    pub fn features(&self) -> &AlmFeatures {
        &self.features
    }

    /// Enable or configure opt-in Variable Annuity pathwise AD Greeks
    /// (`spec/pathwise-ad-greeks` REQ-301). Delegates validation to [`AlmFeatures`].
    pub fn with_va_greeks(mut self, config: VaGreeksConfig) -> Result<Self, String> {
        self.features = self.features.to_builder().with_va_greeks(config).build()?;
        Ok(self)
    }

    /// Return the active (enabled) VA Greeks configuration, if any.
    pub fn active_va_greeks_config(&self) -> Option<&VaGreeksConfig> {
        self.features.va_greeks()
    }

    /// Enable or configure opt-in outer-loop dynamic VA hedging
    /// (`spec/va-dynamic-hedging` REQ-201, REQ-202). Delegates validation to [`AlmFeatures`].
    pub fn with_dynamic_hedging(
        mut self,
        config: actuarial_math::hedging::DynamicHedgeConfig,
    ) -> Result<Self, String> {
        self.features = self
            .features
            .to_builder()
            .with_dynamic_hedging(config)
            .build()?;
        Ok(self)
    }

    /// Return the active (enabled) dynamic VA hedging configuration, if any.
    pub fn active_dynamic_hedging(&self) -> Option<&actuarial_math::hedging::DynamicHedgeConfig> {
        self.features.dynamic_hedging()
    }

    /// Attach reinsurance treaties (`Coinsurance` & `Yrt`, `spec/reinsurance-engine-wiring`, #447).
    /// Delegates treaty and cross-feature (`REQ-402`) validation to [`AlmFeatures`].
    pub fn with_reinsurance(
        mut self,
        config: actuarial_math::reinsurance::ReinsuranceConfig,
    ) -> Result<Self, String> {
        self.features = self
            .features
            .to_builder()
            .with_reinsurance(config)
            .build()?;
        Ok(self)
    }

    /// Return the attached reinsurance configuration, if any.
    pub fn active_reinsurance(&self) -> Option<&actuarial_math::reinsurance::ReinsuranceConfig> {
        self.features.reinsurance()
    }

    /// Validate attached reinsurance treaties against `blocks`, `config`, and
    /// `asset_models` (`REQ-203`, `REQ-401..405`). Returns an empty report when
    /// reinsurance is unconfigured.
    pub fn validate_reinsurance(
        &self,
        blocks: &[BlockState],
        config: &AlmRunConfig,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
    ) -> Result<ReinsuranceValidationReport, Vec<String>> {
        let Some(reins) = self.features.reinsurance() else {
            return Ok(ReinsuranceValidationReport::default());
        };
        reinsurance::validate_reinsurance_run(
            reins,
            blocks,
            config,
            asset_models,
            &self.products,
            &self.fixed_reserves,
            self.active_dynamic_hedging().is_some(),
        )
    }

    /// Enable or configure opt-in Universal Life forward-mode AD Greeks
    /// (`spec/ad-chunking-and-ul-greeks` Phase 2). Delegates validation to [`AlmFeatures`].
    pub fn with_ul_greeks(mut self, config: UlGreeksConfig) -> Result<Self, String> {
        self.features = self.features.to_builder().with_ul_greeks(config).build()?;
        Ok(self)
    }

    /// Return the active (enabled) UL Greeks configuration, if any.
    pub fn active_ul_greeks_config(&self) -> Option<&UlGreeksConfig> {
        self.features.ul_greeks()
    }

    /// Record or merge per-basis UL Greeks for `(block_id, month)` so Phase 6
    /// can attach them to [`MonthlyBlockResult::ul_greeks`].
    pub(super) fn record_ul_block_greeks(
        &self,
        block_id: &str,
        month: u32,
        entries: HashMap<String, UlBlockGreeks>,
    ) {
        if entries.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.scenario_state().ul_block_greeks.lock() {
            let slot = guard.entry((block_id.to_string(), month)).or_default();
            for (basis, g) in entries {
                slot.entry(basis)
                    .and_modify(|existing| existing.merge_subgroup(&g))
                    .or_insert(g);
            }
        }
    }

    /// Check whether UL Greeks have already been recorded for `(block_id, month)`.
    pub(super) fn has_ul_block_greeks(&self, block_id: &str, month: u32) -> bool {
        self.scenario_state()
            .ul_block_greeks
            .lock()
            .ok()
            .is_some_and(|g| g.contains_key(&(block_id.to_string(), month)))
    }

    /// Drain any UL Greeks recorded for `(block_id, month)` into `MonthlyBlockResult`.
    fn take_ul_block_greeks(
        &self,
        block_id: &str,
        month: u32,
    ) -> Option<HashMap<String, UlBlockGreeks>> {
        self.active_ul_greeks_config()?;
        let map = self
            .scenario_state()
            .ul_block_greeks
            .lock()
            .ok()
            .and_then(|mut g| g.remove(&(block_id.to_string(), month)))?;
        if map.is_empty() {
            return None;
        }
        for (basis, g) in &map {
            tracing::info!(
                block = %block_id,
                month,
                basis = %basis,
                mode = ?g.accumulation_mode,
                tiers = ?(g.reserve_model_tier, g.greeks_model_tier),
                method = ?g.method,
                reserve = g.block_reserve,
                jumps = g.jump_events,
                chunks = g.chunk_count,
                "UL forward-mode AD Greeks computed"
            );
        }
        Some(map)
    }

    /// Record or merge per-basis VA Greeks for `(block_id, month)` so Phase 6
    /// can attach them to [`MonthlyBlockResult::va_greeks`].
    pub(super) fn record_va_block_greeks(
        &self,
        block_id: &str,
        month: u32,
        entries: HashMap<String, VaBlockGreeks>,
    ) {
        if entries.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.scenario_state().va_block_greeks.lock() {
            let slot = guard.entry((block_id.to_string(), month)).or_default();
            for (basis, g) in entries {
                slot.entry(basis)
                    .and_modify(|existing| existing.merge_subgroup(&g))
                    .or_insert(g);
            }
        }
    }

    /// Check whether VA Greeks have already been recorded for `(block_id, month)`.
    pub(super) fn has_va_block_greeks(&self, block_id: &str, month: u32) -> bool {
        self.scenario_state()
            .va_block_greeks
            .lock()
            .ok()
            .is_some_and(|g| g.contains_key(&(block_id.to_string(), month)))
    }

    /// Peek any non-empty VA `krd_profile` recorded for `(block_id, month)` so
    /// `emit_duration_gaps` can feed VA KRD profiles into `pair_key_rate_gaps`.
    pub(super) fn peek_va_krd_profile(&self, block_id: &str, month: u32) -> Vec<(u32, f64)> {
        let state = self.scenario_state();
        let Ok(guard) = state.va_block_greeks.lock() else {
            return Vec::new();
        };
        let Some(by_basis) = guard.get(&(block_id.to_string(), month)) else {
            return Vec::new();
        };
        if let Some(be) = by_basis.get(BEST_ESTIMATE_BASIS)
            && !be.krd_profile.is_empty()
        {
            return be.krd_profile.clone();
        }
        by_basis
            .values()
            .find(|g| !g.krd_profile.is_empty())
            .map(|g| g.krd_profile.clone())
            .unwrap_or_default()
    }

    /// Build a [`PublishedLiabilityKrd`] envelope from any non-empty VA
    /// `krd_profile` recorded for `(block_id, month)` (`spec/krd-reinvestment-optimizer`
    /// REQ-501, REQ-504).
    fn peek_va_krd_envelope(
        &self,
        block_id: &str,
        month: u32,
        policies: &[PolicyStateEntry],
    ) -> Option<PublishedLiabilityKrd> {
        let state = self.scenario_state();
        let guard = state.va_block_greeks.lock().ok()?;
        let by_basis = guard.get(&(block_id.to_string(), month))?;
        let g = by_basis
            .get(BEST_ESTIMATE_BASIS)
            .filter(|g| !g.krd_profile.is_empty())
            .or_else(|| by_basis.values().find(|g| !g.krd_profile.is_empty()))?;
        let total_inforce_policies = policies.iter().filter(|e| e.state.is_inforce()).count();
        let covered_policies = g.krd_covered_policies.min(total_inforce_policies);
        let excluded_products: Vec<String> = if covered_policies < total_inforce_policies {
            let mut set = std::collections::BTreeSet::new();
            for entry in policies.iter().filter(|e| e.state.is_inforce()) {
                let is_va = self
                    .products
                    .get(&entry.product_key)
                    .is_some_and(|p| p.as_deferred_annuity().is_some());
                if !is_va {
                    set.insert(entry.product_key.clone());
                }
            }
            set.into_iter().collect()
        } else {
            Vec::new()
        };
        Some(PublishedLiabilityKrd {
            as_of_month: month,
            liability_pv: g.krd_pv_base,
            key_rate: g.krd_profile.clone(),
            source: LiabilityKrdSource::VaDiscountOnly,
            covered_policies,
            total_inforce_policies,
            excluded_products,
        })
    }

    /// Drain any VA Greeks recorded for `(block_id, month)` into `MonthlyBlockResult`.
    fn take_va_block_greeks(
        &self,
        block_id: &str,
        month: u32,
    ) -> Option<HashMap<String, VaBlockGreeks>> {
        self.active_va_greeks_config()?;
        let map = self
            .scenario_state()
            .va_block_greeks
            .lock()
            .ok()
            .and_then(|mut g| g.remove(&(block_id.to_string(), month)))?;
        if map.is_empty() {
            return None;
        }
        for (basis, g) in &map {
            let krd_sum: f64 = g.krd_profile.iter().map(|(_, d)| d).sum();
            tracing::info!(
                block = %block_id,
                month,
                basis = %basis,
                accumulation_mode = ?g.accumulation_mode,
                model_tier = ?g.model_tier,
                delta_basis = g.delta_basis,
                primal_cte70 = g.primal_cte70,
                delta_cte70 = g.delta_cte70,
                rho_cte70 = g.rho_cte70,
                fee_cte70 = g.fee_cte70,
                krd_tenors = g.krd_profile.len(),
                krd_sum,
                "VA pathwise AD Greeks computed"
            );
        }
        Some(map)
    }

    /// Record the active outer scenario index for the next `run_preserving_caches`
    /// invocation (used by `ScenarioRunner` so inner seeds include the outer index).
    pub(crate) fn set_outer_scenario_index(&self, idx: u32) {
        self.caches
            .outer_scenario_index
            .store(idx, Ordering::Relaxed);
    }

    /// Current active outer scenario index (`0` for single-scenario runs).
    pub(crate) fn current_outer_scenario_index(&self) -> u32 {
        self.caches.outer_scenario_index.load(Ordering::Relaxed)
    }

    /// Return the active per-scenario mutable state handle (`#601`).
    fn scenario_state(&self) -> Arc<ScenarioRunState> {
        Arc::clone(
            &self
                .scenario_state
                .read()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    pub(super) fn record_provenance_entries(
        &self,
        entries: impl IntoIterator<Item = (String, AggregateReserveProvenance)>,
        collector: &DiagnosticCollector,
        block_id: &str,
        month: u32,
    ) {
        let s = self.scenario_state();
        let ev = run_state::AlmEvidence::StochasticReserveProvenance;
        match s.lock_evidence(&s.stochastic_reserve_provenance, ev) {
            Ok(mut map) => map.extend(entries),
            Err(err) => s.record_evidence_poison(collector, &err, ev, block_id, month),
        }
    }

    /// Snapshot aggregate stochastic reserve provenance recorded by the most
    /// recent scenario run (`REQ-305`). Fails closed if the mutex is poisoned
    /// or tainted (`#764`).
    pub fn stochastic_reserve_provenance(
        &self,
    ) -> Result<BTreeMap<String, AggregateReserveProvenance>, EvidenceLockPoisoned> {
        let scenario = self.scenario_state();
        let ev = run_state::AlmEvidence::StochasticReserveProvenance;
        if scenario.is_tainted(ev) {
            return Err(EvidenceLockPoisoned::new(ev));
        }
        let guard = scenario.lock_evidence(&scenario.stochastic_reserve_provenance, ev)?;
        Ok(guard.clone())
    }

    /// Drain aggregate stochastic reserve provenance recorded by the most
    /// recent scenario run into `RunManifest.aggregate_stochastic_reserve`.
    /// Fails closed if the mutex is poisoned or tainted (`#764`).
    pub fn take_stochastic_reserve_provenance(
        &self,
    ) -> Result<BTreeMap<String, AggregateReserveProvenance>, EvidenceLockPoisoned> {
        let scenario = self.scenario_state();
        let ev = run_state::AlmEvidence::StochasticReserveProvenance;
        if scenario.is_tainted(ev) {
            return Err(EvidenceLockPoisoned::new(ev));
        }
        let mut guard = scenario.lock_evidence(&scenario.stochastic_reserve_provenance, ev)?;
        Ok(std::mem::take(&mut *guard))
    }

    /// Drain one assurance-evidence mutex at end of run, failing closed (`None`)
    /// when either `evidence` or any upstream dependency is tainted or poisoned.
    /// Emits a run-level `Critical` diagnostic only when `evidence`'s own lock
    /// is newly detected as poisoned here — never falsely blaming a healthy
    /// dependent mutex withheld due to upstream taint (`#764`).
    fn drain_evidence<T: Default>(
        scenario: &ScenarioRunState,
        mutex: &Mutex<T>,
        evidence: run_state::AlmEvidence,
        collector: &DiagnosticCollector,
        projection_months: u32,
    ) -> Option<T> {
        let already_directly_poisoned = scenario.is_directly_poisoned(evidence);
        let upstream_tainted = scenario.is_tainted(evidence) && !already_directly_poisoned;
        let drained = match mutex.lock() {
            Ok(mut guard) => Some(std::mem::take(&mut *guard)),
            Err(_) => {
                if scenario.taint(evidence) {
                    scenario.record_evidence_poison(
                        collector,
                        &EvidenceLockPoisoned::new(evidence),
                        evidence,
                        "run",
                        projection_months,
                    );
                }
                None
            }
        };
        if already_directly_poisoned || upstream_tainted {
            None
        } else {
            drained
        }
    }

    /// Install a brand-new [`ScenarioRunState`] for the upcoming scenario while
    /// preserving cross-scenario [`AlmRunCaches`], and clear externally-shared
    /// streaming audit buffers (`#601`).
    pub(super) fn begin_scenario_run(&self) {
        if let Ok(mut slot) = self.scenario_state.write() {
            *slot = Arc::new(ScenarioRunState::default());
        }
        if let Ok(mut ap) = self.audit_periods.lock() {
            ap.clear();
        }
        if let Ok(mut arb) = self.audit_reserve_breakdowns.lock() {
            arb.clear();
        }
        if let Ok(mut arp) = self.audit_reserve_provenance.lock() {
            arp.clear();
        }
    }

    /// Set the policy IDs that should receive audit detail output.
    pub fn set_audit_policies(&mut self, ids: HashSet<String>) {
        self.audit_policy_ids = ids;
    }

    /// Attach a calculation-trace collector to the embedded flexible
    /// engine AND keep a reference on the orchestrator itself. The
    /// engine's copy drives per-policy records during the liability
    /// step; the orchestrator's copy drives block-level and per-
    /// holding records emitted directly from the ALM loop. Both share
    /// the same underlying `Arc<Mutex<...>>`, so the JSONL writer sees
    /// a unified view. See `docs/planning/calculation_trace_viewer.md`.
    pub fn set_trace_collector(&mut self, collector: actuarial_math::trace::TraceCollector) {
        let cfg = self.engine.config().clone();
        self.engine = flexible_engine::FlexibleProductEngine::with_config(cfg)
            .with_trace_collector(collector.clone());
        self.trace = Some(collector);
    }

    /// Return a trace-free clone of the embedded engine for inner-loop use.
    ///
    /// Inner-loop projections must NOT emit `CalculationRecord`s into the
    /// shared outer-loop `TraceCollector`. UL inner-loop math is identical
    /// to the outer loop — tracing it would duplicate the audit story.
    /// What the actuary needs is the comparison-value breakdown, which
    /// goes into `policy_reserve_breakdown` (see `audit_reserve_breakdowns`).
    ///
    /// Called once per inner-loop firing (per block-month, not per policy)
    /// so the clone cost is negligible relative to the per-policy projection.
    #[inline]
    fn inner_loop_engine(&self) -> FlexibleProductEngine {
        self.engine.without_trace()
    }

    /// Replace all event handlers.
    pub fn set_event_handlers(&mut self, handlers: Vec<Arc<dyn AlmEventHandler>>) {
        self.event_dispatcher = AlmEventDispatcher::new(handlers);
    }

    /// Append a single event handler.
    pub fn add_event_handler(&mut self, handler: Arc<dyn AlmEventHandler>) {
        let mut handlers = self.event_dispatcher.handlers_vec();
        handlers.push(handler);
        self.event_dispatcher = AlmEventDispatcher::new(handlers);
    }

    /// Route stochastic inner-loop reserve firings through a pluggable
    /// dispatcher (remote workers / hybrid). Dispatched reserves use the
    /// simplified A/L model (`reserve_dispatch` module docs); absent a
    /// dispatcher the recipe-aware in-process path runs unchanged.
    pub fn with_reserve_dispatcher(mut self, dispatcher: Arc<dyn ReserveDispatcher>) -> Self {
        self.reserve_dispatcher = Some(dispatcher);
        self
    }

    /// Set the valuation horizon (in months) inside which reserves always use
    /// `ReserveModelTier::FullEngine` (`spec/gpu-kernel-parity` A6). Beyond
    /// this horizon, kernel-eligible stochastic reserves may route through the
    /// configured `reserve_dispatcher` (`ReserveModelTier::SimplifiedKernel`).
    pub fn with_full_mechanics_horizon_months(mut self, months: u32) -> Self {
        self.full_mechanics_horizon_months = Some(months);
        self
    }

    /// Set the explicit CTE aggregation grouping key applied uniformly across
    /// all stochastic reserve paths (`SimplifiedKernel` and `FullEngine`) (F3).
    pub fn with_cte_aggregation_grouping(
        mut self,
        grouping: actuarial_math::gpvad::CteAggregationGrouping,
    ) -> Self {
        self.cte_aggregation_grouping = grouping;
        self
    }

    /// The configured CTE aggregation grouping key for this orchestrator (F3).
    pub fn cte_aggregation_grouping(&self) -> actuarial_math::gpvad::CteAggregationGrouping {
        self.cte_aggregation_grouping
    }

    /// Set the requested reconciliation execution mode (`#781`).
    pub fn with_reconciliation_mode(
        mut self,
        mode: actuarial_math::common::ReconciliationMode,
    ) -> Self {
        self.reconciliation_mode = mode;
        self
    }

    /// The configured reconciliation execution mode for this orchestrator (`#781`).
    pub fn reconciliation_mode(&self) -> actuarial_math::common::ReconciliationMode {
        self.reconciliation_mode
    }

    /// Set the outer-loop decrement mode (`#451`). Phase-5 inner loops always
    /// remain `ExpectedFractional`.
    pub fn with_decrement_mode(
        mut self,
        mode: actuarial_math::policy_month::DecrementMode,
    ) -> Self {
        self.decrement_mode = mode;
        self
    }

    /// The configured outer-loop decrement mode (`#451`).
    pub fn decrement_mode(&self) -> actuarial_math::policy_month::DecrementMode {
        self.decrement_mode
    }

    /// Set block-level adjustments (keyed by block_id). Expense adjustments
    /// fire every month; reserve adjustments fire on reserve-computation months.
    pub fn set_block_adjustments(
        &mut self,
        adjustments: HashMap<String, block_adjustments::BlockAdjustments>,
    ) {
        self.block_adjustments = adjustments;
    }

    /// Add derived reserve definitions (computed from inner-loop reserves + aggregates).
    pub fn set_derived_reserves(&mut self, definitions: Vec<derived_reserve::DerivedReserve>) {
        self.derived_reserves = definitions;
    }

    #[cfg(test)]
    pub(super) fn retained_produced_reserve_observations(
        &self,
    ) -> Vec<actuarial_math::common::ProducedReserveObservation> {
        self.scenario_state()
            .retained_produced_reserve_observations
            .lock()
            .expect("retained_produced_reserve_observations lock poisoned")
            .clone()
    }

    #[cfg(test)]
    pub(super) fn retained_expected_reserve_units(
        &self,
    ) -> Vec<actuarial_math::common::ExpectedReserveUnit> {
        self.scenario_state()
            .retained_expected_reserve_units
            .lock()
            .expect("retained_expected_reserve_units lock poisoned")
            .clone()
    }

    fn flatten_presized<V>(map: std::collections::BTreeMap<(String, u32), Vec<V>>) -> Vec<V> {
        let total: usize = map.values().map(Vec::len).sum();
        let mut out = Vec::with_capacity(total);
        for v in map.into_values() {
            out.extend(v);
        }
        out
    }

    /// Per-block credited-rate seed (per-product-assumptions Phase 2):
    /// the block's own product's outer credited rate when registered,
    /// else the run-global `AlmRunConfig.seed_credited_rate`.
    fn seed_rate_for(&self, block_id: &str, config: &AlmRunConfig) -> f64 {
        self.block_seed_credited_rates
            .get(block_id)
            .copied()
            .unwrap_or(config.seed_credited_rate)
    }

    /// Set per-product new-money crediting strategies (keyed by product_key =
    /// block_id). Empty (the default) ⇒ no new-money crediting.
    pub fn set_new_money_configs(
        &mut self,
        configs: HashMap<String, credited_rate::NewMoneyStrategy>,
    ) {
        self.new_money_configs = configs;
    }

    /// Set per-basis reserve-horizon-grading settings (keyed by `basis_name`).
    /// Empty (the default) leaves the reserve path byte-identical.
    pub fn set_grade_configs(&mut self, configs: HashMap<String, GradeBasisConfig>) {
        self.grade_configs = configs;
    }

    /// Clear all per-run mutable state and cross-scenario caches so the
    /// orchestrator can be reused cleanly across multiple runs without
    /// cross-run state leakage.
    pub fn reset_run_state(&self) {
        self.begin_scenario_run();
        self.caches.clear();
    }

    /// `(hits, misses)` for the VA inner-scenario matrix cache since the last
    /// [`Self::reset_run_state`].
    pub fn va_scenario_cache_stats(&self) -> (u64, u64) {
        (
            self.caches.va_scenario_cache_hits.load(Ordering::Relaxed),
            self.caches.va_scenario_cache_misses.load(Ordering::Relaxed),
        )
    }

    /// Number of fused cross-block VA GPU dispatches executed since the last
    /// [`Self::reset_run_state`].
    pub fn va_batched_gpu_dispatch_count(&self) -> u64 {
        self.caches
            .va_batched_gpu_dispatches
            .load(Ordering::Relaxed)
    }

    /// Number of group-level VM-20 SERT evaluations executed during the most
    /// recent run (reset by [`Self::reset_run_state`]).
    pub fn group_sert_evaluation_count(&self) -> u64 {
        self.scenario_state()
            .group_sert_evaluations
            .load(Ordering::Relaxed)
    }

    /// Run the full ALM projection.
    ///
    /// Months are processed sequentially (credited rate dependency).
    /// Blocks within a month are parallelized via Rayon when the block count
    /// exceeds `parallel_config.block_parallel_threshold`.
    /// Policies within a block are parallelized when the in-force count
    /// exceeds `parallel_config.policy_parallel_threshold`.
    ///
    /// Inner-loop reserves are computed at the frequency specified in
    /// `inner_loop_configs` (keyed by product_key). Pass `None` to skip reserves.
    #[expect(clippy::too_many_arguments)]
    pub fn run<'a>(
        &self,
        blocks: &mut [BlockState],
        config: &AlmRunConfig,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
        inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
    ) -> AlmRunResult {
        let collector = DiagnosticCollector::new();
        self.run_with_diagnostics(
            blocks,
            config,
            asset_models,
            credited_rate_strategies,
            assumptions_by_product,
            inner_loop_configs,
            inner_loop_initializers,
            &collector,
        )
    }

    /// Run the full ALM projection with an external diagnostic collector.
    ///
    /// Same as [`run`] but accepts a `&DiagnosticCollector` for capturing
    /// errors and warnings that would otherwise be silently dropped.
    #[expect(clippy::too_many_arguments)]
    pub fn run_with_diagnostics<'a>(
        &self,
        blocks: &mut [BlockState],
        config: &AlmRunConfig,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
        inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
        collector: &DiagnosticCollector,
    ) -> AlmRunResult {
        self.reset_run_state();
        self.run_with_diagnostics_inner(
            blocks,
            config,
            asset_models,
            credited_rate_strategies,
            assumptions_by_product,
            inner_loop_configs,
            inner_loop_initializers,
            collector,
            false,
        )
    }

    /// Run the full ALM projection with an external diagnostic collector,
    /// taking ownership of `blocks` so each block's `month_results` are moved
    /// into [`AlmRunResult::block_results`] via `std::mem::take` instead of
    /// deep-cloned at end of run.
    ///
    /// Use this when the caller does not inspect `BlockState::month_results`
    /// after the run; callers that retain `&mut [BlockState]` and read
    /// `block.month_results` afterwards should use [`Self::run_with_diagnostics`].
    #[expect(clippy::too_many_arguments)]
    pub fn run_with_diagnostics_consuming<'a>(
        &self,
        mut blocks: Vec<BlockState>,
        config: &AlmRunConfig,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
        inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
        collector: &DiagnosticCollector,
    ) -> AlmRunResult {
        self.reset_run_state();
        self.run_with_diagnostics_inner(
            &mut blocks,
            config,
            asset_models,
            credited_rate_strategies,
            assumptions_by_product,
            inner_loop_configs,
            inner_loop_initializers,
            collector,
            true,
        )
    }

    /// Run one scenario within a multi-scenario sweep (`ScenarioRunner`) that
    /// reuses immutable cross-scenario caches (`at_issue_solve_cache`,
    /// `unit_commutation_cache`, `gpu_cell_table_cache`, `gpu_table_set_cache`)
    /// while clearing all per-scenario mutable run state. Takes `blocks` by
    /// value so `month_results` are moved into [`AlmRunResult::block_results`]
    /// without a deep clone on every scenario.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn run_preserving_caches<'a>(
        &self,
        mut blocks: Vec<BlockState>,
        config: &AlmRunConfig,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
        inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
    ) -> AlmRunResult {
        let collector = DiagnosticCollector::new();
        self.begin_scenario_run();
        self.run_with_diagnostics_inner(
            &mut blocks,
            config,
            asset_models,
            credited_rate_strategies,
            assumptions_by_product,
            inner_loop_configs,
            inner_loop_initializers,
            &collector,
            true,
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn run_with_diagnostics_inner<'a>(
        &self,
        blocks: &mut [BlockState],
        config: &AlmRunConfig,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
        inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
        collector: &DiagnosticCollector,
        take_month_results: bool,
    ) -> AlmRunResult {
        let start = std::time::Instant::now();
        let dispatcher = &self.event_dispatcher;

        // --- Validation phase ---
        match validate_alm_run_with_decrement_mode(
            blocks,
            config,
            asset_models,
            credited_rate_strategies,
            &self.products,
            assumptions_by_product,
            inner_loop_configs,
            inner_loop_initializers,
            self.decrement_mode,
        ) {
            Err(errors) => {
                // Record all validation errors as Critical diagnostics
                for err in &errors {
                    collector.alm_validation_error(&err.to_string());
                }
                let diagnostics = collector.snapshot();
                let diagnostic_summary = DiagnosticSummary::from_diagnostics(&diagnostics);
                return AlmRunResult {
                    block_results: HashMap::new(),
                    elapsed: start.elapsed(),
                    reconcile_elapsed: std::time::Duration::ZERO,
                    reserve_elapsed: std::time::Duration::ZERO,
                    reserve_timing_split: ReserveTimingSplit::default(),
                    block_month_elapsed: std::time::Duration::ZERO,
                    liability_step_elapsed: std::time::Duration::ZERO,
                    assurance_capture_elapsed: std::time::Duration::ZERO,
                    reconciliation_elapsed: std::time::Duration::ZERO,
                    diagnostics,
                    diagnostic_summary,
                    executed_krd_method: None,
                    krd_optimization: std::collections::BTreeMap::new(),
                    hedge_summary: std::collections::BTreeMap::new(),
                    reinsurance_summary: std::collections::BTreeMap::new(),
                    population_observations: Vec::new(),
                    population_verification: None,
                    contract_value_observations: Vec::new(),
                    contract_value_verification: None,
                    reinsurance_observations: Vec::new(),
                    reinsurance_verification: None,
                    reserve_coverage_verification: None,
                    asset_verification: None,
                    gpu_routing: self
                        .reserve_dispatcher
                        .is_some()
                        .then(actuarial_math::common::GpuRoutingReport::default),
                    gpu_routing_unavailable: false,
                    assurance_timing: AssuranceComponentTimings::default(),
                    monthly_diagnostic_counts: std::collections::BTreeMap::new(),
                    audit_expected_reserve_units: Vec::new(),
                    audit_produced_reserve_observations: Vec::new(),
                };
            }
            Ok(validation) => {
                // Record warnings as diagnostics
                for warn in &validation.warnings {
                    collector.alm_validation_warning(&warn.to_string());
                }
                dispatcher.emit(&AlmEvent::ValidationCompleted {
                    total_inforce: validation.total_inforce,
                    active_product_keys: validation.active_product_keys.len(),
                    warnings: validation.warnings.len(),
                });
            }
        }

        if self.active_reinsurance().is_some() {
            match self.validate_reinsurance(blocks, config, asset_models) {
                Err(errors) => {
                    for err in &errors {
                        collector.alm_validation_error(err);
                    }
                    let diagnostics = collector.snapshot();
                    let diagnostic_summary = DiagnosticSummary::from_diagnostics(&diagnostics);
                    return AlmRunResult {
                        block_results: HashMap::new(),
                        elapsed: start.elapsed(),
                        reconcile_elapsed: std::time::Duration::ZERO,
                        reserve_elapsed: std::time::Duration::ZERO,
                        reserve_timing_split: ReserveTimingSplit::default(),
                        block_month_elapsed: std::time::Duration::ZERO,
                        liability_step_elapsed: std::time::Duration::ZERO,
                        assurance_capture_elapsed: std::time::Duration::ZERO,
                        reconciliation_elapsed: std::time::Duration::ZERO,
                        diagnostics,
                        diagnostic_summary,
                        executed_krd_method: None,
                        krd_optimization: std::collections::BTreeMap::new(),
                        hedge_summary: std::collections::BTreeMap::new(),
                        reinsurance_summary: std::collections::BTreeMap::new(),
                        population_observations: Vec::new(),
                        population_verification: None,
                        contract_value_observations: Vec::new(),
                        contract_value_verification: None,
                        reinsurance_observations: Vec::new(),
                        reinsurance_verification: None,
                        reserve_coverage_verification: None,
                        asset_verification: None,
                        gpu_routing: self
                            .reserve_dispatcher
                            .is_some()
                            .then(actuarial_math::common::GpuRoutingReport::default),
                        gpu_routing_unavailable: false,
                        assurance_timing: AssuranceComponentTimings::default(),
                        monthly_diagnostic_counts: std::collections::BTreeMap::new(),
                        audit_expected_reserve_units: Vec::new(),
                        audit_produced_reserve_observations: Vec::new(),
                    };
                }
                Ok(report) => {
                    reinsurance::emit_validation_warnings(&report, collector);
                }
            }
        }

        // Mode 3 (`derive_from_yield`): when a credit spread table is configured
        // but has no curve for a basis's (rating, asset_class), that basis falls
        // back to the flat `spread_bps`. Warn once per missing pair here — once
        // per run, single-threaded — rather than in the per-policy reserve loop,
        // which would emit millions of identical diagnostics (REQ-037).
        if let (Some(cs), Some(configs)) = (self.credit_spreads.as_ref(), inner_loop_configs) {
            let mut warned: HashSet<(String, String)> = HashSet::new();
            for valuation in configs.values().flat_map(|c| &c.valuations) {
                if let Some(p) = &valuation.assumptions.discount_derive
                    && !cs.current.has_rating_curve(&p.rating, &p.asset_class)
                    && warned.insert((p.rating.clone(), p.asset_class.clone()))
                {
                    collector.alm_validation_warning(&format!(
                        "derive_from_yield: credit spread table has no curve for rating \
                             '{}' / asset_class '{}'; falling back to flat {} bps",
                        p.rating, p.asset_class, p.spread_bps
                    ));
                }
            }
        }

        dispatcher.emit(&AlmEvent::RunStarted {
            projection_months: config.projection_months,
            block_count: blocks.len(),
            seed_credited_rate: config.seed_credited_rate,
        });

        let scenario = self.scenario_state();
        let parallel_blocks = blocks.len() >= self.parallel_config.block_parallel_threshold;
        let batch_va_month = inner_loop_configs
            .is_some_and(|il| self.should_batch_va_month(blocks, il, parallel_blocks));

        // alm-time-zero (H1): month 0 is the t=0 inception (no march); months
        // 1..=N march. Extending to `0..=N` preserves N marched months while
        // adding the inception valuation point, so at output month m the policy
        // has duration m (not m+1) and the reserve is the duration-m value.
        for month in 0..=config.projection_months {
            dispatcher.emit(&AlmEvent::MonthStarted { month });

            let timed_block_month = |block: &mut BlockState| {
                let started = std::time::Instant::now();
                self.run_block_month(
                    block,
                    month,
                    config,
                    asset_models,
                    credited_rate_strategies,
                    assumptions_by_product,
                    inner_loop_configs,
                    inner_loop_initializers,
                    collector,
                    dispatcher,
                );
                scenario
                    .block_month_nanos
                    .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
            };
            if batch_va_month {
                let il = inner_loop_configs.expect("batch_va_month implies inner_loop_configs");
                if month == 0 {
                    self.precompute_batched_va_reserves(
                        blocks,
                        0,
                        config.economic_scenario.get(0),
                        il,
                        collector,
                        parallel_blocks,
                    );
                    if parallel_blocks {
                        blocks.par_iter_mut().for_each(|block| {
                            tracing::debug!(
                                target: "rips::alm::parallel",
                                kind = "block",
                                phase = "month0",
                                month,
                                block_id = %block.block_id,
                                on_rayon_worker = rayon::current_thread_index().is_some(),
                                "ALM parallel block dispatch"
                            );
                            timed_block_month(block);
                        });
                    } else {
                        blocks.iter_mut().for_each(timed_block_month);
                    }
                } else {
                    let outer_states: Vec<Option<BlockMonthOuterState>> = if parallel_blocks {
                        blocks
                            .par_iter_mut()
                            .map(|block| {
                                tracing::debug!(
                                    target: "rips::alm::parallel",
                                    kind = "block",
                                    phase = "outer",
                                    month,
                                    block_id = %block.block_id,
                                    on_rayon_worker = rayon::current_thread_index().is_some(),
                                    "ALM parallel block dispatch"
                                );
                                let started = std::time::Instant::now();
                                let st = self.run_block_month_step_outer(
                                    block,
                                    month,
                                    config,
                                    asset_models,
                                    credited_rate_strategies,
                                    assumptions_by_product,
                                    collector,
                                    dispatcher,
                                );
                                scenario.block_month_nanos.fetch_add(
                                    started.elapsed().as_nanos() as u64,
                                    Ordering::Relaxed,
                                );
                                st
                            })
                            .collect()
                    } else {
                        blocks
                            .iter_mut()
                            .map(|block| {
                                let started = std::time::Instant::now();
                                let st = self.run_block_month_step_outer(
                                    block,
                                    month,
                                    config,
                                    asset_models,
                                    credited_rate_strategies,
                                    assumptions_by_product,
                                    collector,
                                    dispatcher,
                                );
                                scenario.block_month_nanos.fetch_add(
                                    started.elapsed().as_nanos() as u64,
                                    Ordering::Relaxed,
                                );
                                st
                            })
                            .collect()
                    };
                    self.precompute_batched_va_reserves(
                        blocks,
                        month,
                        config.economic_scenario.get(month),
                        il,
                        collector,
                        parallel_blocks,
                    );
                    if parallel_blocks {
                        blocks
                            .par_iter_mut()
                            .zip(outer_states.into_par_iter())
                            .for_each(|(block, outer)| {
                                tracing::debug!(
                                    target: "rips::alm::parallel",
                                    kind = "block",
                                    phase = "finish",
                                    month,
                                    block_id = %block.block_id,
                                    on_rayon_worker = rayon::current_thread_index().is_some(),
                                    "ALM parallel block dispatch"
                                );
                                if let Some(st) = outer {
                                    let started = std::time::Instant::now();
                                    self.run_block_month_finish_reserves(
                                        block,
                                        month,
                                        config,
                                        asset_models,
                                        credited_rate_strategies,
                                        assumptions_by_product,
                                        inner_loop_configs,
                                        inner_loop_initializers,
                                        collector,
                                        dispatcher,
                                        st,
                                    );
                                    scenario.block_month_nanos.fetch_add(
                                        started.elapsed().as_nanos() as u64,
                                        Ordering::Relaxed,
                                    );
                                }
                            });
                    } else {
                        blocks
                            .iter_mut()
                            .zip(outer_states)
                            .for_each(|(block, outer)| {
                                if let Some(st) = outer {
                                    let started = std::time::Instant::now();
                                    self.run_block_month_finish_reserves(
                                        block,
                                        month,
                                        config,
                                        asset_models,
                                        credited_rate_strategies,
                                        assumptions_by_product,
                                        inner_loop_configs,
                                        inner_loop_initializers,
                                        collector,
                                        dispatcher,
                                        st,
                                    );
                                    scenario.block_month_nanos.fetch_add(
                                        started.elapsed().as_nanos() as u64,
                                        Ordering::Relaxed,
                                    );
                                }
                            });
                    }
                }
            } else if parallel_blocks {
                blocks.par_iter_mut().for_each(|block| {
                    tracing::debug!(
                        target: "rips::alm::parallel",
                        kind = "block",
                        phase = "full",
                        month,
                        block_id = %block.block_id,
                        on_rayon_worker = rayon::current_thread_index().is_some(),
                        "ALM parallel block dispatch"
                    );
                    timed_block_month(block);
                });
            } else {
                blocks.iter_mut().for_each(timed_block_month);
            }

            dispatcher.emit(&AlmEvent::MonthCompleted { month });
        }

        let elapsed = start.elapsed();
        let reconcile_start = std::time::Instant::now();
        dispatcher.emit(&AlmEvent::RunCompleted {
            projection_months: config.projection_months,
            elapsed,
        });

        let mut block_results = HashMap::with_capacity(blocks.len());
        let mut krd_optimization = std::collections::BTreeMap::new();
        for block in blocks.iter_mut() {
            if !block.asset_portfolio.krd_opt_events.is_empty() {
                let summary = krd_optimization_block_summary(&block.asset_portfolio.krd_opt_events);
                let sev = if summary.fallback_months > 0 || summary.transition_count > 1 {
                    crate::diagnostics::Severity::Warning
                } else {
                    crate::diagnostics::Severity::Info
                };
                collector.record(crate::diagnostics::Diagnostic {
                    severity: sev,
                    category: crate::diagnostics::DiagnosticCategory::KrdReinvestmentSummary,
                    context: crate::diagnostics::DiagnosticContext::alm(
                        &block.block_id,
                        config.projection_months,
                    ),
                    message: format!(
                        "krd reinvestment summary: optimized_months={} fallback_months={} \
                         pre_firing_months={} transitions={} max_krd_age_months={} \
                         mean_post_dv01_mismatch={:.2} sources=[{}] fallback_reasons={:?}",
                        summary.optimized_months,
                        summary.fallback_months,
                        summary.pre_firing_months,
                        summary.transition_count,
                        summary.max_krd_age_months_observed,
                        summary.mean_post_dv01_mismatch,
                        summary.sources_used.join(","),
                        summary.fallback_reasons,
                    ),
                });
                krd_optimization.insert(block.block_id.clone(), summary);
            }
            let months = if take_month_results {
                std::mem::take(&mut block.month_results)
            } else {
                block.month_results.clone()
            };
            block_results.insert(block.block_id.clone(), months);
        }

        let hedge_summary =
            hedging::collect_hedge_summaries(blocks, config.projection_months, collector);
        let reinsurance_summary = if self.active_reinsurance().is_some() {
            reinsurance::collect_reinsurance_summaries(
                &block_results,
                config.projection_months,
                collector,
            )
        } else {
            std::collections::BTreeMap::new()
        };
        let reconcile_started = std::time::Instant::now();
        let record_pop_err = |err: String| {
            collector.record(crate::diagnostics::Diagnostic {
                severity: crate::diagnostics::Severity::Error,
                category: crate::diagnostics::DiagnosticCategory::UnexpectedCalculationResult,
                context: crate::diagnostics::DiagnosticContext::alm(
                    "run",
                    config.projection_months,
                ),
                message: format!("population reconciliation failed to run: {err}"),
            });
        };
        let (pop_drain, population_observations, population_verification, pop_rec, pop_eval_obs) =
            match self.reconciliation_mode {
                actuarial_math::common::ReconciliationMode::FullAudit => {
                    let t0 = ComponentTimer::start();
                    let drained = Self::drain_evidence(
                        &scenario,
                        &scenario.population_observations,
                        run_state::AlmEvidence::PopulationObservations,
                        collector,
                        config.projection_months,
                    );
                    let obs: Vec<actuarial_math::common::PolicyMonthPopulationObservation> =
                        drained.map(Self::flatten_presized).unwrap_or_default();
                    let drain = t0.finish();
                    let (ver, rec) =
                        if scenario.is_tainted(run_state::AlmEvidence::PopulationObservations) {
                            (None, ComponentTiming::skipped())
                        } else {
                            let t = ComponentTimer::start();
                            let v = match population::reconcile_alm_population(
                                self.current_outer_scenario_index() as usize,
                                &obs,
                                &block_results,
                                &self.numerical_policy,
                            ) {
                                Ok(report) => Some(report),
                                Err(err) => {
                                    record_pop_err(err);
                                    None
                                }
                            };
                            (v, t.finish())
                        };
                    let eval = obs.len() as u64;
                    (drain, obs, ver, rec, eval)
                }
                actuarial_math::common::ReconciliationMode::InlineInvariants => {
                    use run_state::AlmEvidence as Ev;
                    let t0 = ComponentTimer::start();
                    let obs_drained = Self::drain_evidence(
                        &scenario,
                        &scenario.population_observations,
                        Ev::PopulationObservations,
                        collector,
                        config.projection_months,
                    );
                    let inline_drained = Self::drain_evidence(
                        &scenario,
                        &scenario.inline_population,
                        Ev::InlinePopulation,
                        collector,
                        config.projection_months,
                    );
                    let tainted = scenario.is_tainted(Ev::InlinePopulation)
                        || scenario.is_tainted(Ev::PopulationObservations);
                    let obs: Vec<actuarial_math::common::PolicyMonthPopulationObservation> =
                        if tainted {
                            Vec::new()
                        } else {
                            obs_drained.map(Self::flatten_presized).unwrap_or_default()
                        };
                    let drain = t0.finish();
                    let eval = scenario.inline_population_obs_count.load(Ordering::Relaxed);
                    let (ver, rec) = if tainted {
                        if let Ok(mut err) = scenario.inline_population_error.lock()
                            && let Some(msg) = err.take()
                        {
                            record_pop_err(msg);
                        }
                        (None, ComponentTiming::skipped())
                    } else if let Ok(mut err) = scenario.inline_population_error.lock()
                        && let Some(msg) = err.take()
                    {
                        record_pop_err(msg);
                        (None, ComponentTiming::skipped())
                    } else {
                        let t = ComponentTimer::start();
                        let mut merged = actuarial_math::common::PopulationInlineAccumulator::new();
                        if let Some(map) = inline_drained {
                            for (_, blk) in map {
                                merged.merge(blk.acc);
                            }
                        }
                        let v = match merged.finish(&self.numerical_policy) {
                            Ok(report) => Some(report),
                            Err(err) => {
                                record_pop_err(err);
                                None
                            }
                        };
                        (v, t.finish())
                    };
                    (drain, obs, ver, rec, eval)
                }
            };

        use run_state::AlmEvidence as Ev;
        let record_cv_err = |err: String| {
            collector.record(crate::diagnostics::Diagnostic {
                severity: crate::diagnostics::Severity::Error,
                category: crate::diagnostics::DiagnosticCategory::UnexpectedCalculationResult,
                context: crate::diagnostics::DiagnosticContext::alm(
                    "run",
                    config.projection_months,
                ),
                message: format!("contract-value reconciliation failed to run: {err}"),
            });
        };
        let (cv_drain, contract_value_observations, contract_value_verification, cv_rec, cv_eval) =
            match self.reconciliation_mode {
                actuarial_math::common::ReconciliationMode::FullAudit => {
                    let t0 = ComponentTimer::start();
                    let cv_drained = Self::drain_evidence(
                        &scenario,
                        &scenario.contract_value_observations,
                        Ev::ContractValueObservations,
                        collector,
                        config.projection_months,
                    );
                    let obs: Vec<actuarial_math::common::PolicyMonthContractValueObservation> =
                        cv_drained.map(Self::flatten_presized).unwrap_or_default();
                    let drain = t0.finish();
                    let eval = obs.len() as u64;
                    let (ver, rec) = if scenario.is_tainted(Ev::ContractValueObservations) {
                        (None, ComponentTiming::skipped())
                    } else {
                        let t = ComponentTimer::start();
                        let v = match contract_value::reconcile_alm_contract_values(
                            self.current_outer_scenario_index() as usize,
                            &obs,
                            &block_results,
                            &self.numerical_policy,
                        ) {
                            Ok(report) => Some(report),
                            Err(err) => {
                                record_cv_err(err);
                                None
                            }
                        };
                        (v, t.finish())
                    };
                    (drain, obs, ver, rec, eval)
                }
                actuarial_math::common::ReconciliationMode::InlineInvariants => {
                    let t0 = ComponentTimer::start();
                    let obs_drained = Self::drain_evidence(
                        &scenario,
                        &scenario.contract_value_observations,
                        Ev::ContractValueObservations,
                        collector,
                        config.projection_months,
                    );
                    let inline_drained = Self::drain_evidence(
                        &scenario,
                        &scenario.inline_contract_value,
                        Ev::InlineContractValue,
                        collector,
                        config.projection_months,
                    );
                    let tainted = scenario.is_tainted(Ev::InlineContractValue)
                        || scenario.is_tainted(Ev::ContractValueObservations);
                    let obs: Vec<actuarial_math::common::PolicyMonthContractValueObservation> =
                        if tainted {
                            Vec::new()
                        } else {
                            obs_drained.map(Self::flatten_presized).unwrap_or_default()
                        };
                    let drain = t0.finish();
                    let eval = scenario
                        .inline_contract_value_obs_count
                        .load(Ordering::Relaxed);
                    let (ver, rec) = if tainted {
                        if let Ok(mut err) = scenario.inline_contract_value_error.lock()
                            && let Some(msg) = err.take()
                        {
                            record_cv_err(msg);
                        }
                        (None, ComponentTiming::skipped())
                    } else if let Ok(mut err) = scenario.inline_contract_value_error.lock()
                        && let Some(msg) = err.take()
                    {
                        record_cv_err(msg);
                        (None, ComponentTiming::skipped())
                    } else {
                        let t = ComponentTimer::start();
                        let mut merged =
                            actuarial_math::common::ContractValueInlineAccumulator::new();
                        if let Some(map) = inline_drained {
                            for (_, blk) in map {
                                merged.merge(blk.acc);
                            }
                        }
                        let v = match merged.finish(&self.numerical_policy) {
                            Ok(report) => Some(report),
                            Err(err) => {
                                record_cv_err(err);
                                None
                            }
                        };
                        (v, t.finish())
                    };
                    (drain, obs, ver, rec, eval)
                }
            };

        let record_reins_err = |err: String| {
            collector.record(crate::diagnostics::Diagnostic {
                severity: crate::diagnostics::Severity::Error,
                category: crate::diagnostics::DiagnosticCategory::UnexpectedCalculationResult,
                context: crate::diagnostics::DiagnosticContext::alm(
                    "run",
                    config.projection_months,
                ),
                message: format!("reinsurance reconciliation failed to run: {err}"),
            });
        };
        let reins_drain_t = ComponentTimer::start();
        let (
            reinsurance_verification,
            reins_rec,
            reins_drain,
            reinsurance_observations,
            reins_eval_obs,
            reins_eval_credits,
            reins_ret_credits,
            reins_mode,
        ) = match self.reconciliation_mode {
            actuarial_math::common::ReconciliationMode::FullAudit => {
                let reins_obs_drained = Self::drain_evidence(
                    &scenario,
                    &scenario.reinsurance_observations,
                    run_state::AlmEvidence::ReinsuranceObservations,
                    collector,
                    config.projection_months,
                );
                let reins_roster_drained = Self::drain_evidence(
                    &scenario,
                    &scenario.reinsurance_roster,
                    run_state::AlmEvidence::ReinsuranceRoster,
                    collector,
                    config.projection_months,
                );
                let reins_credits_drained = Self::drain_evidence(
                    &scenario,
                    &scenario.reinsurance_credits_by_treaty,
                    run_state::AlmEvidence::ReinsuranceCredits,
                    collector,
                    config.projection_months,
                );
                let (obs, roster, credits, reins_ok) = match (
                    reins_obs_drained,
                    reins_roster_drained,
                    reins_credits_drained,
                ) {
                    (Some(obs), Some(roster), Some(credits)) => (
                        Self::flatten_presized(obs),
                        Self::flatten_presized(roster),
                        credits,
                        true,
                    ),
                    _ => (Vec::new(), Vec::new(), BTreeMap::new(), false),
                };
                let reins_drain = reins_drain_t.finish();
                let (obs_cnt, cred_cnt) = (obs.len() as u64, credits.len() as u64);
                let (ver, reins_rec) = if reins_ok
                    && (self.active_reinsurance().is_some()
                        || !obs.is_empty()
                        || !roster.is_empty())
                {
                    let t = ComponentTimer::start();
                    let ver = reinsurance_reconciliation::reconcile_alm_reinsurance(
                        self.current_outer_scenario_index() as usize,
                        config.projection_start_date,
                        &obs,
                        &roster,
                        &block_results,
                        &credits,
                        &self.numerical_policy,
                    )
                    .map_err(record_reins_err)
                    .ok();
                    (ver, t.finish())
                } else {
                    (None, ComponentTiming::skipped())
                };
                let mode = ver.as_ref().map(|_| {
                    actuarial_math::common::FamilyReconciliationMode::batch_only(
                        self.reconciliation_mode,
                    )
                });
                (
                    ver,
                    reins_rec,
                    reins_drain,
                    obs,
                    obs_cnt,
                    cred_cnt,
                    cred_cnt,
                    mode,
                )
            }
            actuarial_math::common::ReconciliationMode::InlineInvariants => {
                let inline_blocks = Self::drain_evidence(
                    &scenario,
                    &scenario.inline_reinsurance,
                    run_state::AlmEvidence::InlineReinsurance,
                    collector,
                    config.projection_months,
                );
                let (audit_obs, audit_obs_ok) = match Self::drain_evidence(
                    &scenario,
                    &scenario.reinsurance_observations,
                    run_state::AlmEvidence::ReinsuranceObservations,
                    collector,
                    config.projection_months,
                ) {
                    Some(m) => (Self::flatten_presized(m), true),
                    None => (Vec::new(), false),
                };
                let inline_err = scenario
                    .inline_reinsurance_error
                    .lock()
                    .ok()
                    .and_then(|mut g| g.take());
                let eval_obs = scenario
                    .inline_reinsurance_obs_count
                    .load(Ordering::Relaxed);
                let eval_credits = scenario
                    .inline_reinsurance_credit_bm_count
                    .load(Ordering::Relaxed);
                let reins_drain = reins_drain_t.finish();
                let (ver, reins_rec) = if let Some(err) = inline_err {
                    record_reins_err(err);
                    (None, ComponentTiming::skipped())
                } else if let (Some(blocks_map), true) = (inline_blocks, audit_obs_ok)
                    && (self.active_reinsurance().is_some()
                        || eval_obs > 0
                        || !blocks_map.is_empty())
                {
                    let t = ComponentTimer::start();
                    let mut it = blocks_map.into_values();
                    let mut merged = it.next().unwrap_or_default().acc;
                    for blk in it {
                        merged.merge(blk.acc);
                    }
                    let ver = merged
                        .finish(&self.numerical_policy)
                        .map_err(record_reins_err)
                        .ok();
                    (ver, t.finish())
                } else {
                    (None, ComponentTiming::skipped())
                };
                let mode = ver
                    .as_ref()
                    .map(|_| actuarial_math::common::FamilyReconciliationMode::inline());
                (
                    ver,
                    reins_rec,
                    reins_drain,
                    audit_obs,
                    eval_obs,
                    eval_credits,
                    0,
                    mode,
                )
            }
        };

        let record_rsv_err = |err: String| {
            collector.record(crate::diagnostics::Diagnostic {
                severity: crate::diagnostics::Severity::Error,
                category: crate::diagnostics::DiagnosticCategory::UnexpectedCalculationResult,
                context: crate::diagnostics::DiagnosticContext::alm(
                    "run",
                    config.projection_months,
                ),
                message: format!("reserve coverage verification failed to run: {err}"),
            });
        };
        let rsv_drain_t = ComponentTimer::start();
        let (
            reserve_coverage_verification,
            rsv_rec,
            rsv_drain,
            rsv_eval_count,
            rsv_ret_captures,
            rsv_mode,
            audit_expected_reserve_units,
            audit_produced_reserve_observations,
        ) = match self.reconciliation_mode {
            actuarial_math::common::ReconciliationMode::FullAudit => {
                let reserve_captures = Self::drain_evidence(
                    &scenario,
                    &scenario.reserve_coverage_captures,
                    run_state::AlmEvidence::ReserveCoverageCaptures,
                    collector,
                    config.projection_months,
                )
                .unwrap_or_default();
                let rsv_drain = rsv_drain_t.finish();
                let count = reserve_captures.len() as u64;
                let (audit_exp, audit_prod) = if self.audit_policy_ids.is_empty() {
                    (Vec::new(), Vec::new())
                } else {
                    (
                        reserve_captures
                            .values()
                            .flat_map(|c| c.expected.iter())
                            .filter(|u| self.audit_policy_ids.contains(&u.policy_id))
                            .cloned()
                            .collect(),
                        reserve_captures
                            .values()
                            .flat_map(|c| c.produced.iter())
                            .filter(|o| self.audit_policy_ids.contains(&o.policy_id))
                            .cloned()
                            .collect(),
                    )
                };
                #[cfg(test)]
                {
                    *scenario
                        .retained_produced_reserve_observations
                        .lock()
                        .expect("retained_produced_reserve_observations lock poisoned") =
                        reserve_captures
                            .values()
                            .flat_map(|c| c.produced.iter().cloned())
                            .collect();
                    *scenario
                        .retained_expected_reserve_units
                        .lock()
                        .expect("retained_expected_reserve_units lock poisoned") = reserve_captures
                        .values()
                        .flat_map(|c| c.expected.iter().cloned())
                        .collect();
                }
                let (ver, rsv_rec) = if count > 0 {
                    let t = ComponentTimer::start();
                    let ver = reserve_coverage::reconcile_alm_reserve_coverage(
                        reserve_captures,
                        &self.numerical_policy,
                        collector,
                    )
                    .map_err(record_rsv_err)
                    .ok();
                    (ver, t.finish())
                } else {
                    (None, ComponentTiming::skipped())
                };
                let mode = ver.as_ref().map(|_| {
                    actuarial_math::common::FamilyReconciliationMode::batch_only(
                        self.reconciliation_mode,
                    )
                });
                (
                    ver, rsv_rec, rsv_drain, count, count, mode, audit_exp, audit_prod,
                )
            }
            actuarial_math::common::ReconciliationMode::InlineInvariants => {
                let inline_blocks = Self::drain_evidence(
                    &scenario,
                    &scenario.inline_reserve_coverage,
                    run_state::AlmEvidence::InlineReserveCoverage,
                    collector,
                    config.projection_months,
                );
                let audit_exp = scenario
                    .audit_expected_reserve_units
                    .lock()
                    .ok()
                    .map(|mut m| std::mem::take(&mut *m).into_values().flatten().collect())
                    .unwrap_or_default();
                let audit_prod = scenario
                    .audit_produced_reserve_observations
                    .lock()
                    .ok()
                    .map(|mut m| std::mem::take(&mut *m).into_values().flatten().collect())
                    .unwrap_or_default();
                let inline_err = scenario
                    .inline_reserve_coverage_error
                    .lock()
                    .ok()
                    .and_then(|mut g| g.take());
                let inline_count = scenario
                    .inline_reserve_coverage_count
                    .load(Ordering::Relaxed);
                let rsv_drain = rsv_drain_t.finish();
                let (ver, rsv_rec) = if let Some(err) = inline_err {
                    record_rsv_err(err);
                    (None, ComponentTiming::skipped())
                } else if let Some(blocks_map) = inline_blocks
                    && inline_count > 0
                {
                    let t = ComponentTimer::start();
                    let mut it = blocks_map.into_values();
                    let mut merged = it.next().unwrap_or_default();
                    for acc in it {
                        merged.merge(acc);
                    }
                    let pts = reserve_coverage::build_independent_portfolio_totals(
                        &block_results,
                        &merged.portfolio_keys(),
                    );
                    let ver = merged
                        .finish(&pts, &self.numerical_policy)
                        .inspect(|r| {
                            reserve_coverage::escalate_reserve_coverage_failure(r, collector)
                        })
                        .map_err(record_rsv_err)
                        .ok();
                    (ver, t.finish())
                } else {
                    (None, ComponentTiming::skipped())
                };
                let mode = ver
                    .as_ref()
                    .map(|_| actuarial_math::common::FamilyReconciliationMode::inline());
                (
                    ver,
                    rsv_rec,
                    rsv_drain,
                    inline_count,
                    0,
                    mode,
                    audit_exp,
                    audit_prod,
                )
            }
        };

        let ast_drain_t = ComponentTimer::start();
        let asset_captures_opt = Self::drain_evidence(
            &scenario,
            &scenario.asset_captures,
            run_state::AlmEvidence::AssetCaptures,
            collector,
            config.projection_months,
        );
        let asset_tracker_count = if scenario.is_tainted(run_state::AlmEvidence::AssetBlockTrackers)
        {
            0
        } else {
            match scenario.lock_evidence(
                &scenario.asset_block_trackers,
                run_state::AlmEvidence::AssetBlockTrackers,
            ) {
                Ok(m) => m.len() as u64,
                Err(_) => 0,
            }
        };
        let ast_drain = ast_drain_t.finish();
        let has_positive_block_months = block_results
            .values()
            .any(|rs| rs.iter().any(|r| r.month > 0));
        let (asset_verification, ast_rec) = if let Some(ref asset_captures) = asset_captures_opt
            && (!asset_captures.is_empty() || has_positive_block_months)
        {
            let t = ComponentTimer::start();
            let sid = self.current_outer_scenario_index() as usize;
            let ver = match asset_reconciliation::reconcile_alm_assets(
                sid,
                asset_captures,
                &block_results,
                &self.numerical_policy,
            ) {
                Ok(report) => Some(report),
                Err(err) => {
                    collector.record(crate::diagnostics::Diagnostic {
                        severity: crate::diagnostics::Severity::Error,
                        category:
                            crate::diagnostics::DiagnosticCategory::UnexpectedCalculationResult,
                        context: crate::diagnostics::DiagnosticContext::alm(
                            "run",
                            config.projection_months,
                        ),
                        message: format!("asset reconciliation failed to run: {err}"),
                    });
                    None
                }
            };
            (ver, t.finish())
        } else {
            (None, ComponentTiming::skipped())
        };
        run_state::add_elapsed(
            &self.scenario_state().reconciliation_nanos,
            reconcile_started,
        );

        let prov_ev = run_state::AlmEvidence::StochasticReserveProvenance;
        if (scenario.stochastic_reserve_provenance.is_poisoned() || scenario.is_tainted(prov_ev))
            && {
                scenario.taint(prov_ev);
                !scenario.has_emitted_diagnostic(prov_ev)
            }
        {
            scenario.record_evidence_poison(
                collector,
                &EvidenceLockPoisoned::new(prov_ev),
                prov_ev,
                "run",
                config.projection_months,
            );
        }

        let (gpu_routing, gpu_routing_unavailable) = if self.reserve_dispatcher.is_some() {
            match Self::drain_evidence(
                &scenario,
                &scenario.gpu_routing,
                run_state::AlmEvidence::GpuRouting,
                collector,
                config.projection_months,
            ) {
                Some(report) => (Some(report), false),
                None => (None, true),
            }
        } else {
            (None, false)
        };
        let diagnostics = collector.snapshot();
        let diagnostic_summary = DiagnosticSummary::from_diagnostics(&diagnostics);
        let executed_krd_method = collector.executed_krd_method();
        let reconcile_elapsed = reconcile_start.elapsed();

        let assurance_capture_elapsed = std::time::Duration::from_nanos(
            scenario.assurance_capture_nanos.load(Ordering::Relaxed),
        );
        let assurance_timing = AssuranceComponentTimings {
            capture_worker_elapsed: assurance_capture_elapsed,
            population: FamilyAssuranceTiming {
                drain: pop_drain,
                reconcile: pop_rec,
                evaluated: vec![RetainedEvidence::new(
                    "policy_month_observations",
                    if population_verification.is_some() {
                        pop_eval_obs
                    } else {
                        0
                    },
                )],
                retained: vec![RetainedEvidence::new(
                    "policy_month_observations",
                    population_observations.len() as u64,
                )],
                mode: population_verification
                    .as_ref()
                    .map(|_| match self.reconciliation_mode {
                        actuarial_math::common::ReconciliationMode::FullAudit => {
                            actuarial_math::common::FamilyReconciliationMode::batch_only(
                                self.reconciliation_mode,
                            )
                        }
                        actuarial_math::common::ReconciliationMode::InlineInvariants => {
                            actuarial_math::common::FamilyReconciliationMode::inline()
                        }
                    }),
            },
            contract_value: FamilyAssuranceTiming {
                drain: cv_drain,
                reconcile: cv_rec,
                evaluated: vec![RetainedEvidence::new(
                    "policy_month_observations",
                    if contract_value_verification.is_some() {
                        cv_eval
                    } else {
                        0
                    },
                )],
                retained: vec![RetainedEvidence::new(
                    "policy_month_observations",
                    contract_value_observations.len() as u64,
                )],
                mode: contract_value_verification.as_ref().map(|_| {
                    match self.reconciliation_mode {
                        actuarial_math::common::ReconciliationMode::FullAudit => {
                            actuarial_math::common::FamilyReconciliationMode::batch_only(
                                self.reconciliation_mode,
                            )
                        }
                        actuarial_math::common::ReconciliationMode::InlineInvariants => {
                            actuarial_math::common::FamilyReconciliationMode::inline()
                        }
                    }
                }),
            },
            reinsurance: FamilyAssuranceTiming {
                drain: reins_drain,
                reconcile: reins_rec,
                evaluated: vec![
                    RetainedEvidence::new(
                        "policy_month_observations",
                        if reinsurance_verification.is_some() {
                            reins_eval_obs
                        } else {
                            0
                        },
                    ),
                    RetainedEvidence::new(
                        "treaty_credit_block_months",
                        if reinsurance_verification.is_some() {
                            reins_eval_credits
                        } else {
                            0
                        },
                    ),
                ],
                retained: vec![
                    RetainedEvidence::new(
                        "policy_month_observations",
                        reinsurance_observations.len() as u64,
                    ),
                    RetainedEvidence::new("treaty_credit_block_months", reins_ret_credits),
                ],
                mode: reins_mode,
            },
            reserve_coverage: FamilyAssuranceTiming {
                drain: rsv_drain,
                reconcile: rsv_rec,
                evaluated: vec![RetainedEvidence::new(
                    "block_month_captures",
                    if reserve_coverage_verification.is_some() {
                        rsv_eval_count
                    } else {
                        0
                    },
                )],
                retained: if matches!(
                    self.reconciliation_mode,
                    actuarial_math::common::ReconciliationMode::InlineInvariants
                ) {
                    vec![
                        RetainedEvidence::new("block_month_captures", 0),
                        RetainedEvidence::new(
                            "audit_expected_reserve_units",
                            audit_expected_reserve_units.len() as u64,
                        ),
                        RetainedEvidence::new(
                            "audit_produced_reserve_observations",
                            audit_produced_reserve_observations.len() as u64,
                        ),
                    ]
                } else {
                    vec![RetainedEvidence::new(
                        "block_month_captures",
                        rsv_ret_captures,
                    )]
                },
                mode: rsv_mode,
            },
            asset: FamilyAssuranceTiming {
                drain: ast_drain,
                reconcile: ast_rec,
                evaluated: vec![
                    RetainedEvidence::new(
                        "block_month_captures",
                        if asset_verification.is_some() {
                            asset_captures_opt.as_ref().map_or(0, |m| m.len()) as u64
                        } else {
                            0
                        },
                    ),
                    RetainedEvidence::new(
                        "block_trackers",
                        if asset_verification.is_some() {
                            asset_tracker_count
                        } else {
                            0
                        },
                    ),
                ],
                retained: vec![
                    RetainedEvidence::new(
                        "block_month_captures",
                        asset_captures_opt.as_ref().map_or(0, |m| m.len()) as u64,
                    ),
                    RetainedEvidence::new("block_trackers", asset_tracker_count),
                ],
                mode: asset_verification.as_ref().map(|_| {
                    actuarial_math::common::FamilyReconciliationMode::batch_only(
                        self.reconciliation_mode,
                    )
                }),
            },
        };
        let monthly_diagnostic_counts = collector.snapshot_monthly_counts();

        AlmRunResult {
            block_results,
            elapsed,
            reconcile_elapsed,
            reserve_elapsed: std::time::Duration::from_nanos(
                scenario.reserve_nanos.load(Ordering::Relaxed),
            ),
            reserve_timing_split: ReserveTimingSplit {
                firing: std::time::Duration::from_nanos(
                    scenario.reserve_firing_nanos.load(Ordering::Relaxed),
                ),
                carry: std::time::Duration::from_nanos(
                    scenario.reserve_carry_nanos.load(Ordering::Relaxed),
                ),
                no_work: std::time::Duration::from_nanos(
                    scenario.reserve_no_work_nanos.load(Ordering::Relaxed),
                ),
                carry_fast_path_policies: scenario.carry_fast_path_policies.load(Ordering::Relaxed),
                carry_fallback_path_policies: scenario
                    .carry_fallback_path_policies
                    .load(Ordering::Relaxed),
            },
            block_month_elapsed: std::time::Duration::from_nanos(
                scenario.block_month_nanos.load(Ordering::Relaxed),
            ),
            liability_step_elapsed: std::time::Duration::from_nanos(
                scenario.liability_step_nanos.load(Ordering::Relaxed),
            ),
            assurance_capture_elapsed,
            reconciliation_elapsed: std::time::Duration::from_nanos(
                scenario.reconciliation_nanos.load(Ordering::Relaxed),
            ),
            diagnostics,
            diagnostic_summary,
            executed_krd_method,
            krd_optimization,
            hedge_summary,
            reinsurance_summary,
            population_observations,
            population_verification,
            contract_value_observations,
            contract_value_verification,
            reinsurance_observations,
            reinsurance_verification,
            reserve_coverage_verification,
            asset_verification,
            gpu_routing,
            gpu_routing_unavailable,
            assurance_timing,
            monthly_diagnostic_counts,
            audit_expected_reserve_units,
            audit_produced_reserve_observations,
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn record_population_capture(
        &self,
        state: &Arc<run_state::ScenarioRunState>,
        block_id: &str,
        month: u32,
        month_result: &MonthlyBlockResult,
        obs: Vec<actuarial_math::common::PolicyMonthPopulationObservation>,
        partial: Option<actuarial_math::common::PopulationChunkPartial>,
        evaluated_count: u64,
        collector: &DiagnosticCollector,
    ) {
        use run_state::AlmEvidence as Ev;
        let bm = (block_id, month);
        match self.reconciliation_mode {
            actuarial_math::common::ReconciliationMode::FullAudit => {
                state.insert_bm(
                    &state.population_observations,
                    Ev::PopulationObservations,
                    bm,
                    obs,
                    collector,
                );
            }
            actuarial_math::common::ReconciliationMode::InlineInvariants => {
                if !state.is_tainted(Ev::InlinePopulation)
                    && let Some(part) = partial
                {
                    let sid = self.current_outer_scenario_index() as usize;
                    let rep = population::reported_totals_for_month(sid, block_id, month_result);
                    let mut blk =
                        match state.lock_evidence(&state.inline_population, Ev::InlinePopulation) {
                            Ok(mut g) => g.remove(block_id).unwrap_or_default(),
                            Err(err) => {
                                state.taint(Ev::InlinePopulation);
                                state.record_evidence_poison(
                                    collector,
                                    &err,
                                    Ev::InlinePopulation,
                                    block_id,
                                    month,
                                );
                                return;
                            }
                        };
                    if let Err(err) = blk.acc.absorb_block_month(
                        sid,
                        block_id,
                        month,
                        part,
                        rep.as_ref(),
                        &self.numerical_policy,
                    ) && let Ok(mut slot) = state.inline_population_error.lock()
                        && slot.is_none()
                    {
                        *slot = Some(err);
                    }
                    match state.lock_evidence(&state.inline_population, Ev::InlinePopulation) {
                        Ok(mut g) => {
                            g.insert(block_id.to_string(), blk);
                        }
                        Err(err) => {
                            state.taint(Ev::InlinePopulation);
                            state.record_evidence_poison(
                                collector,
                                &err,
                                Ev::InlinePopulation,
                                block_id,
                                month,
                            );
                            return;
                        }
                    }
                    if evaluated_count > 0 {
                        state
                            .inline_population_obs_count
                            .fetch_add(evaluated_count, Ordering::Relaxed);
                    }
                }
                if !obs.is_empty() {
                    state.insert_bm(
                        &state.population_observations,
                        Ev::PopulationObservations,
                        bm,
                        obs,
                        collector,
                    );
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn record_contract_value_capture(
        &self,
        state: &run_state::ScenarioRunState,
        block_id: &str,
        month: u32,
        month_result: &MonthlyBlockResult,
        obs: Vec<actuarial_math::common::PolicyMonthContractValueObservation>,
        partial: Option<actuarial_math::common::ContractValueChunkPartial>,
        evaluated_count: u64,
        collector: &DiagnosticCollector,
    ) {
        use run_state::AlmEvidence as Ev;
        let bm = (block_id, month);
        match self.reconciliation_mode {
            actuarial_math::common::ReconciliationMode::FullAudit => {
                state.insert_bm(
                    &state.contract_value_observations,
                    Ev::ContractValueObservations,
                    bm,
                    obs,
                    collector,
                );
            }
            actuarial_math::common::ReconciliationMode::InlineInvariants => {
                if !state.is_tainted(Ev::InlineContractValue) {
                    let sid = self.current_outer_scenario_index() as usize;
                    let rep = contract_value::reported_value_totals_for_month(
                        sid,
                        block_id,
                        month_result,
                    );
                    if partial.is_some() || rep.is_some() {
                        let mut blk = match state
                            .lock_evidence(&state.inline_contract_value, Ev::InlineContractValue)
                        {
                            Ok(mut g) => g.remove(block_id).unwrap_or_default(),
                            Err(err) => {
                                state.taint(Ev::InlineContractValue);
                                state.record_evidence_poison(
                                    collector,
                                    &err,
                                    Ev::InlineContractValue,
                                    block_id,
                                    month,
                                );
                                return;
                            }
                        };
                        if let Err(err) = blk.acc.absorb_block_month(
                            sid,
                            block_id,
                            month,
                            partial,
                            rep.as_ref(),
                            &self.numerical_policy,
                        ) {
                            state.taint(Ev::InlineContractValue);
                            if let Ok(mut slot) = state.inline_contract_value_error.lock()
                                && slot.is_none()
                            {
                                *slot = Some(err);
                            }
                        }
                        match state
                            .lock_evidence(&state.inline_contract_value, Ev::InlineContractValue)
                        {
                            Ok(mut g) => {
                                g.insert(block_id.to_string(), blk);
                            }
                            Err(err) => {
                                state.taint(Ev::InlineContractValue);
                                state.record_evidence_poison(
                                    collector,
                                    &err,
                                    Ev::InlineContractValue,
                                    block_id,
                                    month,
                                );
                                return;
                            }
                        }
                        if evaluated_count > 0 {
                            state
                                .inline_contract_value_obs_count
                                .fetch_add(evaluated_count, Ordering::Relaxed);
                        }
                    }
                }
                if !obs.is_empty() {
                    state.insert_bm(
                        &state.contract_value_observations,
                        Ev::ContractValueObservations,
                        bm,
                        obs,
                        collector,
                    );
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn record_reinsurance_capture(
        &self,
        state: &Arc<run_state::ScenarioRunState>,
        block_id: &str,
        month: u32,
        projection_start_date: NaiveDate,
        month_result: &MonthlyBlockResult,
        obs: Vec<actuarial_math::common::PolicyMonthReinsuranceObservation>,
        roster: Vec<actuarial_math::common::ReinsuranceCoveredObservation>,
        credits: BTreeMap<String, HashMap<String, f64>>,
        collector: &DiagnosticCollector,
    ) {
        use run_state::AlmEvidence as Ev;
        let bm = (block_id, month);
        match self.reconciliation_mode {
            actuarial_math::common::ReconciliationMode::FullAudit => {
                if !obs.is_empty() {
                    state.insert_bm(
                        &state.reinsurance_observations,
                        Ev::ReinsuranceObservations,
                        bm,
                        obs,
                        collector,
                    );
                }
                if !roster.is_empty() {
                    state.insert_bm(
                        &state.reinsurance_roster,
                        Ev::ReinsuranceRoster,
                        bm,
                        roster,
                        collector,
                    );
                }
                if !credits.is_empty() {
                    state.insert_bm(
                        &state.reinsurance_credits_by_treaty,
                        Ev::ReinsuranceCredits,
                        bm,
                        credits,
                        collector,
                    );
                }
            }
            actuarial_math::common::ReconciliationMode::InlineInvariants => {
                if self.active_reinsurance().is_none()
                    && obs.is_empty()
                    && roster.is_empty()
                    && credits.is_empty()
                    && month_result.reinsurance.is_none()
                {
                    return;
                }
                if state.is_tainted(Ev::InlineReinsurance) {
                    return;
                }
                let taint_inline = |err: &run_state::EvidenceLockPoisoned| {
                    state.taint(Ev::InlineReinsurance);
                    state.record_evidence_poison(
                        collector,
                        err,
                        Ev::InlineReinsurance,
                        block_id,
                        month,
                    );
                };
                let mut blk =
                    match state.lock_evidence(&state.inline_reinsurance, Ev::InlineReinsurance) {
                        Ok(mut g) => g.remove(block_id).unwrap_or_default(),
                        Err(err) => {
                            taint_inline(&err);
                            return;
                        }
                    };
                let sid = self.current_outer_scenario_index() as usize;
                let has_credits = !credits.is_empty();
                let bt = reinsurance_reconciliation::block_totals_for_month(
                    sid,
                    block_id,
                    month_result,
                    has_credits.then_some(&credits),
                );
                let (lr, curr_stat_credit) = reinsurance_reconciliation::ledger_row_for_month(
                    sid,
                    block_id,
                    projection_start_date,
                    month_result,
                    blk.prev_stat_credit,
                );
                blk.prev_stat_credit = curr_stat_credit;
                if let Err(err) = blk.acc.absorb_block_month_with_roster(
                    sid,
                    block_id,
                    month,
                    &obs,
                    &roster,
                    &bt,
                    lr.as_slice(),
                    &self.numerical_policy,
                ) && let Ok(mut slot) = state.inline_reinsurance_error.lock()
                    && slot.is_none()
                {
                    *slot = Some(err);
                }
                match state.lock_evidence(&state.inline_reinsurance, Ev::InlineReinsurance) {
                    Ok(mut g) => {
                        g.insert(block_id.to_string(), blk);
                    }
                    Err(err) => {
                        taint_inline(&err);
                        return;
                    }
                }
                if !obs.is_empty() {
                    state
                        .inline_reinsurance_obs_count
                        .fetch_add(obs.len() as u64, Ordering::Relaxed);
                }
                if has_credits {
                    state
                        .inline_reinsurance_credit_bm_count
                        .fetch_add(1, Ordering::Relaxed);
                }
                if !self.audit_policy_ids.is_empty() && !obs.is_empty() {
                    let audit_obs: Vec<_> = obs
                        .into_iter()
                        .filter(|o| {
                            !reinsurance_reconciliation::is_synthetic_settlement_policy(
                                &o.policy_id,
                            ) && self.audit_policy_ids.contains(&o.policy_id)
                        })
                        .collect();
                    if !audit_obs.is_empty() {
                        state.insert_bm(
                            &state.reinsurance_observations,
                            Ev::ReinsuranceObservations,
                            bm,
                            audit_obs,
                            collector,
                        );
                    }
                }
            }
        }
    }

    fn record_reserve_coverage_capture(
        &self,
        state: &Arc<run_state::ScenarioRunState>,
        block_id: &str,
        month: u32,
        cap: reserve_coverage::ReserveCoverageCapture,
        collector: &DiagnosticCollector,
    ) {
        use reserve_coverage::ReserveCoverageCapture as Rc;
        use run_state::AlmEvidence as Ev;
        let record_err = |err: String| {
            if let Ok(mut slot) = state.inline_reserve_coverage_error.lock()
                && slot.is_none()
            {
                *slot = Some(err);
            }
        };
        match (self.reconciliation_mode, cap) {
            (actuarial_math::common::ReconciliationMode::FullAudit, Rc::Batch(cap)) => {
                state.insert_bm(
                    &state.reserve_coverage_captures,
                    Ev::ReserveCoverageCaptures,
                    (block_id, month),
                    cap,
                    collector,
                );
            }
            (actuarial_math::common::ReconciliationMode::InlineInvariants, Rc::Inline(cap)) => {
                if state.is_tainted(Ev::InlineReserveCoverage) {
                    return;
                }
                if let Some(err) = cap.eval_error {
                    record_err(err);
                    return;
                }
                let bases: Vec<&str> = cap.basis_table_owned.iter().map(String::as_str).collect();
                let table = actuarial_math::common::ReserveCoverageBasisTable::new(bases);
                let mut local = actuarial_math::common::ReserveCoverageInlineAccumulator::new();
                if let Err(err) = local.absorb_streamed_block_month(
                    self.current_outer_scenario_index() as usize,
                    block_id,
                    month,
                    &table,
                    cap.partials,
                    &cap.policy_sums_by_slot,
                    &cap.bridges,
                    &self.numerical_policy,
                ) {
                    record_err(err);
                }
                let mut map = match state
                    .lock_evidence(&state.inline_reserve_coverage, Ev::InlineReserveCoverage)
                {
                    Ok(g) => g,
                    Err(err) => {
                        state.taint(Ev::InlineReserveCoverage);
                        state.record_evidence_poison(
                            collector,
                            &err,
                            Ev::InlineReserveCoverage,
                            block_id,
                            month,
                        );
                        return;
                    }
                };
                map.entry(block_id.to_string()).or_default().merge(local);
                drop(map);
                state
                    .inline_reserve_coverage_count
                    .fetch_add(1, Ordering::Relaxed);
                if !cap.audit_expected.is_empty()
                    && let Ok(mut m) = state.audit_expected_reserve_units.lock()
                {
                    m.insert((block_id.to_string(), month), cap.audit_expected);
                }
                if !cap.audit_produced.is_empty()
                    && let Ok(mut m) = state.audit_produced_reserve_observations.lock()
                {
                    m.insert((block_id.to_string(), month), cap.audit_produced);
                }
            }
            (mode, _) => {
                let msg = format!(
                    "reserve coverage capture mode mismatch in {block_id}@{month} for {mode:?}"
                );
                state.taint(Ev::InlineReserveCoverage);
                record_err(msg.clone());
                collector.record(crate::diagnostics::Diagnostic {
                    severity: crate::diagnostics::Severity::Critical,
                    category: crate::diagnostics::DiagnosticCategory::UnexpectedCalculationResult,
                    context: crate::diagnostics::DiagnosticContext::alm(block_id, month),
                    message: msg,
                });
            }
        }
    }

    /// Run one block for one month through the 6-phase loop.
    #[expect(clippy::too_many_arguments)]
    fn run_block_month<'a>(
        &self,
        block: &mut BlockState,
        month: u32,
        config: &AlmRunConfig,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
        inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
        collector: &DiagnosticCollector,
        dispatcher: &AlmEventDispatcher,
    ) {
        // alm-time-zero (H1): month 0 is the t=0 inception — no march, no cash
        // flows, no asset processing. Compute reserves on the unmarched issue
        // state and record the opening result, then return.
        if month == 0 {
            self.run_block_inception(
                block,
                config,
                asset_models,
                assumptions_by_product,
                inner_loop_configs,
                inner_loop_initializers,
                credited_rate_strategies,
                collector,
                dispatcher,
            );
            return;
        }
        if let Some(outer) = self.run_block_month_step_outer(
            block,
            month,
            config,
            asset_models,
            credited_rate_strategies,
            assumptions_by_product,
            collector,
            dispatcher,
        ) {
            self.run_block_month_finish_reserves(
                block,
                month,
                config,
                asset_models,
                credited_rate_strategies,
                assumptions_by_product,
                inner_loop_configs,
                inner_loop_initializers,
                collector,
                dispatcher,
                outer,
            );
        }
    }

    /// Phases 1–4 of a block-month (crediting, outer liability stepping, asset
    /// cash flows / reinvestment, month-end asset valuation). Returns `None`
    /// when a required credited-rate strategy or asset model is missing.
    #[expect(clippy::too_many_arguments)]
    fn run_block_month_step_outer<'a>(
        &self,
        block: &mut BlockState,
        month: u32,
        config: &AlmRunConfig,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        collector: &DiagnosticCollector,
        dispatcher: &AlmEventDispatcher,
    ) -> Option<BlockMonthOuterState> {
        let econ = config.economic_scenario.get(month);
        // Cache block_id once for the 6 block-level events.
        let block_id = block.block_id.clone();

        // Phase 1: Determine per-product credited rates.
        let p1 = self.phase1_determine_credited_rates(
            block,
            month,
            config,
            econ,
            credited_rate_strategies,
            &block_id,
            collector,
            dispatcher,
        )?;

        // Phase 2: Step policies forward and reduce post-step liability totals.
        let p2 = self.phase2_step_liabilities(
            block,
            month,
            config,
            econ,
            &p1,
            assumptions_by_product,
            &block_id,
            collector,
            dispatcher,
        );

        // Phase 3: Aggregate liability cash flows, block overhead, and reinsurance cash.
        let p3 = self.phase3_aggregate_cash_flows(
            &block_id,
            month,
            &p1.products_here,
            &p2.month_periods,
            p2.monthly_reinsurance.as_deref(),
            dispatcher,
        );

        let asset_model = match asset_models.get(&block.block_id) {
            Some(m) => m,
            None => {
                if self.reconciliation_mode
                    == actuarial_math::common::ReconciliationMode::InlineInvariants
                {
                    let state = self.scenario_state();
                    state.taint(run_state::AlmEvidence::InlinePopulation);
                    if let Ok(mut slot) = state.inline_population_error.lock()
                        && slot.is_none()
                    {
                        *slot = Some(format!(
                            "aborted block-month ({block_id}, {month}) missing asset model invalidated inline population continuity"
                        ));
                    }
                    state.taint(run_state::AlmEvidence::InlineContractValue);
                    if let Ok(mut slot) = state.inline_contract_value_error.lock()
                        && slot.is_none()
                    {
                        *slot = Some(format!(
                            "aborted block-month ({block_id}, {month}) missing asset model invalidated inline contract_value continuity"
                        ));
                    }
                }
                collector.record(crate::diagnostics::Diagnostic {
                    severity: crate::diagnostics::Severity::Critical,
                    category: crate::diagnostics::DiagnosticCategory::AssetModelMissing,
                    context: crate::diagnostics::DiagnosticContext::alm(&block_id, month)
                        .with_affected_policies(
                            block.policies.iter().map(|e| e.policy_id.as_str()),
                        ),
                    message: format!(
                        "No asset model for block '{}'; skipping month",
                        block.block_id
                    ),
                });
                return None;
            }
        };
        block.asset_portfolio.liability_account_value = p2.total_account_value;
        let cursors = AssetEventCursors::capture(&block.asset_portfolio);
        let opening_cash = block.asset_portfolio.cash;
        let phase3_asset_telemetry = asset_model.process_cash_flows_with_telemetry(
            &mut block.asset_portfolio,
            p3.cash_flows.net_cash_flow,
            econ,
        );
        let realized_gains =
            Self::drain_asset_cash_flow_diagnostics(block, month, &block_id, &cursors, collector);

        // Phase 3a: Dynamic VA hedge settlement (t-1 -> t) prior to Phase 4 valuation.
        let hedge_settlement = self
            .active_dynamic_hedging()
            .and_then(|cfg| hedging::run_hedge_settle(cfg, block, month, econ, collector));
        let hedge_phase3a_cash_delta = match hedge_settlement.as_ref() {
            Some(s) => s.phase3_cash_delta,
            None => 0.0,
        };

        // Phase 4: Month-end asset valuation.
        let phase4_valuation_telemetry =
            asset_model.month_end_valuation_with_telemetry(&mut block.asset_portfolio, econ);

        if dispatcher.wants(events::AlmEventKind::ValuationCompleted) {
            dispatcher.emit(&AlmEvent::ValuationCompleted {
                block_id: block_id.clone(),
                month,
                portfolio: Box::new(block.asset_portfolio.clone()),
            });
        }

        Some(BlockMonthOuterState {
            block_id,
            credited_rate: p1.credited_rate,
            parallel_policies: p2.parallel_policies,
            cash_flows: p3.cash_flows,
            by_product: p3.by_product,
            total_account_value: p2.total_account_value,
            inforce_after: p2.inforce_after,
            fractional_inforce: p2.fractional_inforce,
            total_face_amount: p3.total_face_amount,
            total_surrender_value: p3.total_surrender_value,
            total_guaranteed_cash_value: p3.total_guaranteed_cash_value,
            total_side_fund: p2.total_side_fund,
            total_side_fund_owed: p2.total_side_fund_owed,
            par_wl_flows: p3.par_wl_flows,
            realized_gains,
            sale_events_start: cursors.sale_events_start,
            dynamic_events_start: cursors.dynamic_events_start,
            phny_events_start: cursors.phny_events_start,
            shortfalls_start: cursors.shortfalls_start,
            hedge_settlement,
            monthly_reinsurance: p2.monthly_reinsurance,
            population_observations: p2.population_observations,
            population_inline: p2.population_inline,
            population_evaluated_count: p2.population_evaluated_count,
            contract_value_observations: p2.contract_value_observations,
            contract_value_inline: p2.contract_value_inline,
            contract_value_evaluated_count: p2.contract_value_evaluated_count,
            reinsurance_observations: p2.reinsurance_observations,
            reinsurance_roster: p2.reinsurance_roster,
            opening_cash,
            phase3_asset_telemetry,
            phase4_valuation_telemetry,
            hedge_phase3a_cash_delta,
        })
    }

    /// Phase 1: Discover distinct products in `block`, determine per-product
    /// credited rates, store `block.credited_rates`, and emit
    /// `AlmEvent::CreditedRateDetermined`.
    #[expect(clippy::too_many_arguments)]
    fn phase1_determine_credited_rates(
        &self,
        block: &mut BlockState,
        month: u32,
        config: &AlmRunConfig,
        econ: &MonthlyEconomicData,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        block_id: &str,
        collector: &DiagnosticCollector,
        dispatcher: &AlmEventDispatcher,
    ) -> Option<Phase1CreditingOutcome> {
        // Fuse distinct product discovery, crediting-product detection, and
        // in-force counting into a single pass over `block.policies`.
        let mut products_set: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        let mut crediting: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        let mut inforce_count: usize = 0;
        for e in &block.policies {
            products_set.insert(e.product_id.as_str());
            if self
                .products
                .get(&e.product_key)
                .is_none_or(|p| p.credits_interest())
            {
                crediting.insert(e.product_id.as_str());
            }
            if e.state.is_inforce() {
                inforce_count += 1;
            }
        }
        let products_here: Vec<String> = products_set.into_iter().map(str::to_string).collect();
        let mut credited_rates: BTreeMap<String, f64> = BTreeMap::new();
        let prior_earned = block
            .earned_rate_history
            .last()
            .copied()
            .unwrap_or_else(|| self.seed_rate_for(&block.block_id, config));

        for product_id in &products_here {
            if !crediting.contains(product_id.as_str()) {
                continue;
            }
            let rate = if month == 1 {
                self.seed_rate_for(&block.block_id, config)
            } else {
                // Strategies are keyed by product. Falling back to the block id
                // keeps every run that predates per-product strategies working:
                // after phase 1b a one-product block's id IS its product id, so
                // the fallback is the same lookup.
                let strategy = match credited_rate_strategies
                    .get(product_id)
                    .or_else(|| credited_rate_strategies.get(&block.block_id))
                {
                    Some(s) => s,
                    None => {
                        collector.record(crate::diagnostics::Diagnostic {
                            severity: crate::diagnostics::Severity::Critical,
                            category:
                                crate::diagnostics::DiagnosticCategory::CreditedRateStrategyMissing,
                            context: crate::diagnostics::DiagnosticContext::alm(block_id, month)
                                .with_affected_policies(
                                    block
                                        .policies
                                        .iter()
                                        .filter(|e| e.product_id == *product_id)
                                        .map(|e| e.policy_id.as_str()),
                                ),
                            message: format!(
                                "No credited rate strategy for product '{product_id}' in block \
                                 '{}'; skipping month",
                                block.block_id
                            ),
                        });
                        return None;
                    }
                };
                let empty: Vec<f64> = Vec::new();
                let ctx = CreditedRateContext {
                    month,
                    prior_month_portfolio: &block.asset_portfolio,
                    prior_month_earned_rate: prior_earned,
                    economic_data: econ,
                    earned_rate_history: &block.earned_rate_history,
                    credited_rate_history: block
                        .credited_rate_histories
                        .get(product_id)
                        .unwrap_or(&empty),
                };
                strategy.credited_rate(&ctx)
            };
            credited_rates.insert(product_id.clone(), rate);
        }

        block.credited_rates = credited_rates;

        // The block summary: one number for the event, the stored result and
        // `net_spread`. Weighted by account value, so it is the rate the block
        // actually credited rather than an unweighted average of promises. With
        // one product in the block it IS that product's rate.
        let credited_rate = block.weighted_credited_rate();

        dispatcher.emit(&AlmEvent::CreditedRateDetermined {
            block_id: block_id.to_string(),
            month,
            credited_rate,
        });

        Some(Phase1CreditingOutcome {
            products_here,
            inforce_count,
            credited_rate,
        })
    }

    /// Phase 3 (liability side): Aggregate block + per-product cash flows,
    /// inforce benefit totals, block overhead adjustments, and reinsurance cash
    /// settlement, then emit `AlmEvent::CashFlowsProcessed`.
    fn phase3_aggregate_cash_flows(
        &self,
        block_id: &str,
        month: u32,
        products_here: &[String],
        month_periods: &[(usize, MonthlyPeriod)],
        monthly_reinsurance: Option<&actuarial_math::reinsurance::MonthlyBlockReinsurance>,
        dispatcher: &AlmEventDispatcher,
    ) -> Phase3CashFlowsOutcome {
        // Single-pass aggregation into block totals and per-product totals in
        // policy order (bit-identical to separate passes).
        let (mut cash_flows, by_product) =
            aggregate_block_and_by_product(month_periods, products_here);

        // Insurance in force, WEIGHTED BY INFORCE, fused with par WL memo flows.
        let mut total_face_amount = 0.0;
        let mut total_surrender_value = 0.0;
        let mut total_guaranteed_cash_value = 0.0;
        let mut par_wl_flows = ParWlBlockTotals::default();
        for (_, p) in month_periods {
            total_face_amount += p.death_benefit * p.eom_inforce;
            total_surrender_value += p.surrender_value * p.eom_inforce;
            total_guaranteed_cash_value += p.guaranteed_cash_value * p.eom_inforce;
            if let Some(d) = p.par_wl.as_deref() {
                par_wl_flows.add_flows(d);
            }
        }

        // Block-level expense adjustments (general overhead): add to
        // expenses_paid and subtract from net_cash_flow so the asset model
        // reinvests correctly. The transaction generator maps expenses_paid to
        // a CashFlowCategory::Custom("expense_charge") ledger entry, so
        // double-entry is preserved without any additional wiring.
        //
        // Since 2026-09-12 this is the ONLY thing in `expenses_paid`, and so
        // the only thing reaching the G&A account. The per-policy charges the
        // march produces land in `policy_charges_deducted` and post nowhere:
        // a deduction from account value is not a company expense.
        if let Some(adj) = self.block_adjustments.get(block_id) {
            // Each adjustment at THIS month: a dated commitment contributes
            // nothing before it starts or after it ends (block_adjustments.rs).
            let overhead: f64 = adj
                .expense_adjustments
                .iter()
                .map(|e| e.amount_at(month))
                .sum();
            if overhead != 0.0 {
                cash_flows.expenses_paid += overhead;
                cash_flows.net_cash_flow -= overhead;
            }
        }

        // Reinsurance cash settlement (REQ-201): fold net ceded cash flow
        // (`recoveries + commission - ceded_premium - yrt_premium`) into
        // `net_cash_flow` prior to `asset_model.process_cash_flows` so
        // `AssetPortfolio.cash` reconciles identically with GL Cash `00110100`.
        // Skipping zero leaves null-case runs 0-ULP bit-identical.
        if let Some(reins) = monthly_reinsurance
            && reins.net_ceded_cash_flow != 0.0
        {
            cash_flows.net_cash_flow += reins.net_ceded_cash_flow;
        }

        if dispatcher.wants(events::AlmEventKind::CashFlowsProcessed) {
            dispatcher.emit(&AlmEvent::CashFlowsProcessed {
                block_id: block_id.to_string(),
                month,
                cash_flows: cash_flows.clone(),
            });
        }

        Phase3CashFlowsOutcome {
            cash_flows,
            by_product,
            total_face_amount,
            total_surrender_value,
            total_guaranteed_cash_value,
            par_wl_flows,
        }
    }

    /// Record purchase-time PHNY, forced-sale, liquidation-shortfall,
    /// dynamic-allocation, and KRD reinvestment optimizer diagnostics appended
    /// during Phase 3, returning total realized gain/loss from forced sales.
    fn drain_asset_cash_flow_diagnostics(
        block: &BlockState,
        month: u32,
        block_id: &str,
        cursors: &AssetEventCursors,
        collector: &DiagnosticCollector,
    ) -> f64 {
        // Record purchase-time PHNY events into diagnostics
        // (reinvest-scenario-yields R3, REQ-221): pushed by reinvest() on
        // first threshold crossings. Slice from `phny_events_start` (plus month
        // guard) so we only inspect events added this month.
        for ev in block.asset_portfolio.phny_events[cursors.phny_events_start..]
            .iter()
            .filter(|ev| ev.month == month)
        {
            collector.record(crate::diagnostics::Diagnostic {
                severity: crate::diagnostics::Severity::Warning,
                category: crate::diagnostics::DiagnosticCategory::PhnyReviewThreshold,
                context: crate::diagnostics::DiagnosticContext::alm(block_id, ev.month),
                message: format!(
                    "purchase-time PHNY[{}/{}@{}mo (month {})]: {} — AG 53 review threshold",
                    block.block_id,
                    ev.class,
                    ev.tenor_months,
                    ev.month,
                    ev.summary()
                ),
            });
        }

        // Record this month's forced sales and liquidation shortfalls
        // (reinvest-liquidation R5, REQ-431/441). sale_events is the
        // retained audit record of the run; record-once by slicing from
        // `sale_events_start` (plus month guard). realized_gains feeds
        // MonthlyBlockResult and, downstream, the R4030 ledger transaction.
        let mut realized_gains = 0.0;
        for ev in block.asset_portfolio.sale_events[cursors.sale_events_start..]
            .iter()
            .filter(|ev| ev.month == month)
        {
            realized_gains += ev.realized_gl;
            collector.record(crate::diagnostics::Diagnostic {
                severity: crate::diagnostics::Severity::Info,
                category: crate::diagnostics::DiagnosticCategory::ForcedSale,
                context: crate::diagnostics::DiagnosticContext::alm(block_id, month),
                message: format!(
                    "forced sale: {} ({}) par {:.2} book {:.2} proceeds {:.2} \
                     realized G/L {:.2}",
                    ev.holding_id,
                    ev.asset_class,
                    ev.par_sold,
                    ev.book_sold,
                    ev.proceeds,
                    ev.realized_gl
                ),
            });
        }
        for &(m, residual, unsellable) in block.asset_portfolio.liquidation_shortfalls
            [cursors.shortfalls_start..]
            .iter()
            .filter(|(m, _, _)| *m == month)
        {
            collector.record(crate::diagnostics::Diagnostic {
                severity: crate::diagnostics::Severity::Warning,
                category: crate::diagnostics::DiagnosticCategory::LiquidationShortfall,
                context: crate::diagnostics::DiagnosticContext::alm(block_id, m),
                message: format!(
                    "liquidation shortfall: {residual:.2} uncovered after exhausting \
                     sellable assets; {unsellable:.2} held in stress-unsellable classes \
                     (BMA constraint) — cash remains negative",
                ),
            });
        }

        // Record dynamic-allocation selection changes (R6 REQ-540):
        // change-only events, month-matched record-once.
        for (m, old, new) in block.asset_portfolio.dynamic_events[cursors.dynamic_events_start..]
            .iter()
            .filter(|(m, _, _)| *m == month)
        {
            collector.record(crate::diagnostics::Diagnostic {
                severity: crate::diagnostics::Severity::Info,
                category: crate::diagnostics::DiagnosticCategory::DynamicAllocationApplied,
                context: crate::diagnostics::DiagnosticContext::alm(block_id, *m),
                message: format!(
                    "dynamic allocation: {old} → {new} (effective for this month's purchases)"
                ),
            });
        }

        // Drain KRD reinvestment optimizer events for this month
        // (`spec/krd-reinvestment-optimizer` REQ-205, REQ-502–505, REQ-601).
        for ev in &block.asset_portfolio.krd_opt_events[cursors.krd_events_start..] {
            match ev {
                KrdOptimizationEvent::PreFirstFiring {
                    month: m,
                    fallback_source,
                } if !cursors.had_pre_firing => {
                    collector.record(crate::diagnostics::Diagnostic {
                        severity: crate::diagnostics::Severity::Info,
                        category: crate::diagnostics::DiagnosticCategory::KrdReinvestmentOptimized,
                        context: crate::diagnostics::DiagnosticContext::alm(block_id, *m),
                        message: format!(
                            "krd reinvestment pre-first-firing: no liability KRD published yet; \
                             falling through to '{fallback_source}'"
                        ),
                    });
                }
                KrdOptimizationEvent::PreFirstFiring { .. } => {}
                KrdOptimizationEvent::Optimized {
                    month: m,
                    krd_as_of_month,
                    krd_age_months,
                    source,
                    pre_l2_mismatch,
                    post_l2_mismatch,
                    pre_dv01_mismatch,
                    post_dv01_mismatch,
                    residual_dv01_by_tenor,
                    unmatched_liability_tenors,
                    expected_net_yield,
                    binding_constraints,
                    partial_coverage_ratio,
                } => {
                    let tenor_summary: Vec<String> = residual_dv01_by_tenor
                        .iter()
                        .map(|(t, d)| format!("{t}m:{d:+.2}"))
                        .collect();
                    collector.record(crate::diagnostics::Diagnostic {
                        severity: crate::diagnostics::Severity::Info,
                        category: crate::diagnostics::DiagnosticCategory::KrdReinvestmentOptimized,
                        context: crate::diagnostics::DiagnosticContext::alm(block_id, *m),
                        message: format!(
                            "krd reinvestment optimized: source={} krd_as_of_month={} \
                             krd_age_months={} l2={pre_l2_mismatch:.4}→{post_l2_mismatch:.4} \
                             dv01={pre_dv01_mismatch:.2}→{post_dv01_mismatch:.2} \
                             net_yield={:.4}% residuals_dv01=[{}] binding=[{}]",
                            source.as_str(),
                            krd_as_of_month,
                            krd_age_months,
                            expected_net_yield * 100.0,
                            tenor_summary.join(", "),
                            binding_constraints.join(", "),
                        ),
                    });
                    if !unmatched_liability_tenors.is_empty() {
                        collector.record(crate::diagnostics::Diagnostic {
                            severity: crate::diagnostics::Severity::Warning,
                            category:
                                crate::diagnostics::DiagnosticCategory::KrdReinvestmentFallback,
                            context: crate::diagnostics::DiagnosticContext::alm(block_id, *m),
                            message: format!(
                                "krd reinvestment unmatched liability tenors {:?} not present on \
                                 asset discount curve (excluded from QP objective)",
                                unmatched_liability_tenors
                            ),
                        });
                    }
                    if let Some((cov, tot)) = partial_coverage_ratio {
                        collector.record(crate::diagnostics::Diagnostic {
                            severity: crate::diagnostics::Severity::Warning,
                            category:
                                crate::diagnostics::DiagnosticCategory::KrdReinvestmentFallback,
                            context: crate::diagnostics::DiagnosticContext::alm(block_id, *m),
                            message: format!(
                                "krd reinvestment optimizing under allow_partial_coverage=true: \
                                 liability KRD covers {cov}/{tot} in-force policies"
                            ),
                        });
                    }
                    if *source == LiabilityKrdSource::VaDiscountOnly
                        && !cursors.had_va_discount_only
                    {
                        collector.record(crate::diagnostics::Diagnostic {
                            severity: crate::diagnostics::Severity::Warning,
                            category:
                                crate::diagnostics::DiagnosticCategory::KrdReinvestmentDiscountOnlyVa,
                            context: crate::diagnostics::DiagnosticContext::alm(block_id, *m),
                            message: "krd reinvestment consuming VA discount-only krd_profile: \
                                      separate-account returns are held fixed and equity/fund-return \
                                      rate coupling is excluded (va_discount_only)"
                                .to_string(),
                        });
                    }
                }
                KrdOptimizationEvent::Fallback {
                    month: m,
                    reason,
                    fallback_source,
                } => {
                    collector.record(crate::diagnostics::Diagnostic {
                        severity: crate::diagnostics::Severity::Warning,
                        category: crate::diagnostics::DiagnosticCategory::KrdReinvestmentFallback,
                        context: crate::diagnostics::DiagnosticContext::alm(block_id, *m),
                        message: format!(
                            "krd reinvestment fallback ({}): {reason:?}; fell back to '{fallback_source}'",
                            reason.code()
                        ),
                    });
                }
            }
        }

        realized_gains
    }

    /// Phases 5–6 of a block-month (reserves, earned rate, trace emission,
    /// `MonthlyBlockResult` assembly).
    #[expect(clippy::too_many_arguments)]
    fn run_block_month_finish_reserves<'a>(
        &self,
        block: &mut BlockState,
        month: u32,
        config: &AlmRunConfig,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
        inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
        collector: &DiagnosticCollector,
        dispatcher: &AlmEventDispatcher,
        outer: BlockMonthOuterState,
    ) {
        let BlockMonthOuterState {
            block_id,
            credited_rate,
            parallel_policies,
            cash_flows,
            by_product,
            total_account_value,
            inforce_after,
            fractional_inforce,
            total_face_amount,
            total_surrender_value,
            total_guaranteed_cash_value,
            total_side_fund,
            total_side_fund_owed,
            par_wl_flows,
            realized_gains,
            sale_events_start,
            dynamic_events_start,
            phny_events_start,
            shortfalls_start,
            hedge_settlement,
            monthly_reinsurance,
            population_observations,
            population_inline,
            population_evaluated_count,
            contract_value_observations,
            contract_value_inline,
            contract_value_evaluated_count,
            reinsurance_observations: mut phase2_reins_obs,
            reinsurance_roster: mut phase2_reins_roster,
            opening_cash,
            phase3_asset_telemetry,
            phase4_valuation_telemetry,
            hedge_phase3a_cash_delta,
        } = outer;
        let econ = config.economic_scenario.get(month);
        let Some(asset_model) = asset_models.get(&block.block_id) else {
            return;
        };

        // Phase 5: Reserves (periodic) via unified ValuationCoordinator (`REQ-301`)
        let valuation_date = config
            .projection_start_date
            .checked_add_months(Months::new(month))
            .unwrap_or(config.projection_start_date);
        let coordinator = ValuationCoordinator {
            orchestrator: self,
            inner_loop_configs,
            inner_loop_initializers,
            assumptions_by_product,
            credited_rate_strategies: Some(credited_rate_strategies),
        };
        let BlockValuationOutcome {
            total_reserves,
            reserve_movements,
            par_wl_levels,
            monthly_reinsurance,
            reinsurance_credits_by_treaty,
            reinsurance_observations: settlement_reins_obs,
            reinsurance_roster: settlement_reins_roster,
            va_greeks,
            ul_greeks,
            reserve_coverage,
        } = coordinator.evaluate_block_month(
            BlockValuationRequest {
                block,
                block_id: &block_id,
                month,
                valuation_date,
                credited_rate,
                parallel_policies,
                econ,
                economic_scenario: &config.economic_scenario,
                asset_model: Some(asset_model.as_ref()),
                existing_reinsurance: monthly_reinsurance,
                emit_reserves_event: true,
            },
            collector,
            dispatcher,
        );

        // Phase 6: Record earned rate and results.
        // Default (None / FromAssets): the asset-portfolio earned rate
        // (loan-excluded book yield) — byte-identical to the pre-feature path.
        // An explicit Flat / Vector outer-loop spec substitutes a controlled
        // earned-rate path (verification / illustration runs).
        let earned_rate = self
            .block_outer_earned_rates
            .get(&block.block_id)
            .or(self.outer_loop_earned_rate.as_ref())
            .and_then(|spec| spec.outer_loop_rate(month))
            .unwrap_or_else(|| asset_model.earned_rate(&block.asset_portfolio, econ));
        block.earned_rate_history.push(earned_rate);
        block.push_credited_rates();
        // Par WL's year-to-date earned rate, and the scale at a calendar year
        // end (spec/par-wl D-10): the month whose span ends on or after a
        // December 31 it began before.
        if !block.dividend_scales.is_empty() {
            block.close_dividend_month(
                earned_rate,
                block.asset_portfolio.earning_base(),
                month_ends_a_calendar_year(config.projection_start_date, month),
            );
        }

        let policy_count = inforce_after;

        // ── Phase 1 calculation-trace: block-level aggregates ─────
        // Always emit when a trace collector is attached AND this
        // block's scope is in the filter set. The orchestrator auto-
        // includes `block:{block_id}` for every block that contains
        // an audit-flagged policy; callers can also opt in
        // additional blocks explicitly.
        if let Some(ref trace) = self.trace {
            if trace.should_record_block(&block.block_id) {
                let prior_mv = block
                    .month_results
                    .last()
                    .map(|r| r.ending_asset_portfolio.market_value)
                    .unwrap_or(block.asset_portfolio.market_value);
                emit_block_trace(
                    trace,
                    &block.block_id,
                    month,
                    &block.asset_portfolio,
                    earned_rate,
                    prior_mv,
                    &cash_flows,
                    total_account_value,
                    fractional_inforce,
                );
            }
            emit_holding_trace(trace, &block.block_id, month, &block.asset_portfolio);
        }

        let pre_rebalance_cash = block.asset_portfolio.cash;
        let hedge_attribution = self.active_dynamic_hedging().and_then(|cfg| {
            hedging::run_hedge_rebalance(
                cfg,
                block,
                month,
                econ,
                hedge_settlement,
                va_greeks.as_ref(),
                &total_reserves,
                total_account_value,
                &cash_flows,
                collector,
            )
        });
        let hedge_net_settlement =
            hedge_phase3a_cash_delta + (block.asset_portfolio.cash - pre_rebalance_cash);
        let capture_started = std::time::Instant::now();
        let state = self.scenario_state();
        let asset_capture = {
            let sid = self.current_outer_scenario_index() as usize;
            match state.lock_evidence(
                &state.asset_block_trackers,
                run_state::AlmEvidence::AssetBlockTrackers,
            ) {
                Ok(mut map) => {
                    let tracker = map.entry(block_id.clone()).or_default();
                    Some(asset_reconciliation::build_block_month_capture(
                        asset_reconciliation::CaptureInputs {
                            scenario_id: sid,
                            block_id: &block_id,
                            month,
                            opening_cash,
                            liability_net_cash_flow: cash_flows.net_cash_flow,
                            hedge_net_settlement,
                            realized_gains,
                            portfolio: &block.asset_portfolio,
                            phase3: phase3_asset_telemetry,
                            phase4: phase4_valuation_telemetry,
                        },
                        tracker,
                    ))
                }
                Err(err) => {
                    state.record_evidence_poison(
                        collector,
                        &err,
                        run_state::AlmEvidence::AssetBlockTrackers,
                        &block_id,
                        month,
                    );
                    None
                }
            }
        };
        if let Some(capture) = asset_capture {
            use run_state::AlmEvidence as Ev;
            state.insert_bm(
                &state.asset_captures,
                Ev::AssetCaptures,
                (&block_id, month),
                capture,
                collector,
            );
        }
        run_state::add_elapsed(
            &self.scenario_state().assurance_capture_nanos,
            capture_started,
        );

        // Snapshot only this month's events (and omit holding vectors when
        // `retain_monthly_holdings` is false) so retained `MonthlyBlockResult`
        // snapshots stay O(M) rather than O(M²) while keeping live
        // `block.asset_portfolio` intact.
        let ending_asset_portfolio = block.asset_portfolio.snapshot_for_month(
            self.retain_monthly_holdings,
            sale_events_start,
            dynamic_events_start,
            phny_events_start,
            shortfalls_start,
        );

        let result = MonthlyBlockResult {
            month,
            credited_rate,
            earned_rate,
            cash_flows,
            by_product,
            ending_asset_portfolio,
            total_account_value,
            total_reserves,
            reserve_movements,
            total_policy_loans: block.asset_portfolio.policy_loans,
            policy_count,
            total_eom_inforce: fractional_inforce,
            total_face_amount,
            total_surrender_value,
            total_guaranteed_cash_value,
            total_side_fund,
            total_side_fund_owed,
            par_wl: ParWlBlockTotals {
                dividend_liability: par_wl_levels.dividend_liability,
                pua_face_in_force: par_wl_levels.pua_face_in_force,
                ..par_wl_flows
            },
            realized_gains,
            va_greeks,
            ul_greeks,
            hedge_attribution,
            reinsurance: monthly_reinsurance,
        };

        let capture_started = std::time::Instant::now();
        self.record_population_capture(
            &state,
            &block_id,
            month,
            &result,
            population_observations,
            population_inline,
            population_evaluated_count,
            collector,
        );
        self.record_contract_value_capture(
            &state,
            &block_id,
            month,
            &result,
            contract_value_observations,
            contract_value_inline,
            contract_value_evaluated_count,
            collector,
        );
        phase2_reins_obs.extend(settlement_reins_obs);
        phase2_reins_roster.extend(settlement_reins_roster);
        self.record_reinsurance_capture(
            &state,
            &block_id,
            month,
            config.projection_start_date,
            &result,
            phase2_reins_obs,
            phase2_reins_roster,
            reinsurance_credits_by_treaty,
            collector,
        );
        if let Some(cap) = reserve_coverage {
            self.record_reserve_coverage_capture(&state, &block_id, month, cap, collector);
        }
        run_state::add_elapsed(
            &self.scenario_state().assurance_capture_nanos,
            capture_started,
        );

        if dispatcher.wants(events::AlmEventKind::BlockMonthCompleted) {
            let event = AlmEvent::BlockMonthCompleted {
                block_id,
                result: Box::new(result),
            };
            dispatcher.emit(&event);
            let AlmEvent::BlockMonthCompleted { result, .. } = event else {
                unreachable!()
            };
            block.month_results.push(*result);
        } else {
            block.month_results.push(result);
        }
    }

    /// The t=0 inception valuation for a block (alm-time-zero / H1).
    ///
    /// Runs ONLY the reserve computation on the **unmarched issue state** at the
    /// projection-start valuation date, and records a month-0 opening
    /// `MonthlyBlockResult` (zero cash flows, the initial account value and
    /// portfolio). No premium, charges, interest, decrements, or asset
    /// processing happen at inception. This makes the policy duration equal the
    /// output month for every marched month thereafter, so the reserve at output
    /// month `m` is the duration-`m` value (rather than `m+1`).
    #[expect(clippy::too_many_arguments)]
    fn run_block_inception<'a>(
        &self,
        block: &mut BlockState,
        config: &AlmRunConfig,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
        inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        collector: &DiagnosticCollector,
        dispatcher: &AlmEventDispatcher,
    ) {
        let block_id = block.block_id.clone();
        let econ = config.economic_scenario.get(0);
        // The seed is what the block WILL credit at month 1. A block with no
        // product that credits — a fixed block (issue #133) — credits nothing
        // then either, and its opening row says so (REQ-304).
        let credits = block.policies.iter().any(|e| {
            self.products
                .get(&e.product_key)
                .is_none_or(|p| p.credits_interest())
        });
        let credited_rate = if credits {
            self.seed_rate_for(&block_id, config)
        } else {
            0.0
        };

        let parallel_policies = inner_loop_configs.is_some_and(|_| {
            let inforce_count = block
                .policies
                .iter()
                .filter(|e| e.state.is_inforce())
                .count();
            inforce_count >= self.parallel_config.policy_parallel_threshold
        });
        let coordinator = ValuationCoordinator {
            orchestrator: self,
            inner_loop_configs,
            inner_loop_initializers,
            assumptions_by_product,
            credited_rate_strategies: Some(credited_rate_strategies),
        };
        let BlockValuationOutcome {
            total_reserves,
            reserve_movements,
            par_wl_levels,
            monthly_reinsurance: month0_reinsurance,
            reinsurance_credits_by_treaty: month0_reins_credits,
            reinsurance_observations: month0_reins_obs,
            reinsurance_roster: month0_reins_roster,
            va_greeks,
            ul_greeks,
            reserve_coverage,
        } = coordinator.evaluate_block_month(
            BlockValuationRequest {
                block,
                block_id: &block_id,
                month: 0,
                valuation_date: config.projection_start_date,
                credited_rate,
                parallel_policies,
                econ,
                economic_scenario: &config.economic_scenario,
                asset_model: asset_models.get(&block_id).map(Box::as_ref),
                existing_reinsurance: None,
                emit_reserves_event: false,
            },
            collector,
            dispatcher,
        );

        let earned_rate = match asset_models.get(&block.block_id) {
            Some(m) => m.earned_rate(&block.asset_portfolio, econ),
            None => credited_rate,
        };

        // Fused single scan of in-force policies at inception.
        let mut total_account_value = 0.0;
        let mut total_side_fund = 0.0;
        let mut total_side_fund_owed = 0.0;
        let mut total_face_amount = 0.0;
        let mut total_surrender_value = 0.0;
        let mut policy_count: usize = 0;
        let mut fractional_inforce = 0.0;
        let mut total_policy_loans = 0.0;
        for e in &block.policies {
            if !e.state.is_inforce() {
                continue;
            }
            policy_count += 1;
            let inf = e.state.inforce;
            fractional_inforce += inf;
            total_account_value += e.credited_fund() * inf;
            let sf = e.side_fund_in_force();
            total_side_fund += sf;
            total_side_fund_owed += (-sf).max(0.0);
            total_face_amount += e.state.death_benefit * inf;
            total_surrender_value += e.state.surrender_value * inf;
            let whole_life = e.policy_loan().map_or(0.0, |l| l.loan.balance());
            total_policy_loans += (whole_life + e.state.loan_owed()) * inf;
        }
        let total_guaranteed_cash_value =
            iswl_guaranteed_cash_value_in_force(&self.iswl_reserves, &block.policies);

        // The loans in force at the extract, whole life's (`spec/policy-loans`
        // D-10) and UL's (`spec/ul-loans` REQ-505): the loan asset opens
        // holding them, accrued interest included, so the opening row and its
        // `loan_opening` leg see them. The monthly step recomputes the asset
        // from then on. A policy carries one loan or the other.
        block.asset_portfolio.liability_account_value = total_account_value;
        block.asset_portfolio.policy_loans = total_policy_loans;

        let hedge_attribution = self.active_dynamic_hedging().and_then(|cfg| {
            hedging::run_hedge_inception(
                cfg,
                block,
                &self.products,
                econ,
                va_greeks.as_ref(),
                &total_reserves,
                total_account_value,
                collector,
            )
        });

        let ending_asset_portfolio =
            block
                .asset_portfolio
                .snapshot_for_month(self.retain_monthly_holdings, 0, 0, 0, 0);

        let mut month0_cash_flows = BlockCashFlows::default();
        if let Some(ref mr) = month0_reinsurance
            && mr.net_ceded_cash_flow != 0.0
        {
            month0_cash_flows.net_cash_flow = mr.net_ceded_cash_flow;
        }
        let result = MonthlyBlockResult {
            month: 0,
            credited_rate,
            earned_rate,
            cash_flows: month0_cash_flows,
            by_product: Default::default(),
            ending_asset_portfolio,
            total_account_value,
            total_reserves,
            reserve_movements,
            total_policy_loans: block.asset_portfolio.policy_loans,
            policy_count,
            total_eom_inforce: fractional_inforce,
            total_face_amount,
            total_surrender_value,
            total_guaranteed_cash_value,
            total_side_fund,
            total_side_fund_owed,
            par_wl: par_wl_levels,
            realized_gains: 0.0,
            va_greeks,
            ul_greeks,
            hedge_attribution,
            reinsurance: month0_reinsurance,
        };
        let capture_started = std::time::Instant::now();
        let state = self.scenario_state();
        self.record_reinsurance_capture(
            &state,
            &block_id,
            0,
            config.projection_start_date,
            &result,
            month0_reins_obs,
            month0_reins_roster,
            month0_reins_credits,
            collector,
        );
        if let Some(cap) = reserve_coverage {
            self.record_reserve_coverage_capture(&state, &block_id, 0, cap, collector);
        }
        run_state::add_elapsed(
            &self.scenario_state().assurance_capture_nanos,
            capture_started,
        );
        if dispatcher.wants(events::AlmEventKind::BlockMonthCompleted) {
            let event = AlmEvent::BlockMonthCompleted {
                block_id,
                result: Box::new(result),
            };
            dispatcher.emit(&event);
            let AlmEvent::BlockMonthCompleted { result, .. } = event else {
                unreachable!()
            };
            block.month_results.push(*result);
        } else {
            block.month_results.push(result);
        }
    }
}

/// Whether projection month `month` (1-based) closes a calendar year for
/// par WL's scale (`spec/par-wl` D-10): its span, from `start + (month − 1)`
/// months to `start + month` months, ends on or after a December 31 that it
/// began before. Once a year, whatever day of the month the projection
/// starts on.
pub fn month_ends_a_calendar_year(start: NaiveDate, month: u32) -> bool {
    use chrono::Datelike;
    let at = |m: u32| start.checked_add_months(Months::new(m)).unwrap_or(start);
    let (from, to) = (at(month.saturating_sub(1)), at(month));
    NaiveDate::from_ymd_opt(from.year(), 12, 31).is_some_and(|dec31| from < dec31 && dec31 <= to)
}

impl AlmOrchestrator {
    #[expect(clippy::too_many_arguments)]
    fn eval_policy_reinsurance(
        &self,
        scenario_id: usize,
        reinsurance_ctx: Option<&reinsurance::BlockReinsuranceStepContext<'_>>,
        product_idx: usize,
        entry: &PolicyStateEntry,
        product: Option<&BlockProduct>,
        bom_av: f64,
        bom_month: u32,
        bom_attained_age_months: u32,
        period: &MonthlyPeriod,
        block_id: &str,
        month: u32,
        collector: &DiagnosticCollector,
    ) -> Option<(
        usize,
        actuarial_math::reinsurance::CededMonthFlows,
        actuarial_math::common::PolicyMonthReinsuranceObservation,
    )> {
        let rctx = reinsurance_ctx?;
        let treaty_idx = rctx.treaty_for_product_idx[product_idx]?;
        let product = product?;
        let (flows, obs) = reinsurance::evaluate_policy_month(
            scenario_id,
            (treaty_idx + 1) as u32,
            rctx.matched_treaties[treaty_idx],
            entry,
            product,
            &self.fixed_reserves,
            rctx.has_fixed_cohorts,
            bom_av,
            bom_month,
            bom_attained_age_months,
            rctx.projection_date,
            period,
            block_id,
            month,
            collector,
        );
        Some((treaty_idx, flows, obs))
    }

    /// Step a single policy one month forward. `Err` carries why the step
    /// failed; the caller records it and the policy departs.
    ///
    /// `alm_month` is the calendar projection month (the ALM outer-loop index).
    /// The flexible engine labels the returned period and its trace records with
    /// the policy's *duration* month (`policy_month`); for an aged inforce policy
    /// those diverge, so the audit copy and trace records are re-based onto the
    /// `alm_month` calendar grid that every other per-month table is keyed by
    /// (a no-op for new business, where `policy_month == alm_month`).
    #[expect(clippy::too_many_arguments)]
    fn step_one_policy<'a>(
        &self,
        entry: &mut PolicyStateEntry,
        product: Option<&BlockProduct>,
        base_assumptions: Option<&FlexibleAssumptions<'a>>,
        product_idx: usize,
        credited_rate_monthly: &BTreeMap<String, f64>,
        par_wl_inputs: &BTreeMap<String, ParWlInputs>,
        patched_ul_assumptions: &HashMap<(&str, usize), FlexibleAssumptions<'a>>,
        iswl_guaranteed_rate_monthly: &HashMap<&str, f64>,
        cohort_flags: ReserveCohortFlags,
        current_mvr: Option<f64>,
        alm_month: u32,
        audit_out: &mut Vec<(String, MonthlyPeriod)>,
    ) -> Result<MonthlyPeriod, String> {
        let product = product.ok_or("no product is loaded for this product key")?;
        let base_assumptions =
            base_assumptions.ok_or("no outer-loop assumptions for this product key")?;
        // Key discrete draws strictly on `entry.policy_id` (not `assumptions.policy_id`,
        // which stays empty on non-traced ALM paths), `outer_scenario_index`, and `alm_month`.
        let draws = match self.decrement_mode {
            actuarial_math::policy_month::DecrementMode::ExpectedFractional => None,
            actuarial_math::policy_month::DecrementMode::DiscreteStochastic { seed } => Some(
                actuarial_math::policy_month::DiscreteDecrementDraws::from_key(
                    seed,
                    self.current_outer_scenario_index(),
                    &entry.policy_id,
                    alm_month,
                ),
            ),
        };
        // The product decides how a month is stepped (issue #133). A fixed
        // product has no cycle to run; everything below this match is UL.
        let product = match product {
            BlockProduct::UniversalLife(p) => p,
            BlockProduct::Fixed(fixed) => {
                return self.step_one_fixed_policy(
                    entry,
                    fixed,
                    base_assumptions,
                    cohort_flags.fixed,
                    alm_month,
                    draws,
                    audit_out,
                );
            }
            BlockProduct::DeferredAnnuity(annuity) => {
                // A fixed annuity renews at its product's current rate after
                // the guarantee period (`spec/fixed-annuity` D-7), so a
                // missing one is the impossibility it is for UL. A VA's
                // separate account takes no rate.
                let rate = if product.credits_interest() {
                    *credited_rate_monthly
                        .get(&entry.product_id)
                        .ok_or("no credited rate for this product")?
                } else {
                    0.0
                };
                return self.step_one_deferred_annuity_policy(
                    entry,
                    annuity,
                    base_assumptions,
                    rate,
                    current_mvr,
                    alm_month,
                    draws,
                    audit_out,
                );
            }
            BlockProduct::ParWl(par) => {
                // The scale book has an entry for every par WL product the
                // block holds (D-10); a missing one is a setup error, not a
                // zero scale.
                let inputs = par_wl_inputs
                    .get(&entry.product_id)
                    .ok_or("no dividend scale for this par WL product")?;
                return self.step_one_par_wl_policy(
                    entry,
                    par,
                    base_assumptions,
                    inputs,
                    cohort_flags.par_wl,
                    alm_month,
                    draws,
                    audit_out,
                );
            }
            BlockProduct::Iswl(iswl) => {
                // The product's current rate, as UL's: a missing one is the
                // same impossibility it is below, not a zero.
                let rate = *credited_rate_monthly
                    .get(&entry.product_id)
                    .ok_or("no credited rate for this product")?;
                let guaranteed_rate_monthly = iswl_guaranteed_rate_monthly
                    .get(entry.product_key.as_str())
                    .copied()
                    .unwrap_or_else(|| iswl.template.guaranteed_rate_monthly());
                return self.step_one_iswl_policy(
                    entry,
                    iswl,
                    base_assumptions,
                    rate,
                    guaranteed_rate_monthly,
                    cohort_flags.iswl,
                    alm_month,
                    draws,
                    audit_out,
                );
            }
        };
        if !credited_rate_monthly.contains_key(&entry.product_id) {
            return Err("no credited rate for this product".to_string());
        }
        let patched = patched_ul_assumptions
            .get(&(entry.product_key.as_str(), product_idx))
            .ok_or("no outer-loop assumptions for this product key")?;

        // Set audit flag if this policy is in the audit set
        let is_audit = self.audit_policy_ids.contains(&entry.policy_id);
        let needs_trace_id = self.engine.trace_collector().is_some();

        // Borrow the pre-patched per-product assumptions directly on the common
        // non-VUL / non-audit / non-traced path, avoiding a per-policy
        // `FlexibleAssumptions` + `policy_id` clone.
        let owned_assumptions;
        let assumptions = if entry.vul_returns.is_none() && !is_audit && !needs_trace_id {
            patched
        } else {
            let mut a = patched.clone();
            if entry.vul_returns.is_some() {
                a.vul_returns = entry.vul_returns.clone();
            }
            a.audit = is_audit;
            if needs_trace_id {
                a.policy_id.clone_from(&entry.policy_id);
            }
            owned_assumptions = a;
            &owned_assumptions
        };

        // Premium mode is policy information: the per-policy override falls
        // back to the product TOML `default_premium_mode`. Delegates to the
        // canonical `conventions::modal_premium_due` (anniversary convention,
        // `premium_mode` clamped to `1..=12` so modes > 12 never pay $0 and
        // non-divisor modes conserve `annual_premium`).
        let premium_mode = entry.overrides.premium_mode.unwrap_or(product.premium_mode);
        let premium_this_month = actuarial_math::policy_month::conventions::modal_premium_due(
            entry.overrides.annual_premium,
            premium_mode,
            entry.state.policy_month,
        );

        let period = self
            .engine
            .run_cycle_with_overrides_and_decrement(
                &mut entry.state,
                product,
                &entry.overrides,
                assumptions,
                premium_this_month,
                is_audit,
                draws,
            )
            .map_err(|e| e.to_string())?;

        // Maturity: `run_cycle_with_overrides_with_categories` already called
        // `loans::mature` (before booking expenses so `[columns.per_maturity]`
        // sees `maturity_benefit` and surviving `inforce`). Retire the contract
        // here (`inforce = 0`) so subsequent months drop it from AV totals,
        // reserves, and policy_count.
        if entry.state.attained_age_months >= product.maturity_age * 12 {
            entry.state.inforce = 0.0;
        }

        // Collect audit periods for detailed output, re-based onto the
        // calendar grid. The engine stamps `period.month = policy_month`
        // (duration); for an aged inforce policy that diverges from the
        // `alm_month` the streamer drains/labels by, so the audit copy and the
        // policy's trace records for this cycle are moved to `alm_month`. The
        // returned period (cash-flow aggregation only) keeps its policy_month.
        if is_audit {
            let mut audit_period = period.clone();
            audit_period.month = alm_month;
            audit_out.push((entry.policy_id.clone(), audit_period));
            if let Some(tc) = self.engine.trace_collector() {
                tc.relabel_month(&entry.policy_id, period.month, alm_month);
            }
        }

        Ok(period)
    }
}

impl AlmOrchestrator {
    /// The fixed products' reserves for this block-month, added to the
    /// inner loops' (spec fixed-products-in-blocks DEC-6). Read from the
    /// policies' post-step state, so it serves the inception row and every
    /// marched month alike; a fixed product with no schedule adds nothing.
    ///
    /// Also returns par WL's block-level `dividend_liability` and
    /// `pua_face_in_force` in the same pass, avoiding a second scan of
    /// `policies`.
    fn add_fixed_reserves(
        &self,
        policies: &[PolicyStateEntry],
        total_reserves: &mut HashMap<String, f64>,
    ) -> ParWlBlockTotals {
        accumulate_fixed_reserves(&self.fixed_reserves, policies, total_reserves);
        accumulate_iswl_reserves(&self.iswl_reserves, policies, total_reserves);
        accumulate_par_wl_reserves_and_levels(&self.par_wl_reserves, policies, total_reserves)
    }

    /// The fixed arm of `step_one_policy` (spec `fixed-products-in-blocks`
    /// D-4, D-5, D-7).
    ///
    /// The policy's `PolicyState` is UL's; a fixed policy uses three of its
    /// fields — `inforce`, `policy_month`, `attained_age_months` — and the
    /// step copies them out, marches, and copies them back. Its account value
    /// is zero and stays zero. The month's premium is the policy's modal
    /// premium on the block's anniversary rule (DEC-2), and mortality,
    /// underwriting and lapse are the three the outer-loop bundle already
    /// resolved for the product — a bundle change moves a term block the way
    /// it moves a UL block (REQ-104).
    ///
    /// The step writes no trace records, so there is no relabel; the audit
    /// copy is re-based onto the calendar grid exactly as the UL arm does.
    /// Step a variable-annuity policy one month on the policy-month driver
    /// (`spec/va-driver` D-8). The outer bundle's mortality, underwriting and
    /// lapse ride on the assumptions; the growth rides on the entry's
    /// `vul_returns`; the VA's own state rides on `entry.contract`. The
    /// consideration is the annual premium in mode 1, which the family
    /// collects in policy year 1, so on month 1 (D-4).
    #[expect(clippy::too_many_arguments)]
    fn step_one_deferred_annuity_policy(
        &self,
        entry: &mut PolicyStateEntry,
        annuity: &DeferredAnnuityBlockProduct,
        base_assumptions: &FlexibleAssumptions<'_>,
        credited_rate_monthly: f64,
        current_mvr: Option<f64>,
        alm_month: u32,
        draws: Option<actuarial_math::policy_month::DiscreteDecrementDraws>,
        audit_out: &mut Vec<(String, MonthlyPeriod)>,
    ) -> Result<MonthlyPeriod, String> {
        use actuarial_math::annuity::Crediting;
        use actuarial_math::policy_month::deferred_annuity::{
            CreditingTerms, DeferredAnnuityFamily,
        };
        use actuarial_math::policy_month::step_month_with_decrement;
        let spec = annuity.spec();
        // A VA's growth rides on the policy's separate-account returns; a
        // fixed annuity's is declared (`spec/fixed-annuity` D-7); a RILA's
        // reads its term schedule or attached scenario equity path (`spec/rila`)
        // plus the live economic Market Value Rate for AG 54 interim values.
        let crediting = match &spec.crediting {
            Crediting::Declared { .. } => CreditingTerms::Declared,
            Crediting::IndexLinked(_) => CreditingTerms::IndexLinked {
                scenario_equity: entry.vul_returns.as_ref(),
                current_mvr,
            },
            Crediting::SeparateAccount { .. } => {
                let returns = entry
                    .vul_returns
                    .as_ref()
                    .ok_or("the annuity has no separate-account returns")?;
                CreditingTerms::SeparateAccount {
                    allocation: returns.allocations(),
                    returns,
                }
            }
        };
        if !matches!(entry.contract, ContractState::DeferredAnnuity { .. }) {
            return Err("a deferred annuity policy carries no annuity contract state".to_string());
        }
        let ContractState::DeferredAnnuity { state: contract } =
            std::mem::replace(&mut entry.contract, ContractState::None)
        else {
            unreachable!()
        };
        let mut state = PolicyMonthState {
            inforce: entry.state.inforce,
            clock: PolicyClock {
                policy_month: entry.state.policy_month,
                attained_age_months: entry.state.attained_age_months,
                issue_year: entry.state.issue_year,
            },
            rates: entry.state.rate_memo,
            contract,
        };
        let consideration = if state.clock.policy_month == 1 {
            entry.overrides.annual_premium
        } else {
            0.0
        };
        let family = DeferredAnnuityFamily {
            spec,
            crediting,
            withdrawal_utilization: base_assumptions.withdrawal_utilization,
            annuitization_mortality: Some(base_assumptions.mortality),
            annuitization_underwriting: base_assumptions.underwriting,
            valuation_discount_rate: base_assumptions.discount_rate,
        };
        let assumptions = FixedAssumptions {
            mortality: base_assumptions.mortality,
            underwriting: base_assumptions.underwriting,
            lapse: base_assumptions.lapse,
            discount_rate: base_assumptions.discount_rate,
            max_years: None,
        };
        let premium = PremiumTerms {
            annual: entry.overrides.annual_premium,
            mode: 1,
        };
        let step = step_month_with_decrement(
            &family,
            &mut state,
            &assumptions,
            premium,
            &credited_rate_monthly,
            draws,
        )
        .map_err(|e| e.to_string())?
        .ok_or("the annuity step returned no period for an in-force contract")?;

        entry.state.inforce = state.inforce;
        entry.state.policy_month = state.clock.policy_month;
        entry.state.attained_age_months = state.clock.attained_age_months;
        entry.state.rate_memo = state.rates;
        // The block's AV totals, `fund()` and the account-value basis read
        // the account value from `state`.
        entry.state.account_value = state.contract.account_value;
        entry.state.death_benefit = step.death_benefit;
        entry.state.surrender_value = step.surrender_value;
        entry.state.cumulative_premiums += consideration;
        entry.contract = ContractState::DeferredAnnuity {
            state: state.contract,
        };

        let period = block_product::deferred_annuity_monthly_period(&step);
        if self.audit_policy_ids.contains(&entry.policy_id) {
            let mut audit_period = period.clone();
            audit_period.reserves.insert(
                ACCOUNT_VALUE_BASIS.to_string(),
                entry.state.fund() * entry.state.inforce,
            );
            audit_period.month = alm_month;
            audit_out.push((entry.policy_id.clone(), audit_period));
        }
        Ok(period)
    }

    /// The ISWL arm of `step_one_policy` (`spec/iswl` D-7). As the fixed
    /// arm, plus the fund: read from `entry.contract`, rolled by the driver
    /// at the product's current rate, and written back with the month's
    /// uncollectable charges added to the running total (REQ-106).
    #[expect(clippy::too_many_arguments)]
    fn step_one_iswl_policy(
        &self,
        entry: &mut PolicyStateEntry,
        iswl: &IswlBlockProduct,
        base_assumptions: &FlexibleAssumptions<'_>,
        current_rate_monthly: f64,
        guaranteed_rate_monthly: f64,
        has_iswl_cohorts: bool,
        alm_month: u32,
        draws: Option<actuarial_math::policy_month::DiscreteDecrementDraws>,
        audit_out: &mut Vec<(String, MonthlyPeriod)>,
    ) -> Result<MonthlyPeriod, String> {
        // The cell's COI was rated at setup, where the block has no
        // underwriting (D-5). Underwriting arriving here would be ignored, so
        // refuse it rather than charge an unrated COI.
        if base_assumptions.underwriting.is_some()
            && iswl.template.coi_rating() == actuarial_math::policy_month::iswl::CoiRating::Rated
        {
            return Err(
                "the block carries underwriting adjustments, which ISWL's rated COI \
                 does not yet read"
                    .to_string(),
            );
        }
        if !matches!(entry.contract, ContractState::Iswl { .. }) {
            return Err("an ISWL policy carries no ISWL contract state".to_string());
        }
        let ContractState::Iswl {
            fund,
            charge_excess_total,
            offset_elected,
            mut loan,
        } = std::mem::replace(&mut entry.contract, ContractState::None)
        else {
            unreachable!()
        };
        let spec = iswl.spec_ref_for(
            entry.overrides.face_amount,
            entry.state.issue_year,
            offset_elected,
            guaranteed_rate_monthly,
        );
        let mut state = PolicyMonthState {
            inforce: entry.state.inforce,
            clock: PolicyClock {
                policy_month: entry.state.policy_month,
                attained_age_months: entry.state.attained_age_months,
                issue_year: entry.state.issue_year,
            },
            rates: entry.state.rate_memo,
            contract: fund,
        };
        let premium = PremiumTerms {
            annual: entry.overrides.annual_premium,
            mode: entry
                .overrides
                .premium_mode
                .unwrap_or(IswlBlockProduct::DEFAULT_PREMIUM_MODE)
                .max(1),
        };
        let assumptions = FixedAssumptions {
            mortality: base_assumptions.mortality,
            underwriting: base_assumptions.underwriting,
            lapse: base_assumptions.lapse,
            discount_rate: base_assumptions.discount_rate,
            max_years: None,
        };
        let (step, loan_flows) = policy_loan::step_family(
            &spec,
            &mut state,
            loan.as_mut(),
            iswl.loan_utilization,
            &assumptions,
            premium,
            &current_rate_monthly,
            draws,
        )
        .map_err(|e| e.to_string())?
        .ok_or("the ISWL step returned no period for an in-force policy")?;

        entry.state.inforce = state.inforce;
        entry.state.policy_month = state.clock.policy_month;
        entry.state.attained_age_months = state.clock.attained_age_months;
        entry.state.rate_memo = state.rates;
        entry.state.death_benefit = step.death_benefit;
        entry.state.surrender_value = step.surrender_value;
        let excess = step.contract.fund.coi_excess + step.contract.fund.load_excess;
        entry.contract = ContractState::Iswl {
            fund: state.contract,
            charge_excess_total: charge_excess_total + excess,
            offset_elected,
            loan,
        };

        let mut period = iswl_monthly_period(&step, state.contract.value);
        if let Some(l) = &loan_flows {
            policy_loan::apply_loan(&mut period, l, policy_loan::Release::Fund);
        }
        if self.audit_policy_ids.contains(&entry.policy_id) {
            let mut audit_period = period.clone();
            if let Some(schedule) =
                fixed_reserve_for_checked(&self.iswl_reserves, entry, has_iswl_cohorts)
            {
                audit_period
                    .reserves
                    .insert(schedule.basis.clone(), iswl_policy_reserve(schedule, entry));
            }
            audit_period.month = alm_month;
            audit_out.push((entry.policy_id.clone(), audit_period));
        }
        Ok(period)
    }

    /// One par WL policy's month on the driver (`spec/par-wl` D-13), then
    /// its period and its reserve, as `step_one_iswl_policy` does for ISWL.
    #[expect(clippy::too_many_arguments)]
    fn step_one_par_wl_policy(
        &self,
        entry: &mut PolicyStateEntry,
        par: &ParWlBlockProduct,
        base_assumptions: &FlexibleAssumptions<'_>,
        inputs: &ParWlInputs,
        has_par_wl_cohorts: bool,
        alm_month: u32,
        draws: Option<actuarial_math::policy_month::DiscreteDecrementDraws>,
        audit_out: &mut Vec<(String, MonthlyPeriod)>,
    ) -> Result<MonthlyPeriod, String> {
        if !matches!(entry.contract, ContractState::ParWl { .. }) {
            return Err("a par WL policy carries no par WL contract state".to_string());
        }
        // The cell's bases and the booked schedule are one object (D-12).
        let schedule = fixed_reserve_for_checked(&self.par_wl_reserves, entry, has_par_wl_cohorts)
            .ok_or("no par WL schedule for this policy's product cell")?;
        let ContractState::ParWl {
            state,
            election,
            mut loan,
        } = std::mem::replace(&mut entry.contract, ContractState::None)
        else {
            unreachable!()
        };
        // DQ-1: the expected mortality is rated as the projection's is.
        let spec = par.spec_ref_for(
            &schedule.cell,
            entry.overrides.face_amount,
            entry.state.issue_year,
            election,
            base_assumptions.underwriting,
        );
        let mut month_state = PolicyMonthState {
            inforce: entry.state.inforce,
            clock: PolicyClock {
                policy_month: entry.state.policy_month,
                attained_age_months: entry.state.attained_age_months,
                issue_year: entry.state.issue_year,
            },
            rates: entry.state.rate_memo,
            contract: state,
        };
        let premium = PremiumTerms {
            annual: entry.overrides.annual_premium,
            mode: entry
                .overrides
                .premium_mode
                .unwrap_or(ParWlBlockProduct::DEFAULT_PREMIUM_MODE)
                .max(1),
        };
        let assumptions = FixedAssumptions {
            mortality: base_assumptions.mortality,
            underwriting: base_assumptions.underwriting,
            lapse: base_assumptions.lapse,
            discount_rate: base_assumptions.discount_rate,
            max_years: None,
        };
        let (step, loan_flows) = policy_loan::step_family(
            &spec,
            &mut month_state,
            loan.as_mut(),
            par.loan_utilization,
            &assumptions,
            premium,
            inputs,
            draws,
        )
        .map_err(|e| e.to_string())?
        .ok_or("the par WL step returned no period for an in-force policy")?;

        entry.state.inforce = month_state.inforce;
        entry.state.policy_month = month_state.clock.policy_month;
        entry.state.attained_age_months = month_state.clock.attained_age_months;
        entry.state.rate_memo = month_state.rates;
        entry.state.death_benefit = step.death_benefit;
        entry.state.surrender_value = step.surrender_value;
        let deposits_eom =
            month_state.contract.accumulate.value + month_state.contract.premium_reduction.value;
        entry.contract = ContractState::ParWl {
            state: month_state.contract,
            election,
            loan,
        };

        let mut period = par_wl_monthly_period(&step, deposits_eom);
        if let Some(l) = &loan_flows {
            policy_loan::apply_loan(&mut period, l, policy_loan::Release::Deposits);
        }

        // D-9: the month's expense, actual on the projection's assumptions
        // and expected on the dividend bundle's, counted on the start-of-month
        // in-force, as UL's is. The actual is the company's expense and books
        // as UL's does; the expected is a memo (Q-13).
        let actual = base_assumptions
            .expenses
            .ok_or("a par WL product's projection basis states no expenses")?;
        let (death_count, surrender_count) = step.realized_deaths_and_lapses();
        let drivers = flexible_engine::expenses::ExpenseDrivers {
            policy_month: step.policy_month,
            policy_year: u16::try_from(step.policy_month.div_ceil(12)).unwrap_or(u16::MAX),
            face_amount: entry.overrides.face_amount,
            // Pool-level, as the category format reads it: the deposits.
            account_value: step.contract.deposits_bom,
            // The contract has no account-value NAR; a per-NAR column reads
            // zero for par WL.
            net_amount_at_risk: 0.0,
            premium: step.premium,
            // Charged once, in policy month 1: the year's contractual premium
            // on the lives in force.
            first_year_premium: entry.overrides.annual_premium * step.bom_inforce,
            target_premium: 0.0,
            death_count,
            surrender_count,
            inforce: step.bom_inforce,
            maturity_count: if step.maturity_benefit > 0.0 {
                step.eom_inforce
            } else {
                0.0
            },
        };
        let calendar_month = alm_month + 1;
        let actual = par_wl_expense(actual, &drivers, calendar_month)?;
        let expected = par_wl_expense(&schedule.expected_expenses, &drivers, calendar_month)?;
        period.acquisition_expense = actual.acquisition;
        period.maintenance_expense = actual.maintenance;
        period.expenses_by_category = actual.by_category;

        if let Some(d) = period.par_wl.as_deref_mut() {
            d.expected_expense = expected.total();
        }
        if self.audit_policy_ids.contains(&entry.policy_id) {
            let mut audit_period = period.clone();
            let reserve = par_wl_policy_reserve(schedule, entry);
            audit_period
                .reserves
                .insert(schedule.basis.clone(), reserve.statutory());
            if let Some(d) = audit_period.par_wl.as_deref_mut() {
                d.reserve_pua = reserve.pua;
                d.reserve_oyt = reserve.oyt;
                d.dividend_liability = reserve.dividend_liability;
            }
            audit_period.month = alm_month;
            audit_out.push((entry.policy_id.clone(), audit_period));
        }
        Ok(period)
    }

    #[expect(clippy::too_many_arguments)]
    fn step_one_fixed_policy(
        &self,
        entry: &mut PolicyStateEntry,
        fixed: &FixedBlockProduct,
        base_assumptions: &FlexibleAssumptions<'_>,
        has_fixed_cohorts: bool,
        alm_month: u32,
        draws: Option<actuarial_math::policy_month::DiscreteDecrementDraws>,
        audit_out: &mut Vec<(String, MonthlyPeriod)>,
    ) -> Result<MonthlyPeriod, String> {
        let spec = fixed.spec_ref_for(
            entry.overrides.face_amount,
            entry.overrides.annual_premium,
            entry.state.issue_year,
        );
        let mut state = PolicyMonthState {
            inforce: entry.state.inforce,
            clock: PolicyClock {
                policy_month: entry.state.policy_month,
                attained_age_months: entry.state.attained_age_months,
                issue_year: entry.state.issue_year,
            },
            rates: entry.state.rate_memo,
            contract: (),
        };
        let premium = PremiumTerms {
            annual: entry.overrides.annual_premium,
            mode: entry
                .overrides
                .premium_mode
                .unwrap_or(FixedBlockProduct::DEFAULT_PREMIUM_MODE)
                .max(1),
        };
        let assumptions = FixedAssumptions {
            mortality: base_assumptions.mortality,
            underwriting: base_assumptions.underwriting,
            lapse: base_assumptions.lapse,
            discount_rate: base_assumptions.discount_rate,
            max_years: None,
        };

        // An error is a failed step, as it is for the UL cycle: the caller
        // records it and retires the policy. `Ok(None)` cannot happen here —
        // the callers step only in-force policies, and the march retires a
        // policy by zeroing `inforce` on the step that ends it — so it takes
        // the same path rather than a silent one.
        let mut loan = match &entry.contract {
            ContractState::WholeLife { loan } => Some(*loan),
            _ => None,
        };
        let (step, loan_flows) = policy_loan::step_family(
            &spec,
            &mut state,
            loan.as_mut(),
            fixed.loan_utilization,
            &assumptions,
            premium,
            &(),
            draws,
        )
        .map_err(|e| e.to_string())?
        .ok_or("the fixed step returned no period for an in-force policy")?;
        if let Some(loan) = loan {
            entry.contract = ContractState::WholeLife { loan };
        }

        entry.state.inforce = state.inforce;
        entry.state.policy_month = state.clock.policy_month;
        entry.state.attained_age_months = state.clock.attained_age_months;
        entry.state.rate_memo = state.rates;
        entry.state.death_benefit = step.death_benefit;
        entry.state.surrender_value = step.surrender_value;

        let mut period = fixed_monthly_period(&step);
        if let Some(l) = &loan_flows {
            policy_loan::apply_loan(&mut period, l, policy_loan::Release::None);
        }
        if self.audit_policy_ids.contains(&entry.policy_id) {
            let mut audit_period = period.clone();
            if let Some(schedule) =
                fixed_reserve_for_checked(&self.fixed_reserves, entry, has_fixed_cohorts)
            {
                audit_period.reserves.insert(
                    schedule.basis.clone(),
                    schedule.policy_reserve(entry.overrides.face_amount, &entry.state),
                );
            }
            audit_period.month = alm_month;
            audit_out.push((entry.policy_id.clone(), audit_period));
        }
        Ok(period)
    }
}

/// The standalone march's termination triggers, applied per policy at the
/// top of each ALM month exactly as engine.rs `project_ul*` applies them:
/// - **negative account value** — "the primary lapse trigger: charges
///   exceeded available funds and the policy cannot sustain itself";
///   permitted while an NLG keeps the contract in force.
///
/// An overloan is not one of them: the loan step settles it as a surrender in
/// its own month and leaves the in-force at zero (`spec/ul-loans` D-3).
///
/// Retires the policy (`inforce = 0`) and returns `true`, so the caller
/// skips the cycle: nothing is paid on either lapse, and the contract drops
/// out of AV totals, reserves and `policy_count` from this month on. A lapse
/// is not a step *failure* — no diagnostic.
/// The account value a departing policy still holds, and the period that
/// releases it (`spec/inforce-threshold` FR-2).
///
/// A policy that leaves the books mid-projection used to stop being counted:
/// no benefit, no release, no posting. The account value it carried simply
/// ceased to appear, leaving the liability holding a balance the memo did not.
/// This builds the one period that releases it, on the item a lapsing policy
/// already uses — `av_released_at_lapse`, a movement between the company's own
/// accounts. No cash moves, because none did.
///
/// A negative account value releases nothing: a policy underwater on its
/// charges holds no value to release, and crediting the liability with the
/// overdraft would be a second invention on top of the first.
///
/// A loan the departing policy carries leaves the asset with it: it is
/// released, and since no benefit is paid to settle it, the whole of it is a
/// loss restored to cash (`spec/ul-loans` REQ-404, `loans::settle`).
#[cfg(test)]
fn departure_period(state: &PolicyState, month: u32) -> (f64, MonthlyPeriod) {
    departure_period_from(state.account_value, state.inforce, month, state.loan_owed())
}

fn departure_period_from(
    bom_account_value: f64,
    bom_inforce: f64,
    month: u32,
    bom_loan_owed: f64,
) -> (f64, MonthlyPeriod) {
    let held = (bom_account_value * bom_inforce).max(0.0);
    let loan_released = bom_loan_owed * bom_inforce;
    let period = MonthlyPeriod {
        month,
        bom_account_value,
        bom_inforce,
        av_released_at_lapse: held,
        loan_released_at_surrender: loan_released,
        loan_loss: loan_released,
        // No §7702 test runs on the way out; false would store a failure.
        tax_7702_qualifies: true,
        ..Default::default()
    };
    (held, period)
}

fn lapse_before_cycle(state: &mut PolicyState) -> bool {
    if state.account_value < 0.0 && !state.lapse_protected() {
        state.inforce = 0.0;
        return true;
    }
    false
}

/// Fractional offset (in months) between a policy monthiversary and the
/// valuation date. The reserve path (T-312) anchors to the **next monthiversary
/// on/after the valuation date** (`next_monthiversary_index`) and feeds the
/// offset to `adjust_reserve_to_valuation_date`, which discounts that
/// monthiversary reserve back to the exact valuation date (positive offset →
/// snap ahead → discount). New business lands its monthiversary on the valuation
/// date (offset 0); inforce sits ~half a month past it.
fn fractional_month_offset(
    issue_date: NaiveDate,
    policy_month: u32,
    valuation_date: NaiveDate,
) -> f64 {
    // Policy month boundary in calendar terms (DEC-8: February monthiversaries
    // clamp Feb 29 → Feb 28 to stay consistent with `next_monthiversary_index`).
    let snap_date = monthiversary(issue_date, policy_month);

    let days_diff = (snap_date - valuation_date).num_days();
    if days_diff == 0 {
        return 0.0;
    }

    // Use days in the valuation month for the conversion
    let days_in_month = valuation_month_days(valuation_date);
    days_diff as f64 / days_in_month as f64
}

/// Days in the month containing the given date (strict 365-day year; February is
/// always 28 days, matching DEC-8's leap-day clamp in [`monthiversary`]).
fn valuation_month_days(date: NaiveDate) -> u32 {
    use chrono::Datelike;
    match date.month() {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28,
        _ => 30,
    }
}

/// The policy monthiversary date `months` months after issue.
///
/// The day-of-month follows the issue day, clamped to the target month's length
/// (chrono's `checked_add_months` already does this, e.g. the 31st → Feb 28/29)
/// and — per DEC-8 (spec/alm-time-zero-inception) — a February monthiversary
/// never lands on the 29th: leap years are ignored, so a leap-day result is
/// forced back to the 28th.
// Used by `next_monthiversary_index` (live, T-311) and the calendar reserve
// adjustment (T-312, pending).
pub(crate) fn monthiversary(issue_date: NaiveDate, months: u32) -> NaiveDate {
    use chrono::Datelike;
    let d = issue_date
        .checked_add_months(Months::new(months))
        .unwrap_or(issue_date);
    if d.month() == 2 && d.day() == 29 {
        d.with_day(28).unwrap_or(d)
    } else {
        d
    }
}

/// The next policy-month boundary on or after `valuation_date`, expressed as a
/// count of monthiversaries since issue: the smallest `k` such that
/// `monthiversary(issue_date, k) >= valuation_date`.
///
/// This is the **snap target** for reporting a policy-month-grid value at a
/// calendar valuation date — snap to the next boundary, then simple-interest
/// discount back (DEC-7/DEC-9). When the valuation date is itself a monthiversary
/// the index of that boundary is returned (the fractional offset is then zero).
// Consumed by the inforce-aging derivation (T-311) in `alm_setup.rs` to age a
// policy onto the policy-month grid at the projection start.
pub fn next_monthiversary_index(issue_date: NaiveDate, valuation_date: NaiveDate) -> u32 {
    use chrono::Datelike;
    // Whole months between issue and valuation by year/month, then walk the ±1
    // the day-of-month and month-end clamp can introduce (at most a couple steps).
    let approx = ((valuation_date.year() - issue_date.year()) * 12
        + (valuation_date.month() as i32 - issue_date.month() as i32))
        .max(0) as u32;
    let mut k = approx.saturating_sub(1);
    while monthiversary(issue_date, k) < valuation_date {
        k += 1;
    }
    k
}

/// Emit the Phase 1 block-level calculation-trace records: nine
/// asset-side aggregates plus seven liability aggregates, one set per
/// `(block_id, month)`. The values come straight from state that the
/// orchestrator already has in scope after Phase 6 — the trace is a
/// *view* of the block-month, never a recomputation.
#[expect(clippy::too_many_arguments)]
fn emit_block_trace(
    trace: &actuarial_math::trace::TraceCollector,
    block_id: &str,
    month: u32,
    portfolio: &AssetPortfolio,
    earned_rate: f64,
    prior_market_value: f64,
    cash_flows: &BlockCashFlows,
    total_account_value: f64,
    // Sum of per-policy fractional inforce values — decrements with
    // mortality and lapse each month. Not the same as the raw count
    // of policy records (which only ticks down when a record fully
    // terminates).
    fractional_inforce: f64,
) {
    use actuarial_math::ProjectionBasis;
    use actuarial_math::trace::record::{CalculationRecord as R, CyclePhase, InputRef};

    let asset = CyclePhase::Asset;
    let liab = CyclePhase::BlockLiability;
    let basis = ProjectionBasis::Current;

    // ── Asset side: monthly earnings ─────────────────────────────
    // The engine carries bond and MBS coupon rates as annualized %
    // and stores an annualized `earned_rate` on block history (that's
    // what credited-rate strategies consume). For the trace we emit
    // MONTHLY amounts — the money that actually flowed through the
    // portfolio this month — because a diagnostic view of month N
    // shouldn't quietly inflate by 12x. Readers who need the
    // annualized figure multiply by 12; the ALM strategy code
    // continues to see the engine-computed annualized value
    // unchanged via `block.earned_rate_history`.
    let coupon_bonds_monthly: f64 = portfolio
        .bonds
        .iter()
        .map(|b| b.par_value * b.coupon_rate / 12.0)
        .sum();
    let coupon_mbs_monthly: f64 = portfolio
        .mbs
        .iter()
        .map(|m| m.current_balance * m.coupon_rate / 12.0)
        .sum();
    let swap_income_monthly: f64 = portfolio.swaps.iter().map(|s| s.monthly_net_income()).sum();
    let bond_par: f64 = portfolio.bonds.iter().map(|b| b.par_value).sum();
    let mbs_balance: f64 = portfolio.mbs.iter().map(|m| m.current_balance).sum();
    let earning_base = bond_par + mbs_balance;
    let total_monthly_income = coupon_bonds_monthly + coupon_mbs_monthly + swap_income_monthly;
    let monthly_earned_rate = if earning_base.abs() > 1e-9 {
        total_monthly_income / earning_base
    } else {
        0.0
    };

    trace.record(R::block_leaf(
        block_id,
        month,
        "coupon_income_bonds",
        coupon_bonds_monthly,
        asset,
        basis,
    ));
    trace.record(R::block_leaf(
        block_id,
        month,
        "coupon_income_mbs",
        coupon_mbs_monthly,
        asset,
        basis,
    ));
    trace.record(R::block_leaf(
        block_id,
        month,
        "swap_net_income",
        swap_income_monthly,
        asset,
        basis,
    ));
    trace.record(R::block_derived(
        block_id,
        month,
        "earning_base",
        earning_base,
        asset,
        basis,
        "earning_base = {bond_par} + {mbs_balance}",
        vec![
            InputRef::state("bond_par", bond_par, "bond_par"),
            InputRef::state("mbs_balance", mbs_balance, "mbs_balance"),
        ],
    ));
    trace.record(
        R::block_derived(
            block_id,
            month,
            "earned_rate",
            monthly_earned_rate,
            asset,
            basis,
            "earned_rate = ({coupon_income_bonds} + {coupon_income_mbs} + {swap_net_income}) / {earning_base}",
            vec![
                InputRef::calc(
                    "coupon_income_bonds",
                    coupon_bonds_monthly,
                    block_id,
                    month,
                    "coupon_income_bonds",
                ),
                InputRef::calc(
                    "coupon_income_mbs",
                    coupon_mbs_monthly,
                    block_id,
                    month,
                    "coupon_income_mbs",
                ),
                InputRef::calc(
                    "swap_net_income",
                    swap_income_monthly,
                    block_id,
                    month,
                    "swap_net_income",
                ),
                InputRef::calc("earning_base", earning_base, block_id, month, "earning_base"),
            ],
        )
        .with_note(format!(
            "Monthly rate. Engine's annualized earned_rate on block history = {:.6} (used by credited-rate strategies).",
            earned_rate
        )),
    );
    trace.record(R::block_leaf(
        block_id,
        month,
        "portfolio_cash",
        portfolio.cash,
        asset,
        basis,
    ));
    trace.record(R::block_leaf(
        block_id,
        month,
        "portfolio_book_value",
        portfolio.book_value,
        asset,
        basis,
    ));
    trace.record(R::block_leaf(
        block_id,
        month,
        "portfolio_market_value",
        portfolio.market_value,
        asset,
        basis,
    ));
    trace.record(R::block_derived(
        block_id,
        month,
        "mtm_delta",
        portfolio.market_value - prior_market_value,
        asset,
        basis,
        "mtm_delta = {portfolio_market_value} - {prior_market_value}",
        vec![
            InputRef::calc(
                "portfolio_market_value",
                portfolio.market_value,
                block_id,
                month,
                "portfolio_market_value",
            ),
            InputRef::state(
                "prior_market_value",
                prior_market_value,
                "portfolio_market_value",
            ),
        ],
    ));

    // ── Liability side: block-level aggregates ────────────────────
    // These give the holding-trace page its cross-side context
    // ribbon (what was the liability side doing while this bond
    // accrued?). Emitted once per block-month regardless of how many
    // policies are audit-flagged.
    trace.record(R::block_leaf(
        block_id,
        month,
        "total_premium",
        cash_flows.premiums_received,
        liab,
        basis,
    ));
    trace.record(R::block_leaf(
        block_id,
        month,
        "total_death_claims",
        cash_flows.death_claims_paid,
        liab,
        basis,
    ));
    trace.record(R::block_leaf(
        block_id,
        month,
        "total_surrender_benefits",
        cash_flows.surrender_benefits_paid,
        liab,
        basis,
    ));
    trace.record(R::block_leaf(
        block_id,
        month,
        "total_maturity_benefits",
        cash_flows.maturity_benefits_paid,
        liab,
        basis,
    ));
    trace.record(R::block_leaf(
        block_id,
        month,
        "total_expenses",
        cash_flows.expenses_paid,
        liab,
        basis,
    ));
    trace.record(R::block_leaf(
        block_id,
        month,
        "net_cash_flow",
        cash_flows.net_cash_flow,
        liab,
        basis,
    ));
    trace.record(R::block_leaf(
        block_id,
        month,
        "total_account_value",
        total_account_value,
        liab,
        basis,
    ));
    trace.record(R::block_leaf(
        block_id,
        month,
        "inforce_count",
        fractional_inforce,
        liab,
        basis,
    ));
}

/// Emit per-holding trace records for any bond/MBS/swap whose
/// `holding_id` is in the collector's filter. Called once per block-
/// month from `step_block`. Skips holdings that aren't in the filter
/// so portfolios with thousands of untagged holdings pay only one
/// `should_record_holding` check per holding per month.
fn emit_holding_trace(
    trace: &actuarial_math::trace::TraceCollector,
    block_id: &str,
    month: u32,
    portfolio: &AssetPortfolio,
) {
    use actuarial_math::ProjectionBasis;
    use actuarial_math::trace::record::{CalculationRecord as R, CyclePhase};

    let phase = CyclePhase::Asset;
    let basis = ProjectionBasis::Current;

    for bond in &portfolio.bonds {
        if bond.holding_id.is_empty() || !trace.should_record_holding(&bond.holding_id) {
            continue;
        }
        let hid = &bond.holding_id;
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "par_value",
            bond.par_value,
            phase,
            basis,
        ));
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "coupon_rate",
            bond.coupon_rate,
            phase,
            basis,
        ));
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "remaining_months",
            bond.remaining_months as f64,
            phase,
            basis,
        ));
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "monthly_coupon_income",
            bond.par_value * bond.coupon_rate / 12.0,
            phase,
            basis,
        ));
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "purchase_yield",
            bond.purchase_yield,
            phase,
            basis,
        ));
    }

    for mbs in &portfolio.mbs {
        if mbs.holding_id.is_empty() || !trace.should_record_holding(&mbs.holding_id) {
            continue;
        }
        let hid = &mbs.holding_id;
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "current_balance",
            mbs.current_balance,
            phase,
            basis,
        ));
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "coupon_rate",
            mbs.coupon_rate,
            phase,
            basis,
        ));
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "age_months",
            mbs.age_months as f64,
            phase,
            basis,
        ));
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "cumulative_prepaid_pct",
            mbs.cumulative_prepaid_pct,
            phase,
            basis,
        ));
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "cumulative_losses",
            mbs.cumulative_losses,
            phase,
            basis,
        ));
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "monthly_coupon_income",
            mbs.current_balance * mbs.coupon_rate / 12.0,
            phase,
            basis,
        ));
    }

    for swap in &portfolio.swaps {
        if swap.holding_id.is_empty() || !trace.should_record_holding(&swap.holding_id) {
            continue;
        }
        let hid = &swap.holding_id;
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "notional",
            swap.notional,
            phase,
            basis,
        ));
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "fixed_rate",
            swap.fixed_rate,
            phase,
            basis,
        ));
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "current_floating_rate",
            swap.current_floating_rate,
            phase,
            basis,
        ));
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "monthly_net_settlement",
            swap.monthly_net_income(),
            phase,
            basis,
        ));
        trace.record(R::holding_leaf(
            hid,
            block_id,
            month,
            "remaining_months",
            swap.remaining_months as f64,
            phase,
            basis,
        ));
    }
}

#[cfg(test)]
mod discrete_stochastic_tests;
#[cfg(test)]
mod evidence_poison_tests;
#[cfg(test)]
mod fixed_block_tests;
#[cfg(test)]
mod iswl_block_tests;
#[cfg(test)]
mod par_wl_block_tests;
#[cfg(test)]
mod reinsurance_tests;
#[cfg(test)]
mod tests;
