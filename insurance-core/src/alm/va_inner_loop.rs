//! VA AG 43 / VM-21 stochastic inner-loop reserve dispatch (`spec/va-nested-stochastic`, Phase 2).
//!
//! Bridges `AlmOrchestrator::compute_block_reserves_impl` to
//! `actuarial_math::gpu::run_va_nested` (`KernelId::VariableAnnuity`), running
//! on Metal/Vulkan GPU when `SimplifiedKernel` + `reserve_dispatcher` is active
//! and falling back cleanly to the fused `f64` Rayon CPU engine otherwise.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use actuarial_math::ad::{FullEngineGreeksPolicy, GreeksMethod};
use actuarial_math::annuity::deferred::{Crediting, DeferredAnnuitySpec};
use actuarial_math::decrement::LapseLookupParams;
use actuarial_math::fixed::ProjectionAssumptions;
use actuarial_math::gpu::va_nested::{
    VaNestedConfig, VaPackInputs, VaPathStateF64, VaPolicyF64, VaValuationMetric,
    monthly_decrement, pack_va_policy, run_va_nested_cpu_f64, step_va_month_f64,
};
use actuarial_math::gpu::{
    DeltaSeedMode, FeeSensitivityTarget, GpuVaScenarioBuffer, KernelId, KernelRegistry, MechanicId,
    RateRhoMode, VA_RF_CLAMP_MAX, VA_RF_CLAMP_MIN, VaGbmVolMetadata, VaGreeksConfig,
    VaGreeksPolicyGroup, VaGreeksPolicyMetaF64, VaGreeksResult, VaGreeksRunConfig, VaPolicyGroup,
    VaSensitivity, VaSensitivityTriple, VegaVolTarget, compute_va_vega_return_tangents,
    pack_va_policy_greeks_meta, run_va_nested_greeks_cpu_f64,
    run_va_nested_greeks_grouped_with_digest, run_va_nested_grouped_with_digest,
    upload_va_scenario_buffer_with_digest, va_scenario_content_hash,
};
use actuarial_math::gpvad::{
    AccumulationMode, AggregateReserveProvenance, CteAggregationGrouping, ReserveModelTier,
};
use actuarial_math::mortality::get_effective_mortality_rate;
use actuarial_math::policy_month::deferred_annuity::{
    CreditState, CreditingTerms, DeferredAnnuityFamily,
};
use actuarial_math::policy_month::{PolicyClock, PolicyMonthState, PremiumTerms, step_month};
use actuarial_math::scenario::config::{CurveConstruction, Measure};
use actuarial_math::scenario::{
    AssetClass, GeneratedScenario, ScenarioConfig, ScenarioGenerator, VulReturnAssumption,
};
use flexible_engine::aggregation::compute_cte;
use flexible_engine::expense_category::InflationFactors;
use flexible_engine::expenses::{ExpenseDrivers, inflation_factor};
use flexible_engine::inner_loop::{InnerLoopConfig, InnerLoopValuation, StochasticInnerConfig};
use rayon::prelude::*;

use super::AlmOrchestrator;
use super::inner_loop::ReserveComputeContext;
use super::stochastic_dispatch::{
    FamilyClassification, ScreenedEligibility, StagedDispatchCommit, StochasticDispatchOutcome,
    collect_subgroup_basis_names, record_alm_warning, screen_block_eligibility,
};
use super::types::{
    BlockState, ContractState, MonthlyEconomicData, PolicyStateEntry, VaBlockGreeks,
};
use crate::diagnostics::{
    Diagnostic, DiagnosticCategory, DiagnosticCollector, DiagnosticContext, Severity,
};

/// Default inner projection horizon (months) for VA AG 43 / VM-21 valuations
/// when `scenario_template.projection_months == 0`.
const VA_DEFAULT_INNER_MONTHS: u32 = 360;
/// Maximum inner projection horizon representable in the 12-bit packed GPU
/// `horizon_months` field (`0x0FFF = 4095` months ≈ 341 years).
const VA_PACKED_MAX_HORIZON_MONTHS: u32 = 0x0FFF;
/// Reference terminal age (years) used to detect when a lifetime rider
/// (Lifetime GLWB or GMIB `LifeAnnuityStream`) is truncated by the inner
/// scenario horizon with no terminal value.
const VA_LIFETIME_TERMINAL_AGE_YEARS: u32 = 100;
/// Policy-year stride for precomputed monthly mortality and lapse tables
/// (100 policy years = 1,200 months, covering lifetime GLWB/GMIB projections).
const VA_TABLE_STRIDE_YEARS: u32 = 100;
/// Upper bound on cached VA inner-scenario matrices per orchestrator (~128 MB
/// worst-case at 100 scenarios × 360 months × 8 AssetClass f64s) so long CIR
/// multi-outer sweeps stay bounded while every block in the same `(outer, month)`
/// still hits the cache.
const VA_SCENARIO_CACHE_MAX_ENTRIES: usize = 64;

/// Resolve the effective VA inner projection horizon (months) from the
/// stochastic inner-loop configuration instead of silently hard-clamping at 360.
#[inline]
fn effective_va_inner_horizon(stoch: &StochasticInnerConfig) -> u32 {
    let requested = stoch.scenario_template.projection_months;
    if requested == 0 {
        VA_DEFAULT_INNER_MONTHS
    } else {
        requested.min(VA_PACKED_MAX_HORIZON_MONTHS)
    }
}

/// Compute a VA policy's inner projection horizon and report whether its
/// contract maturity or lifetime rider obligation extends beyond
/// `inner_horizon_months` with no terminal value.
///
/// Returns `(horizon_months, Some(uncapped_needed_months))` when truncated, or
/// `(horizon_months, None)` when the full obligation fits inside
/// `inner_horizon_months`.
fn compute_va_policy_horizon(
    spec: &actuarial_math::annuity::DeferredAnnuitySpec,
    da_state: &actuarial_math::policy_month::deferred_annuity::DeferredAnnuityState,
    policy_month: u32,
    attained_age_months: u32,
    inner_horizon_months: u32,
) -> (u32, Option<u32>) {
    let is_lifetime_glwb = spec.glwb.as_ref().is_some_and(|g| !g.finite_balance);
    let is_lifetime_gmib = spec.gmib.as_ref().is_some_and(|g| {
        g.settlement == actuarial_math::annuity::GmibSettlement::LifeAnnuityStream
    });

    if !is_lifetime_gmib
        && !is_lifetime_glwb
        && spec.gmab.is_none()
        && let Some(mm) = da_state.maturity_month
    {
        let needed = mm.saturating_sub(policy_month).saturating_add(1).max(1);
        if needed > inner_horizon_months {
            return (inner_horizon_months, Some(needed));
        }
        return (needed, None);
    }

    if is_lifetime_glwb || is_lifetime_gmib {
        let terminal_age_months = VA_LIFETIME_TERMINAL_AGE_YEARS * 12;
        let needed = terminal_age_months
            .saturating_sub(attained_age_months)
            .max(1);
        if needed > inner_horizon_months {
            return (inner_horizon_months, Some(needed));
        }
        return (inner_horizon_months, None);
    }

    if let Some(mm) = da_state.maturity_month {
        let needed = mm.saturating_sub(policy_month).saturating_add(1).max(1);
        if needed > inner_horizon_months {
            return (inner_horizon_months, Some(needed));
        }
    }

    (inner_horizon_months, None)
}

/// Emit a non-spammy warning (`ProjectionTruncated`) at `alm_month == 0` when
/// one or more VA policies in a block carry lifetime obligations or maturities
/// extending past `inner_horizon_months` with no terminal value.
fn record_va_horizon_truncation_diagnostic(
    collector: &DiagnosticCollector,
    block_id: &str,
    basis_name: &str,
    alm_month: u32,
    inner_horizon_months: u32,
    truncated_count: usize,
    max_needed_months: u32,
) {
    if truncated_count == 0 || alm_month != 0 {
        return;
    }
    tracing::warn!(
        block = %block_id,
        basis = %basis_name,
        month = alm_month,
        truncated_policies = truncated_count,
        inner_horizon_months = inner_horizon_months,
        max_needed_months = max_needed_months,
        "VA inner projection horizon truncates lifetime/post-horizon obligations with no terminal value"
    );
    collector.record(Diagnostic {
        severity: Severity::Warning,
        category: DiagnosticCategory::ProjectionTruncated,
        context: DiagnosticContext::alm(block_id, alm_month),
        message: format!(
            "{truncated_count} VA policy/policies on basis '{basis_name}' have lifetime rider \
             obligations or maturities extending up to {max_needed_months} months, truncated at \
             inner horizon {inner_horizon_months} months with zero terminal value; increase \
             scenario_template.projection_months to cover the full lifetime tail"
        ),
    });
}

/// Cache key for a generated VA inner risk-neutral scenario matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct VaScenarioCacheKey {
    template_hash: u64,
    num_scenarios: u32,
    max_inner_months: u32,
    seed: u64,
    initial_factors_bits: [u64; 3],
    fallback_disc_bits: u64,
}

/// Immutable extracted inner risk-neutral return + discount matrices stored at
/// `max_inner_months` (`effective_va_inner_horizon`) so blocks with different
/// ragged horizons share one allocation cleanly (each policy still terminates
/// at its own `horizon_months`).
///
/// When a GPU context is active, `gpu_buf` holds the pre-uploaded `wgpu::Buffer`
/// for `rn_returns` and pre-cast `f32` discount factors so multi-block and
/// multi-outer-scenario dispatches incur zero repeated PCIe uploads.
pub(super) struct CachedVaScenarioBatch {
    pub(super) num_scenarios: usize,
    pub(super) max_inner_months: u32,
    pub(super) rn_returns: Vec<[f64; 8]>,
    pub(super) rn_disc: Vec<f64>,
    /// Clamped annual risk-free rates (`N × max_inner_months`) consumed only when
    /// `RateRhoMode::RiskNeutralGbmDrift` is active (`spec/pathwise-ad-greeks` D-3).
    pub(super) rn_rf: Vec<f64>,
    /// `true` iff generated under `Measure::RiskNeutral` GBM without external `asset_class_returns`.
    pub(super) is_risk_neutral_gbm: bool,
    /// Risk-neutral GBM volatility metadata for pathwise Vega (`REQ-112`).
    pub(super) gbm_vol_meta: VaGbmVolMetadata,
    /// Precomputed 64-bit digest over `(rn_returns, rn_disc)` so repeated
    /// GPU dispatches validate `gpu_buf` in O(1) without re-hashing ~20 MB (#478).
    pub(super) content_hash: u64,
    pub(super) gpu_buf: Option<Arc<GpuVaScenarioBuffer>>,
}

/// Precomputed per-block VA stochastic reserve output produced by a fused
/// month-level cross-block GPU pass (`precompute_batched_va_reserves`) and
/// popped in O(1) inside `dispatch_va_stochastic_reserves`.
pub(super) struct PrecomputedVaBlockResult {
    pub(super) pre_reserves: HashMap<String, f64>,
    pub(super) outcome: StochasticDispatchOutcome,
    pub(super) va_greeks: HashMap<String, VaBlockGreeks>,
}

/// Bounded FIFO cache of [`CachedVaScenarioBatch`] entries shared across blocks
/// within a month and across outer scenarios via `run_preserving_caches`.
#[derive(Default)]
pub(super) struct VaScenarioCache {
    map: HashMap<VaScenarioCacheKey, Arc<CachedVaScenarioBatch>>,
    order: VecDeque<VaScenarioCacheKey>,
}

impl VaScenarioCache {
    pub(super) fn get(&self, key: &VaScenarioCacheKey) -> Option<Arc<CachedVaScenarioBatch>> {
        self.map.get(key).cloned()
    }

    pub(super) fn insert(
        &mut self,
        key: VaScenarioCacheKey,
        val: Arc<CachedVaScenarioBatch>,
    ) -> Arc<CachedVaScenarioBatch> {
        if let Some(existing) = self.map.get(&key) {
            return Arc::clone(existing);
        }
        while self.map.len() >= VA_SCENARIO_CACHE_MAX_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(key);
        self.map.insert(key, Arc::clone(&val));
        val
    }

    pub(super) fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.map.len()
    }
}

/// Deterministic 64-bit FNV-1a hash of a `ScenarioConfig` template (serialized
/// to JSON) so distinct templates never collide in `VaScenarioCache`.
fn hash_scenario_template(template: &ScenarioConfig) -> u64 {
    let bytes = serde_json::to_vec(template).unwrap_or_default();
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in &bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Per-policy carry seed returned by [`AlmOrchestrator::dispatch_va_stochastic_reserves`]
/// so `WindowThenAnniversary` / `Annual` cadences carry flat between switch points.
pub(super) struct VaCarrySeed {
    pub policy_idx: usize,
    pub basis_idx: usize,
    pub basis_name: String,
    pub per_unit_reserve: f64,
    pub per_unit_adjusted: f64,
    pub fractional_months: f64,
    pub monthly_rate: f64,
}

/// Format the `stochastic_reserve_provenance` map key for a VA/RILA/IUL
/// subgroup (and optional heterogeneous `FullEngine` cohort).
///
/// Preserves `{block_id}_m{alm_month}_{basis_name}_{suffix}` for single-group,
/// single-cohort blocks while disambiguating multi-subgroup (`ProductKey`) and
/// multi-cohort runs so later subgroups/cohorts never overwrite earlier entries.
pub(super) fn stochastic_provenance_key(
    block_id: &str,
    alm_month: u32,
    subgroup_key: Option<&str>,
    basis_name: &str,
    cohort_idx: Option<usize>,
    suffix: &str,
) -> String {
    match (subgroup_key, cohort_idx) {
        (Some(pkey), Some(ci)) => {
            format!("{block_id}_m{alm_month}_{pkey}_{basis_name}_c{ci}_{suffix}")
        }
        (Some(pkey), None) => format!("{block_id}_m{alm_month}_{pkey}_{basis_name}_{suffix}"),
        (None, Some(ci)) => format!("{block_id}_m{alm_month}_{basis_name}_c{ci}_{suffix}"),
        (None, None) => format!("{block_id}_m{alm_month}_{basis_name}_{suffix}"),
    }
}

/// Extract per-scenario monthly multi-asset return matrix (`N × max_months`),
/// cumulative risk-free discount factor matrix (`N × (max_months + 1)`),
/// clamped annual risk-free rates (`N × max_months`), and whether all months
/// were risk-neutral GBM paths without externally supplied `asset_class_returns`.
fn extract_va_scenario_matrices(
    scenarios: &[GeneratedScenario],
    max_months: usize,
    fallback_discount_annual: f64,
    is_risk_neutral_measure: bool,
) -> (Vec<[f64; 8]>, Vec<f64>, Vec<f64>, bool) {
    let n = scenarios.len();
    let mut rn_returns = Vec::with_capacity(n * max_months);
    let mut rn_disc = Vec::with_capacity(n * (max_months + 1));
    let mut rn_rf = Vec::with_capacity(n * max_months);
    let mut is_risk_neutral_gbm = is_risk_neutral_measure && !scenarios.is_empty();

    for scen in scenarios {
        let mut cum_disc = 1.0_f64;
        rn_disc.push(cum_disc);
        for t in 0..max_months {
            if let Some(gm) = scen.months.get(t) {
                let r_rf = gm.risk_free_rate.clamp(-0.5, 1.0);
                let rf_m = actuarial_math::interest::monthly_equivalent(r_rf);
                let mut row = [rf_m; 8];
                row[7] = 0.0;

                if let Some(ref ac) = gm.asset_class_returns {
                    is_risk_neutral_gbm = false;
                    for &(class, ret) in ac {
                        row[class.index()] = ret;
                    }
                } else if let Some(eq) = gm.equity_return {
                    row[AssetClass::Equity.index()] = eq;
                    row[AssetClass::InternationalEquity.index()] = eq;
                    row[AssetClass::RealEstate.index()] = eq;
                    row[AssetClass::Alternatives.index()] = eq;
                    row[AssetClass::Balanced.index()] = 0.6 * eq + 0.4 * rf_m;
                    row[AssetClass::FixedIncome.index()] = rf_m;
                    row[AssetClass::MoneyMarket.index()] = rf_m;
                } else {
                    is_risk_neutral_gbm = false;
                }
                rn_returns.push(row);
                rn_rf.push(r_rf);
                cum_disc *= actuarial_math::common::det_math::exp(-r_rf / 12.0);
                rn_disc.push(cum_disc);
            } else {
                let clamped_fb = fallback_discount_annual.clamp(-0.5, 1.0);
                let rf_m = actuarial_math::interest::monthly_equivalent(fallback_discount_annual);
                let mut row = [rf_m; 8];
                row[7] = 0.0;
                rn_returns.push(row);
                rn_rf.push(clamped_fb);
                cum_disc *= actuarial_math::common::det_math::exp(-fallback_discount_annual / 12.0);
                rn_disc.push(cum_disc);
            }
        }
    }

    (rn_returns, rn_disc, rn_rf, is_risk_neutral_gbm)
}

/// How the 3-factor CIR initial state for VA inner risk-neutral generation was
/// determined from the outer economic scenario at month `m`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VaInnerFactorSource {
    /// Outer scenario supplied explicit non-zero 3-factor CIR state.
    OuterCirFactors,
    /// Outer scenario (e.g. AIRG or GOES) carried no CIR latent factors; the
    /// template's `initial_factors` were scaled to reproduce the outer month's
    /// `risk_free_rate` (mirroring `apply_stochastic_factor_state`).
    ScaledFromOuterRf,
    /// Outer scenario had neither CIR factors nor a representable positive
    /// `risk_free_rate`; fell back to the template's static `initial_factors`.
    TemplateFallback,
}

impl VaInnerFactorSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::OuterCirFactors => "outer_cir_factors",
            Self::ScaledFromOuterRf => "scaled_from_outer_rf",
            Self::TemplateFallback => "template_fallback",
        }
    }
}

/// Resolve the 3-factor CIR initial state for VA inner-loop scenario generation
/// at an outer month. When the outer scenario carries no CIR factors (AIRG/GOES),
/// scales the template's `initial_factors` so the short rate matches the outer
/// month's `risk_free_rate` (matching `alm_setup::apply_stochastic_factor_state`).
pub(super) fn resolve_va_initial_factors(
    stoch: &StochasticInnerConfig,
    outer_factors: Option<[f64; 3]>,
    outer_risk_free_rate: f64,
) -> ([f64; 3], VaInnerFactorSource) {
    if let Some(factors) = outer_factors
        && factors.iter().any(|&f| f.abs() > 1e-12)
    {
        return (factors, VaInnerFactorSource::OuterCirFactors);
    }

    let tpl = stoch.scenario_template.initial_factors;
    if outer_risk_free_rate.is_finite() && outer_risk_free_rate > 0.0 {
        let loaded = matches!(
            stoch.scenario_template.curve_construction,
            CurveConstruction::FactorLoadings { .. }
        );
        let base = if loaded {
            tpl[0] + tpl[1]
        } else {
            tpl[0] + tpl[1] + tpl[2]
        };
        let target = if loaded {
            outer_risk_free_rate
        } else {
            actuarial_math::common::det_math::ln(1.0 + outer_risk_free_rate)
        };
        if base > 0.0 && target > 0.0 {
            let s = target / base;
            return (
                [tpl[0] * s, tpl[1] * s, tpl[2] * s],
                VaInnerFactorSource::ScaledFromOuterRf,
            );
        }
    }

    (tpl, VaInnerFactorSource::TemplateFallback)
}

/// Shared allocation & carry-seed builder used by BOTH the single-block and
/// cross-block batched VA reserve paths so carried reserves use identical
/// monthly compounding `(1 + r)^(1/12) - 1` and AV/inforce weighting regardless
/// of batching or GPU presence.
pub(super) fn build_va_carry_seeds(
    entries: &[(usize, &PolicyStateEntry, usize)],
    basis_name: &str,
    total_ag43_reserve: f64,
    av_total: f64,
    fallback_disc: f64,
) -> (Vec<VaCarrySeed>, HashSet<String>) {
    let use_av_weights = av_total > 0.0;
    let total_weight: f64 = if use_av_weights {
        av_total
    } else {
        entries
            .iter()
            .map(|&(_, e, _)| e.state.inforce)
            .sum::<f64>()
            .max(1e-12)
    };
    let monthly_rate = actuarial_math::interest::monthly_equivalent(fallback_disc);

    let mut carry_seeds = Vec::with_capacity(entries.len());
    let mut dispatched_ids = HashSet::with_capacity(entries.len());
    for &(pol_idx, entry, basis_idx) in entries {
        let w = if use_av_weights {
            entry.state.account_value * entry.state.inforce
        } else {
            entry.state.inforce
        };
        let allocated = total_ag43_reserve * (w / total_weight);
        let per_unit = if entry.state.inforce > 0.0 {
            allocated / entry.state.inforce
        } else {
            0.0
        };
        carry_seeds.push(VaCarrySeed {
            policy_idx: pol_idx,
            basis_idx,
            basis_name: basis_name.to_string(),
            per_unit_reserve: per_unit,
            per_unit_adjusted: per_unit,
            fractional_months: 0.0,
            monthly_rate,
        });
        dispatched_ids.insert(entry.policy_id.clone());
    }
    (carry_seeds, dispatched_ids)
}

type VaMortCellMap<'a> = HashMap<(&'a str, u32, Option<u32>), (u16, Option<u32>)>;
type VaLapseCellMap<'a> = HashMap<(&'a str, u32), (u16, u128, u128)>;

/// Populate `VA_TABLE_STRIDE_YEARS` monthly mortality decrements for one
/// `(product_key, issue_age, issue_year)` cell.
///
/// Returns the first policy year (`1..=VA_TABLE_STRIDE_YEARS`) where
/// `get_effective_mortality_rate` returned `None`, if any. Missing tail slots
/// beyond the mortality table's range carry forward the last valid annual rate
/// (or `1.0` if no rate existed) rather than silently inserting `0.0` (B6).
fn populate_va_mortality_row(
    valuation: &InnerLoopValuation<'_>,
    issue_age: u32,
    issue_year: Option<u32>,
    out_table: &mut Vec<f64>,
) -> Option<u32> {
    let mut first_missing_yr: Option<u32> = None;
    let mut last_valid_q: Option<f64> = None;
    for yr in 1..=VA_TABLE_STRIDE_YEARS {
        let cal_yr = issue_year.map(|iy| iy + yr - 1);
        let q_ann = match get_effective_mortality_rate(
            valuation.assumptions.mortality,
            valuation.assumptions.underwriting,
            issue_age,
            yr,
            cal_yr,
        ) {
            Some(q) => {
                last_valid_q = Some(q);
                q
            }
            None => {
                first_missing_yr.get_or_insert(yr);
                last_valid_q.unwrap_or(1.0)
            }
        };
        out_table.push(monthly_decrement(q_ann));
    }
    first_missing_yr
}

/// Last policy year (`1..=VA_TABLE_STRIDE_YEARS`) touched by a VA policy
/// starting at `policy_month` and running for `horizon` months.
#[inline]
fn va_policy_end_year(policy_month: u32, horizon: u32) -> u32 {
    if horizon == 0 {
        return 0;
    }
    let last_month = policy_month
        .saturating_sub(1)
        .saturating_add(horizon.saturating_sub(1));
    (last_month / 12 + 1).min(VA_TABLE_STRIDE_YEARS)
}

/// Deterministic VA inner-loop RNG seed derivation (`spec/va-nested-stochastic` D-5, B2).
///
/// - When `common_random_numbers == false` (default), mixes `outer_scenario_idx`
///   into the seed so distinct outer scenarios draw independent inner risk-neutral
///   streams (`outer_scenario_idx == 0` simplifies identically to `base + month * 10_000`).
/// - When `common_random_numbers == true`, intentionally shares the same inner
///   stream across outer scenarios for CRN variance reduction.
#[inline]
pub(super) fn va_inner_seed(
    base_seed: u64,
    alm_month: u32,
    outer_scenario_idx: u32,
    common_random_numbers: bool,
) -> u64 {
    const GOLDEN_RATIO_64: u64 = 0x9e37_79b9_7f4a_7c15;
    let month_term = (alm_month as u64).wrapping_mul(10_000);
    if common_random_numbers {
        base_seed.wrapping_add(month_term)
    } else {
        base_seed
            .wrapping_add(month_term)
            .wrapping_add((outer_scenario_idx as u64).wrapping_mul(GOLDEN_RATIO_64))
    }
}

/// Extract a flat per-policy monthly company maintenance expense for the VA
/// GPU/IR kernel (`VaPolicyF64::maintenance_expense_monthly`, B5).
///
/// Exhaustively destructures [`flexible_engine::expense_category::DurationRow`]
/// so any non-flat, duration-varying, inflated, or event-driven expense category
/// refuses kernel dispatch cleanly (`Err`) and routes the block to `FullEngine`,
/// where `evaluate_va_full_engine_expenses` evaluates the full schedule.
fn extract_va_flat_monthly_expense(
    valuation: &InnerLoopValuation<'_>,
) -> Result<f64, super::reserve_backstops::KernelRefusalReason> {
    use super::reserve_backstops::KernelRefusalReason;
    use flexible_engine::assumption_bundle::InflationMode;
    use flexible_engine::expense_category::DurationRow;

    let Some(expenses) = valuation.assumptions.expenses else {
        return Ok(0.0);
    };
    if expenses.categories.is_empty() {
        return Ok(0.0);
    }
    let has_inflation = match expenses.inflation.mode {
        InflationMode::Flat => {
            expenses.inflation.rate.unwrap_or(0.0).abs() > 1e-12
                || expenses.inflation.margin.unwrap_or(0.0).abs() > 1e-12
        }
        InflationMode::Vector | InflationMode::Scenario => true,
    };
    if has_inflation
        && expenses
            .categories
            .iter()
            .any(|c| c.columns.per_policy.inflate)
    {
        return Err(KernelRefusalReason::InflatedCompanyExpenses);
    }
    let mut annual_per_policy = 0.0_f64;
    for cat in &expenses.categories {
        if !cat.adjustments.is_empty() {
            return Err(KernelRefusalReason::AdjustedCompanyExpenses);
        }
        if cat.durations.len() != 1 || cat.durations[0].from > 1 {
            return Err(KernelRefusalReason::DurationVaryingCompanyExpenses);
        }
        let DurationRow {
            from: _,
            per_policy,
            fy_extra,
            pct_paid_premium,
            per_surrender,
            per_death,
            per_maturity,
            at_issue,
            per_thousand,
            pct_account_value,
            pct_nar,
            pct_first_year_premium,
        } = cat.durations[0];
        if fy_extra != 0.0
            || pct_paid_premium != 0.0
            || per_surrender != 0.0
            || per_death != 0.0
            || per_maturity != 0.0
            || at_issue != 0.0
            || per_thousand != 0.0
            || pct_account_value != 0.0
            || pct_nar != 0.0
            || pct_first_year_premium != 0.0
        {
            return Err(KernelRefusalReason::NonFlatCompanyExpenses);
        }
        annual_per_policy += per_policy;
    }
    Ok(annual_per_policy / 12.0)
}

/// Evaluate company expenses (maintenance + acquisition categories) for one VA
/// policy-month step on the `FullEngine` path using `ResolvedExpenses`.
/// Build [`AggregateReserveProvenance`] for a committed VA AG 43 / VM-21 firing
/// so `RunManifest.aggregate_stochastic_reserve` records the exact model tier
/// and accumulation mode (`ExactCpuF64` vs `GpuWorkgroupF32Neumaier`, E4/E16).
fn build_va_reserve_provenance(
    cte_level: f64,
    num_scenarios: usize,
    av_total: f64,
    used_gpu: bool,
    model_tier: ReserveModelTier,
) -> AggregateReserveProvenance {
    AggregateReserveProvenance {
        regulatory_basis: "ag43_vm21".to_string(),
        starting_asset_basis: "account_value".to_string(),
        starting_assets: av_total.max(0.0),
        discount_path_source: "risk_neutral_inner_disc".to_string(),
        cash_flow_timing: "end_of_month".to_string(),
        cte_level,
        num_scenarios: num_scenarios as u32,
        allocation_basis: "account_value".to_string(),
        num_tiles: 1,
        accumulation_mode: if used_gpu {
            AccumulationMode::GpuWorkgroupF32Neumaier
        } else {
            AccumulationMode::ExactCpuF64
        },
        post_cte_adjustment: 0.0,
        earned_rate_source: None,
        model_tier,
    }
}

/// Partition a family's eligible firing policies according to the run's
/// configured [`CteAggregationGrouping`] (F3): `ProductKey` splits into one
/// subgroup per `product_key` (preserving encounter order); `Block` and
/// `ProductFamily` keep the family's eligible policies in one subgroup.
pub(super) fn partition_by_cte_grouping<'p>(
    eligible: Vec<(usize, &'p PolicyStateEntry)>,
    grouping: CteAggregationGrouping,
) -> Vec<Vec<(usize, &'p PolicyStateEntry)>> {
    if eligible.is_empty() {
        return Vec::new();
    }
    if grouping != CteAggregationGrouping::ProductKey {
        return vec![eligible];
    }
    let mut groups: Vec<Vec<(usize, &'p PolicyStateEntry)>> = Vec::new();
    let mut index_by_key: HashMap<&'p str, usize> = HashMap::new();
    for item in eligible {
        let key = item.1.product_key.as_str();
        if let Some(&idx) = index_by_key.get(key) {
            groups[idx].push(item);
        } else {
            let idx = groups.len();
            index_by_key.insert(key, idx);
            groups.push(vec![item]);
        }
    }
    groups
}

/// Evaluate company expenses (maintenance + acquisition categories) for one VA
/// or RILA policy-month step on the `FullEngine` path using `ResolvedExpenses`.
///
/// Unit convention of parameters:
/// - `bom_av` and `face_amount` are **per-contract** (as reported by
///   `DeferredAnnuityFlows::bom_account_value` and `MonthStep::death_benefit`);
///   `account_value` and `net_amount_at_risk` are scaled by `bom_inforce` to
///   match `ExpenseDrivers`'s pool-level contract, while `face_amount` stays
///   per-contract (scaled inside `ExpenseCategory::monthly_amount`).
/// - `premium`, `death_count`, `surrender_count`, and `maturity_count` arrive
///   **pool-level** already.
#[expect(clippy::too_many_arguments)]
pub(super) fn evaluate_va_full_engine_expenses(
    valuation: &InnerLoopValuation<'_>,
    policy_month: u32,
    inner_step_month: u32,
    bom_inforce: f64,
    bom_av: f64,
    premium: f64,
    death_count: f64,
    surrender_count: f64,
    maturity_count: f64,
    face_amount: f64,
) -> f64 {
    let Some(expenses) = valuation.assumptions.expenses else {
        return 0.0;
    };
    if expenses.categories.is_empty() {
        return 0.0;
    }
    let policy_year = ((policy_month.saturating_sub(1)) / 12 + 1).min(u16::MAX as u32) as u16;
    let cal_factor = inflation_factor(&expenses.inflation, inner_step_month).unwrap_or(1.0);
    let issue_factor = inflation_factor(&expenses.inflation, policy_month).unwrap_or(1.0);
    let factors = InflationFactors {
        calendar: cal_factor,
        issue: issue_factor,
    };
    let drivers = ExpenseDrivers {
        policy_month,
        policy_year,
        face_amount,
        account_value: bom_av.max(0.0) * bom_inforce,
        net_amount_at_risk: (face_amount - bom_av).max(0.0) * bom_inforce,
        premium,
        first_year_premium: if policy_year == 1 { premium } else { 0.0 },
        target_premium: premium,
        death_count,
        surrender_count,
        inforce: bom_inforce,
        maturity_count,
    };
    expenses
        .categories
        .iter()
        .filter_map(|cat| cat.monthly_amount(&drivers, &factors).ok())
        .sum()
}

/// Evaluate producer commission cash flows for one VA or RILA `FullEngine`
/// policy-month step using `valuation.assumptions.commissions` (#496 / H3).
///
/// Scales unit `target_premium` by `bom_inforce` so both
/// `pct_premium_up_to_target` and `pct_target_premium_once` remain strictly
/// linear in `inforce` (matching `step.premium = bom_inforce * modal_due`).
pub(super) fn evaluate_full_engine_commissions(
    valuation: &InnerLoopValuation<'_>,
    policy_month: u32,
    bom_inforce: f64,
    premium: f64,
    annual_premium: f64,
) -> Result<f64, String> {
    if valuation.assumptions.commissions.is_empty() {
        return Ok(0.0);
    }
    let policy_year = ((policy_month.saturating_sub(1)) / 12 + 1).min(u16::MAX as u32) as u16;
    let drivers = ExpenseDrivers {
        policy_month,
        policy_year,
        premium,
        first_year_premium: if policy_year == 1 { premium } else { 0.0 },
        target_premium: annual_premium * bom_inforce,
        inforce: bom_inforce,
        ..Default::default()
    };
    let mut total = 0.0_f64;
    for category in valuation.assumptions.commissions {
        let amt = category
            .monthly_amount(&drivers)
            .map_err(|e| format!("commission category '{}' failed: {e}", category.name))?;
        total += amt;
    }
    Ok(total)
}

/// Build a `VulReturnAssumption` for one VA inner risk-neutral scenario slice
/// (`rn_returns[n * max_inner_months .. (n + 1) * max_inner_months]`), padded
/// by `start_policy_month - 1` leading slots so `VulReturnAssumption::Scenario`
/// (which indexes by `clock.policy_month - 1`) reads `slice[t]` at inner step `t`.
fn vul_return_assumption_from_va_slice(
    allocation: &HashMap<AssetClass, f64>,
    slice: &[[f64; 8]],
    start_policy_month: u32,
) -> VulReturnAssumption {
    let pad = start_policy_month.saturating_sub(1) as usize;
    let mut series: HashMap<AssetClass, Vec<f64>> = HashMap::with_capacity(AssetClass::ALL.len());
    for ac in AssetClass::ALL {
        let ci = ac.index();
        let mut v = Vec::with_capacity(pad + slice.len());
        v.resize(pad, 0.0);
        v.extend(slice.iter().map(|row| row[ci]));
        series.insert(ac, v);
    }
    VulReturnAssumption::Scenario {
        allocations: allocation.clone(),
        return_series: series,
    }
}

/// Record a diagnostic when VA inner scenarios were anchored without explicit
/// outer CIR latent factors (AIRG/GOES outer sets). Emitted once at month 0 for
/// `ScaledFromOuterRf` (Info) and on any `TemplateFallback` (Warning).
fn record_va_factor_source_diagnostic(
    collector: &DiagnosticCollector,
    block_id: &str,
    alm_month: u32,
    source: VaInnerFactorSource,
    outer_rf: f64,
) {
    match source {
        VaInnerFactorSource::OuterCirFactors => {}
        VaInnerFactorSource::ScaledFromOuterRf if alm_month == 0 => {
            collector.record(Diagnostic {
                severity: Severity::Info,
                category: DiagnosticCategory::AssumptionsMissing,
                context: DiagnosticContext::alm(block_id, alm_month),
                message: format!(
                    "VA inner risk-neutral CIR factors synthesized from outer risk_free_rate \
                     ({outer_rf:.4}); outer scenario carries no latent CIR factors \
                     (inner_factor_source=scaled_from_outer_rf)"
                ),
            });
        }
        VaInnerFactorSource::ScaledFromOuterRf => {}
        VaInnerFactorSource::TemplateFallback => {
            collector.record(Diagnostic {
                severity: Severity::Warning,
                category: DiagnosticCategory::AssumptionsMissing,
                context: DiagnosticContext::alm(block_id, alm_month),
                message: format!(
                    "VA inner risk-neutral CIR factors fell back to static template initial_factors \
                     (outer risk_free_rate={outer_rf:.4} could not scale positive CIR factors; \
                     inner_factor_source=template_fallback)"
                ),
            });
        }
    }
}

/// Packed per-basis VA policy inputs and deduplicated mortality/lapse tables
/// shared by both single-block and cross-block batched VA dispatch (#478).
struct PackedVaPolicyBatch<'p, 'c> {
    stoch: &'c StochasticInnerConfig,
    fallback_disc: f64,
    va_policies: Vec<VaPolicyF64>,
    va_openings: Vec<VaPathStateF64>,
    /// Populated only when `va_greeks.enabled == true`; empty otherwise.
    va_policy_meta: Vec<VaGreeksPolicyMetaF64>,
    entries: Vec<(usize, &'p PolicyStateEntry, usize)>,
    mort_keys: Vec<(&'p str, u32, Option<u32>)>,
    mortality_table: Vec<f64>,
    lapse_keys: Vec<(&'p str, u32)>,
    lapse_table: Vec<f64>,
    truncated_count: usize,
    max_needed_months: u32,
}

enum VaPackOutcome<'p, 'c> {
    Empty,
    Aborted(super::reserve_backstops::GpuRoutingRefusal),
    Packed(Box<PackedVaPolicyBatch<'p, 'c>>),
}

/// Finalized AG 43 / VM-21 reserve output for one logical VA policy group.
struct FinalizedVaGroupReserve {
    total_ag43_reserve: f64,
    provenance: AggregateReserveProvenance,
    carry_seeds: Vec<VaCarrySeed>,
    dispatched_ids: HashSet<String>,
    used_gpu: bool,
}

/// Execute one or more VA policy groups through the GPU nested-stochastic kernel
/// (falling back cleanly to the Rayon `f64` CPU mirror with structured
/// `KernelFallback` diagnostics when local GPU execution fails or degrades).
#[expect(clippy::too_many_arguments)]
fn execute_va_nested_groups(
    groups: &[VaPolicyGroup<'_>],
    cached_scenarios: &CachedVaScenarioBatch,
    mortality_table: &[f64],
    lapse_table: &[f64],
    prefer_gpu: bool,
    collector: &DiagnosticCollector,
    diagnostic_block_id: &str,
    alm_month: u32,
    basis_name: &str,
    batched: bool,
) -> Vec<actuarial_math::gpu::va_nested::VaNestedResult> {
    let nested_cfg = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: cached_scenarios.max_inner_months,
        mort_stride: VA_TABLE_STRIDE_YEARS,
        lapse_stride: VA_TABLE_STRIDE_YEARS,
        metric: VaValuationMetric::Ag43Gpvad,
    };
    let run_cpu_per_group = || -> Vec<actuarial_math::gpu::va_nested::VaNestedResult> {
        groups
            .iter()
            .map(|g| {
                run_va_nested_cpu_f64(
                    g.policies,
                    g.openings,
                    &[],
                    &cached_scenarios.rn_returns,
                    &cached_scenarios.rn_disc,
                    cached_scenarios.num_scenarios,
                    mortality_table,
                    lapse_table,
                    &nested_cfg,
                )
            })
            .collect()
    };
    let record_fallback = |msg: String| {
        tracing::warn!(
            block = %diagnostic_block_id,
            month = alm_month,
            basis = %basis_name,
            groups = groups.len(),
            batched,
            "{msg}"
        );
        collector.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::KernelFallback,
            context: DiagnosticContext::alm(diagnostic_block_id, alm_month),
            message: msg,
        });
    };

    let mut fallback_recorded = false;
    let results = if prefer_gpu {
        match run_va_nested_grouped_with_digest(
            groups,
            cached_scenarios.gpu_buf.as_deref(),
            Some(cached_scenarios.content_hash),
            &[],
            &cached_scenarios.rn_returns,
            &cached_scenarios.rn_disc,
            cached_scenarios.num_scenarios,
            mortality_table,
            lapse_table,
            &nested_cfg,
            true,
        ) {
            Ok(r)
                if r.len() == groups.len() && r.iter().all(|res| !res.switch_points.is_empty()) =>
            {
                r
            }
            Ok(r) => {
                record_fallback(format!(
                    "KernelId::VariableAnnuity GPU dispatch returned {} results for {} group(s) \
                     (or empty switch_points) on block '{diagnostic_block_id}' basis '{basis_name}'; \
                     falling back to CPU f64 mirror",
                    r.len(),
                    groups.len()
                ));
                fallback_recorded = true;
                run_cpu_per_group()
            }
            Err(e) => {
                record_fallback(format!(
                    "KernelId::VariableAnnuity GPU dispatch failed for block '{diagnostic_block_id}' \
                     basis '{basis_name}' ({e}); falling back to CPU f64 mirror"
                ));
                fallback_recorded = true;
                run_cpu_per_group()
            }
        }
    } else {
        run_cpu_per_group()
    };

    if prefer_gpu && !fallback_recorded && results.iter().any(|r| !r.used_gpu) {
        record_fallback(format!(
            "KernelId::VariableAnnuity requested local GPU for block '{diagnostic_block_id}' \
             basis '{basis_name}' ({} group(s)), but executed on CPU f64 mirror \
             (used_gpu = false; va_gpu_fallback_to_cpu)",
            groups.len()
        ));
    }

    assert_eq!(
        results.len(),
        groups.len(),
        "VA nested results length must match dispatched group count"
    );
    results
}

/// Execute one or more VA policy groups through `KernelId::VariableAnnuityGreeks`,
/// falling back to CPU `Dual<f64, N>` with `DiagnosticCategory::KernelFallback` on
/// GPU failure/degradation. Returns `Err` only on config/scenario contract violations.
#[expect(clippy::too_many_arguments)]
fn execute_va_greeks_groups(
    groups: &[VaGreeksPolicyGroup<'_>],
    cached_scenarios: &CachedVaScenarioBatch,
    mortality_table: &[f64],
    lapse_table: &[f64],
    va_greeks_cfg: &VaGreeksConfig,
    prefer_gpu: bool,
    collector: &DiagnosticCollector,
    block_id: &str,
    alm_month: u32,
    basis_name: &str,
    batched: bool,
) -> Result<Vec<VaGreeksResult>, String> {
    let greeks_cfg = VaGreeksRunConfig {
        nested: VaNestedConfig {
            switch_points: vec![0],
            outer_months: 0,
            max_inner_months: cached_scenarios.max_inner_months,
            mort_stride: VA_TABLE_STRIDE_YEARS,
            lapse_stride: VA_TABLE_STRIDE_YEARS,
            metric: VaValuationMetric::Ag43Gpvad,
        },
        delta_mode: va_greeks_cfg.delta_mode,
        rate_rho_mode: va_greeks_cfg.rate_rho_mode,
        fee_target: va_greeks_cfg.fee_target,
        compute_mortality: va_greeks_cfg.compute_mortality,
        extra_sensitivities: va_greeks_cfg.extra_sensitivities.clone(),
        is_risk_neutral_gbm: cached_scenarios.is_risk_neutral_gbm,
        gbm_vol_meta: Some(cached_scenarios.gbm_vol_meta.clone()),
    };
    let (_, plan) = greeks_cfg.chunk_plan()?;
    let needs_rn_rf = plan
        .chunks()
        .iter()
        .flat_map(|c| c.lane_keys().map(|(_, k)| k))
        .any(|k| {
            matches!(
                k,
                VaSensitivity::Rho(RateRhoMode::RiskNeutralGbmDrift) | VaSensitivity::Vega(_)
            )
        });
    let rn_rf = needs_rn_rf.then_some(cached_scenarios.rn_rf.as_slice());
    let run_cpu = || -> Result<Vec<VaGreeksResult>, String> {
        groups
            .iter()
            .map(|g| {
                run_va_nested_greeks_cpu_f64(
                    g.policies,
                    g.openings,
                    g.policy_meta,
                    &[],
                    &cached_scenarios.rn_returns,
                    &cached_scenarios.rn_disc,
                    rn_rf,
                    cached_scenarios.num_scenarios,
                    mortality_table,
                    lapse_table,
                    &greeks_cfg,
                )
            })
            .collect()
    };
    let record_fallback = |msg: String| {
        tracing::warn!(block = %block_id, month = alm_month, basis = %basis_name, batched, "{msg}");
        collector.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::KernelFallback,
            context: DiagnosticContext::alm(block_id, alm_month),
            message: msg,
        });
    };
    let mut fallback_recorded = false;
    let results = if prefer_gpu {
        match run_va_nested_greeks_grouped_with_digest(
            groups,
            cached_scenarios.gpu_buf.as_deref(),
            Some(cached_scenarios.content_hash),
            &[],
            &cached_scenarios.rn_returns,
            &cached_scenarios.rn_disc,
            rn_rf,
            cached_scenarios.num_scenarios,
            mortality_table,
            lapse_table,
            &greeks_cfg,
            true,
        ) {
            Ok(r) if r.len() == groups.len() && r.iter().all(|x| !x.switch_points.is_empty()) => r,
            Ok(r) => {
                record_fallback(format!(
                    "KernelId::VariableAnnuityGreeks GPU returned {} for {} group(s) on '{block_id}'/{basis_name}; falling back to CPU Dual<f64, N>",
                    r.len(),
                    groups.len()
                ));
                fallback_recorded = true;
                run_cpu()?
            }
            Err(e) => {
                record_fallback(format!(
                    "KernelId::VariableAnnuityGreeks GPU failed on '{block_id}'/{basis_name} ({e}); falling back to CPU Dual<f64, N>"
                ));
                fallback_recorded = true;
                run_cpu()?
            }
        }
    } else {
        run_cpu()?
    };
    if prefer_gpu && !fallback_recorded && results.iter().any(|r| !r.used_gpu) {
        record_fallback(format!(
            "KernelId::VariableAnnuityGreeks requested GPU on '{block_id}'/{basis_name}, executed on CPU Dual<f64, N> (va_greeks_gpu_fallback_to_cpu)"
        ));
    }
    assert_eq!(results.len(), groups.len());
    Ok(results)
}

#[derive(Debug, Clone, Copy)]
enum FullEngineBump {
    None,
    Delta {
        mode: DeltaSeedMode,
        eps: f64,
    },
    AssetClassDelta {
        class_idx: usize,
        eps: f64,
    },
    Rho {
        mode: RateRhoMode,
        dh: f64,
    },
    Fee {
        target: FeeSensitivityTarget,
        dh: f64,
    },
    Mortality {
        rel_dh: f64,
    },
    Lapse {
        rel_dh: f64,
    },
    Vega {
        target: VegaVolTarget,
        dh: f64,
    },
}

fn full_engine_effective_subaccounts(
    spec: &DeferredAnnuitySpec,
    da_state: &actuarial_math::policy_month::deferred_annuity::DeferredAnnuityState,
    alloc: &HashMap<AssetClass, f64>,
) -> [f64; 7] {
    let mut out = [0.0_f64; 7];
    let subs = da_state.subaccounts();
    if !subs.is_empty()
        && let Crediting::SeparateAccount { options, .. } = &spec.crediting
    {
        for (&bal, opt) in subs.iter().zip(options.iter()) {
            out[opt.class.index()] += bal;
        }
        return out;
    }
    for ac in AssetClass::ALL {
        // allow-silent-default: unallocated asset classes in sparse allocation map have 0% weight.
        out[ac.index()] = da_state.account_value * alloc.get(&ac).copied().unwrap_or(0.0);
    }
    out
}

fn summarize_gpvad_stats(pvs: &[f64]) -> (f64, f64, f64, bool, bool) {
    let n = pvs.len();
    if n == 0 {
        return (0.0, 0.0, 0.0, false, false);
    }
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| pvs[a].total_cmp(&pvs[b]).then_with(|| a.cmp(&b)));
    let avg = |idxs: &[usize]| idxs.iter().map(|&i| pvs[i]).sum::<f64>() / idxs.len() as f64;
    let cte = |level: f64| {
        let tail = (((1.0 - level) * n as f64).ceil() as usize).clamp(1, n);
        let cut = n - tail;
        let tie = cut > 0 && {
            let cut_v = pvs[order[cut]];
            let below_v = pvs[order[cut - 1]];
            (cut_v - below_v).abs() <= 1e-12 * cut_v.abs().max(1.0)
        };
        (avg(&order[cut..]), tie)
    };
    let (c70, t70) = cte(0.70);
    let (c95, t95) = cte(0.95);
    (avg(&order), c70, c95, t70, t95)
}

#[expect(clippy::type_complexity)]
fn eval_va_full_engine_gpvads(
    batch: &[(
        &PolicyStateEntry,
        &InnerLoopValuation<'_>,
        &DeferredAnnuitySpec,
        &HashMap<AssetClass, f64>,
        u32,
    )],
    cached: &CachedVaScenarioBatch,
    bump: FullEngineBump,
) -> Result<Vec<f64>, String> {
    let num_scenarios = cached.num_scenarios;
    let max_t = cached.max_inner_months as usize;
    let disc_stride = max_t + 1;
    let max_horizon = batch
        .iter()
        .map(|&(_, _, _, _, h)| h as usize)
        .max()
        .unwrap_or(0);
    let active_months = max_horizon.min(max_t);
    if active_months == 0 || num_scenarios == 0 {
        return Ok(vec![0.0; num_scenarios]);
    }

    let bumped_returns: Option<Vec<[f64; 8]>> = match bump {
        FullEngineBump::Rho {
            mode: RateRhoMode::RiskNeutralGbmDrift,
            dh,
        } => {
            let mut out = cached.rn_returns.clone();
            for n in 0..num_scenarios {
                for t in 0..active_months {
                    let idx = n * max_t + t;
                    let Some(&rf) = cached.rn_rf.get(idx) else {
                        return Err(format!(
                            "FullEngine VA bump missing risk-free rate at scenario {n} month {t}"
                        ));
                    };
                    if rf <= VA_RF_CLAMP_MIN || rf >= VA_RF_CLAMP_MAX {
                        continue;
                    }
                    let raw = &cached.rn_returns[idx];
                    let inv_12_rf = 1.0 / (12.0 * (1.0 + rf));
                    let d_eq = (1.0 + raw[AssetClass::Equity.index()]) / 12.0;
                    let d_fi = (1.0 + raw[AssetClass::FixedIncome.index()]) * inv_12_rf;
                    let d_rho = [
                        d_eq,
                        d_fi,
                        0.6 * d_eq + 0.4 * d_fi,
                        (1.0 + raw[AssetClass::InternationalEquity.index()]) / 12.0,
                        (1.0 + raw[AssetClass::RealEstate.index()]) / 12.0,
                        (1.0 + raw[AssetClass::MoneyMarket.index()]) * inv_12_rf,
                        (1.0 + raw[AssetClass::Alternatives.index()]) / 12.0,
                        0.0,
                    ];
                    for c in 0..7 {
                        out[idx][c] += dh * d_rho[c];
                    }
                }
            }
            Some(out)
        }
        FullEngineBump::Vega { target, dh } => {
            let tangents = compute_va_vega_return_tangents(
                &cached.rn_returns,
                &cached.rn_rf,
                num_scenarios,
                max_t,
                target,
                &cached.gbm_vol_meta,
            )?;
            let mut out = cached.rn_returns.clone();
            for n in 0..num_scenarios {
                for t in 0..active_months {
                    let idx = n * max_t + t;
                    for c in 0..7 {
                        out[idx][c] += dh * tangents[idx][c];
                    }
                }
            }
            Some(out)
        }
        _ => None,
    };
    let returns_ref = bumped_returns.as_deref().unwrap_or(&cached.rn_returns);
    let mut block_cf = vec![0.0_f64; num_scenarios * active_months];

    for &(entry, valuation, base_spec, default_alloc, pol_horizon) in batch {
        let horizon = (pol_horizon as usize).min(active_months);
        if horizon == 0 {
            continue;
        }
        let ContractState::DeferredAnnuity {
            state: ref base_da_state,
        } = entry.contract
        else {
            continue;
        };
        let allocation = entry
            .vul_returns
            .as_ref()
            .map(|r| r.allocations())
            .unwrap_or(default_alloc);

        let mut spec_owned = base_spec.clone();
        if let FullEngineBump::Fee { target, dh } = bump {
            if matches!(
                target,
                FeeSensitivityTarget::AllFees | FeeSensitivityTarget::ContractMeAdmin
            ) {
                spec_owned.me_rate += dh;
            }
            if matches!(
                target,
                FeeSensitivityTarget::AllFees | FeeSensitivityTarget::RiderFees
            ) {
                if let Some(ref mut r) = spec_owned.gmdb
                    && r.fee_rate > 0.0
                {
                    r.fee_rate += dh;
                }
                if let Some(ref mut r) = spec_owned.glwb
                    && r.fee_rate > 0.0
                {
                    r.fee_rate += dh;
                }
                if let Some(ref mut r) = spec_owned.gmab
                    && r.fee_rate > 0.0
                {
                    r.fee_rate += dh;
                }
                if let Some(ref mut r) = spec_owned.gmmb
                    && r.fee_rate > 0.0
                {
                    r.fee_rate += dh;
                }
                if let Some(ref mut r) = spec_owned.gmib
                    && r.fee_rate > 0.0
                {
                    r.fee_rate += dh;
                }
            }
        }

        let mut da_opening = base_da_state.clone();
        match bump {
            FullEngineBump::Delta { mode, eps } => {
                if let CreditState::SeparateAccount {
                    ref mut subaccounts,
                } = da_opening.credit
                    && !subaccounts.is_empty()
                    && let Crediting::SeparateAccount { options, .. } = &spec_owned.crediting
                {
                    for (bal, opt) in subaccounts.iter_mut().zip(options.iter()) {
                        *bal *= 1.0 + eps * mode.class_weight(opt.class.index());
                    }
                    da_opening.account_value = subaccounts.iter().sum();
                } else {
                    let w_eff: f64 = AssetClass::ALL
                        .iter()
                        .map(|&ac| {
                            // allow-silent-default: unallocated asset classes in sparse allocation map have 0% weight.
                            allocation.get(&ac).copied().unwrap_or(0.0)
                                * mode.class_weight(ac.index())
                        })
                        .sum();
                    da_opening.account_value *= 1.0 + eps * w_eff;
                }
            }
            FullEngineBump::AssetClassDelta { class_idx, eps } => {
                if let CreditState::SeparateAccount {
                    ref mut subaccounts,
                } = da_opening.credit
                    && !subaccounts.is_empty()
                    && let Crediting::SeparateAccount { options, .. } = &spec_owned.crediting
                {
                    for (bal, opt) in subaccounts.iter_mut().zip(options.iter()) {
                        if opt.class.index() == class_idx {
                            *bal *= 1.0 + eps;
                        }
                    }
                    da_opening.account_value = subaccounts.iter().sum();
                } else {
                    // allow-silent-default: unallocated asset classes in sparse allocation map have 0% weight.
                    let w_c = allocation
                        .get(&AssetClass::ALL[class_idx])
                        .copied()
                        .unwrap_or(0.0);
                    da_opening.account_value *= 1.0 + eps * w_c;
                }
            }
            _ => {}
        }

        let mort_owned = match bump {
            FullEngineBump::Mortality { rel_dh } => Some(
                valuation
                    .assumptions
                    .mortality
                    .with_overall_factor(1.0 + rel_dh),
            ),
            _ => None,
        };
        let mort_ref = mort_owned
            .as_ref()
            .unwrap_or(valuation.assumptions.mortality);
        let lapse_owned = match bump {
            FullEngineBump::Lapse { rel_dh } => valuation
                .assumptions
                .lapse
                .map(|l| l.with_overall_factor(1.0 + rel_dh)),
            _ => None,
        };
        let lapse_ref = lapse_owned.as_ref().or(valuation.assumptions.lapse);
        let val_disc_rate = match bump {
            FullEngineBump::Rho { dh, .. } => valuation.assumptions.discount_rate + dh,
            _ => valuation.assumptions.discount_rate,
        };
        let proj_assump = ProjectionAssumptions {
            mortality: mort_ref,
            underwriting: valuation.assumptions.underwriting,
            lapse: lapse_ref,
            discount_rate: val_disc_rate,
            max_years: None,
        };
        let prem_terms = PremiumTerms {
            annual: entry.overrides.annual_premium,
            mode: 1,
        };
        let init_clock = PolicyClock {
            policy_month: entry.state.policy_month,
            attained_age_months: entry.state.attained_age_months,
            issue_year: entry.state.issue_year,
        };

        for n in 0..num_scenarios {
            let slice = &returns_ref[n * max_t..n * max_t + horizon];
            let vul_ret =
                vul_return_assumption_from_va_slice(allocation, slice, entry.state.policy_month);
            let family = DeferredAnnuityFamily {
                spec: &spec_owned,
                crediting: CreditingTerms::SeparateAccount {
                    allocation,
                    returns: &vul_ret,
                },
                withdrawal_utilization: valuation.assumptions.withdrawal_utilization,
                annuitization_mortality: Some(mort_ref),
                annuitization_underwriting: valuation.assumptions.underwriting,
                valuation_discount_rate: val_disc_rate,
            };
            let mut st = PolicyMonthState {
                inforce: entry.state.inforce,
                clock: init_clock,
                rates: Default::default(),
                contract: da_opening.clone(),
            };
            for t in 0..horizon {
                let cur_pm = st.clock.policy_month;
                let Some(step) = step_month(&family, &mut st, &proj_assump, prem_terms, &0.0)
                    .map_err(|e| {
                        format!(
                            "FullEngine VA bump step_month failed for '{}': {e}",
                            entry.policy_id
                        )
                    })?
                else {
                    break;
                };
                let av = step.contract.eom_account_value;
                let deaths = step.bom_inforce * step.mortality_rate;
                let lapses = (step.bom_inforce - deaths) * step.lapse_rate;
                let db_excess = (step.death_benefit - av).max(0.0);
                let mat_excess_total = if step.maturity_benefit > 0.0 {
                    (step.maturity_benefit - step.eom_inforce * av).max(0.0)
                } else {
                    0.0
                };
                let guarantee_claims = deaths * db_excess
                    + step.contract.glwb_payment
                    + step.contract.gmab_topup
                    + mat_excess_total
                    + step.contract.gmib_payment;
                let rider_fees = step.contract.gmdb_fee
                    + step.contract.glwb_fee
                    + step.contract.gmab_fee
                    + step.contract.gmmb_fee
                    + step.contract.gmib_fee;
                let total_fees = step.contract.contract_charges
                    + rider_fees
                    + step.contract.withdrawal_surrender_charge
                    + step.contract.surrender_charge_income;
                let mat_count = if step.maturity_benefit > 0.0 {
                    step.eom_inforce
                } else {
                    0.0
                };
                let company_exp = evaluate_va_full_engine_expenses(
                    valuation,
                    cur_pm,
                    (t + 1) as u32,
                    step.bom_inforce,
                    step.contract.bom_account_value,
                    step.premium,
                    deaths,
                    lapses,
                    mat_count,
                    step.death_benefit,
                );
                let company_comm = evaluate_full_engine_commissions(
                    valuation,
                    cur_pm,
                    step.bom_inforce,
                    step.premium,
                    entry.overrides.annual_premium,
                )
                .map_err(|e| format!("FullEngine VA bump commission failed: {e}"))?;
                block_cf[n * active_months + t] +=
                    guarantee_claims + company_exp + company_comm - total_fees;
            }
        }
    }

    let rho_dh = match bump {
        FullEngineBump::Rho { dh, .. } => dh,
        _ => 0.0,
    };
    let mut scenario_gpvads = Vec::with_capacity(num_scenarios);
    for n in 0..num_scenarios {
        let d_off = n * disc_stride;
        let inv_d0 = 1.0 / cached.rn_disc[d_off];
        let mut cum_pv = 0.0_f64;
        let mut max_def = 0.0_f64;
        for t in 0..active_months {
            let mut disc = cached.rn_disc[d_off + t + 1] * inv_d0;
            if rho_dh != 0.0 {
                disc *= actuarial_math::common::det_math::exp(-rho_dh * ((t + 1) as f64) / 12.0);
            }
            cum_pv += block_cf[n * active_months + t] * disc;
            if cum_pv > max_def {
                max_def = cum_pv;
            }
        }
        scenario_gpvads.push(max_def);
    }
    Ok(scenario_gpvads)
}

/// Compute single-pass AD Key-Rate Durations (`VaBlockGreeks.krd_profile`) for
/// one VA block using [`super::duration::va_cash_flows_key_rate_durations_ad`]
/// when `va_greeks.compute_krd == true` and `econ.yield_curve` is present.
#[expect(clippy::too_many_arguments)]
fn compute_va_block_krd_profile(
    policies: &[VaPolicyF64],
    openings: &[VaPathStateF64],
    cached: &CachedVaScenarioBatch,
    mortality_table: &[f64],
    lapse_table: &[f64],
    econ: &MonthlyEconomicData,
    cte_level: f64,
    collector: &DiagnosticCollector,
    block_id: &str,
    alm_month: u32,
) -> (f64, Vec<(u32, f64)>) {
    let Some(yc) = econ.yield_curve.as_ref() else {
        return (0.0, Vec::new());
    };
    let max_t = cached.max_inner_months as usize;
    let stride = VA_TABLE_STRIDE_YEARS as usize;
    let scenario_cfs: Vec<Vec<f64>> = (0..cached.num_scenarios)
        .into_par_iter()
        .map(|n| {
            let mut cfs = vec![0.0_f64; max_t];
            let ret_slice = &cached.rn_returns[n * max_t..(n + 1) * max_t];
            for (p, open) in policies.iter().zip(openings.iter()) {
                let horizon = (p.horizon_months() as usize).min(max_t);
                let mort_base = p.mort_cell_idx() * stride;
                let lapse_base = p.lapse_cell_idx() * stride;
                let mut st = *open;
                for (t, r) in ret_slice.iter().enumerate().take(horizon) {
                    if st.inforce <= actuarial_math::policy_month::conventions::INFORCE_FLOOR {
                        break;
                    }
                    let yr = ((st.policy_month.saturating_sub(1)) / 12) as usize;
                    let q_m = mortality_table[mort_base + yr.min(stride - 1)];
                    let w_m = lapse_table[lapse_base + yr.min(stride - 1)];
                    let out = step_va_month_f64(&mut st, p, r, q_m, w_m);
                    cfs[t] += out.guarantee_claims + out.expenses - out.total_fees;
                }
            }
            cfs
        })
        .collect();
    match super::duration::va_cash_flows_key_rate_durations_ad(
        &scenario_cfs,
        yc.tenors(),
        2,
        VaValuationMetric::Ag43Gpvad,
        cte_level,
    ) {
        Ok(Some((agg_pv, krds))) => (agg_pv, krds),
        Ok(None) => (0.0, Vec::new()),
        Err(e) => {
            collector.record(Diagnostic {
                severity: Severity::Warning,
                category: DiagnosticCategory::ReserveCalculationFailed,
                context: DiagnosticContext::alm(block_id, alm_month),
                message: format!("VA AD KRD bootstrap failed: {e}"),
            });
            (0.0, Vec::new())
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn finalize_va_group_reserve_from_pvs(
    block_id: &str,
    alm_month: u32,
    basis_name: &str,
    entries: &[(usize, &PolicyStateEntry, usize)],
    scenario_pvs: &[f64],
    used_gpu: bool,
    elapsed_ms: f64,
    cte_level: f64,
    fallback_disc: f64,
    num_scenarios: usize,
    factor_source: VaInnerFactorSource,
    batched_blocks: Option<usize>,
) -> FinalizedVaGroupReserve {
    // allow-silent-default: compute_cte returns Err only on empty scenario_pvs; reserve floors at CSV/0.
    let gpvad_cte = compute_cte(scenario_pvs, cte_level)
        .map(|r| r.reserve)
        .unwrap_or(0.0);
    let av_total: f64 = entries
        .iter()
        .map(|&(_, e, _)| e.state.account_value * e.state.inforce)
        .sum();
    let csv_total: f64 = entries
        .iter()
        .map(|&(_, e, _)| e.state.surrender_value * e.state.inforce)
        .sum();
    let total_ag43_reserve = (av_total + gpvad_cte).max(csv_total).max(0.0);

    let (carry_seeds, dispatched_ids) = build_va_carry_seeds(
        entries,
        basis_name,
        total_ag43_reserve,
        av_total,
        fallback_disc,
    );
    let provenance = build_va_reserve_provenance(
        cte_level,
        num_scenarios,
        av_total,
        used_gpu,
        ReserveModelTier::SimplifiedKernel,
    );

    tracing::info!(
        block = %block_id,
        month = alm_month,
        basis = %basis_name,
        policies = entries.len(),
        scenarios = num_scenarios,
        cte_level,
        av_total,
        gpvad_cte,
        total_reserve = total_ag43_reserve,
        used_gpu,
        elapsed_ms,
        batched_blocks = batched_blocks.unwrap_or(1),
        factor_source = factor_source.as_str(),
        "VA AG 43 / VM-21 stochastic reserves computed"
    );

    FinalizedVaGroupReserve {
        total_ag43_reserve,
        provenance,
        carry_seeds,
        dispatched_ids,
        used_gpu,
    }
}

impl AlmOrchestrator {
    /// Compute stochastic AG 43 / VM-21 inner-loop reserves for Variable Annuity
    /// policies on `ReserveModelTier::FullEngine` by stepping every policy directly
    /// through `actuarial_math::policy_month::step_month` with `DeferredAnnuityFamily`
    /// (B4) — never bypassing the tier into the simplified GPU/IR kernel.
    ///
    /// Evaluates true block-level aggregate GPVAD (`max_t sum_i PV_{i,t}`),
    /// includes full `ResolvedExpenses` company expenses (B5), and leaves
    /// `outcome.gpu_bases` empty so `ReserveMovement.model_tier` is truthfully
    /// tagged `ReserveModelTier::FullEngine`.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn compute_va_full_engine_stochastic_reserves<'a>(
        &self,
        policies: &[PolicyStateEntry],
        alm_month: u32,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        block_id: &str,
        reserve_ctx: &ReserveComputeContext<'_>,
        already_dispatched: &HashSet<String>,
        collector: &DiagnosticCollector,
        pre_reserves: &mut HashMap<String, f64>,
    ) -> StochasticDispatchOutcome {
        let mut outcome = StochasticDispatchOutcome::default();

        // 1. Collect firing in-force VA policies with stochastic configs not yet dispatched.
        //    Inspect ALL firing stochastic policies (without skipping `already_dispatched`
        //    first) so mixed-family detection under `CteAggregationGrouping::Block` is
        //    invariant to dispatch order (F3).
        let mut eligible: Vec<(usize, &PolicyStateEntry)> = Vec::new();
        let mut has_other_stochastic = false;
        for (idx, e) in policies.iter().enumerate() {
            if !e.state.is_inforce() {
                continue;
            }
            let Some(cfg) = inner_loop_configs.get(&e.product_key) else {
                continue;
            };
            if cfg.stochastic.is_none()
                || !cfg
                    .frequency
                    .should_fire_for(alm_month, e.state.policy_month)
            {
                continue;
            }
            let is_va = self
                .products
                .get(&e.product_key)
                .and_then(|p| p.as_deferred_annuity())
                .is_some_and(|a| a.template.as_variable().is_some());
            if !is_va {
                has_other_stochastic = true;
                continue;
            }
            if already_dispatched.contains(&e.policy_id) {
                continue;
            }
            if matches!(e.contract, ContractState::DeferredAnnuity { .. }) {
                eligible.push((idx, e));
            }
        }
        if eligible.is_empty() {
            return outcome;
        }
        if has_other_stochastic && self.cte_aggregation_grouping == CteAggregationGrouping::Block {
            collector.record(Diagnostic {
                severity: Severity::Warning,
                category: DiagnosticCategory::KernelFallback,
                context: DiagnosticContext::alm(block_id, alm_month),
                message: format!(
                    "block '{}' mixes VA and non-VA stochastic policies under cte_aggregation_grouping=block; \
                     FullEngine sums cross-engine family CTEs separately (set cte_aggregation_grouping=product_family to make this election explicit)",
                    block_id
                ),
            });
        }

        let subgroups = partition_by_cte_grouping(eligible, self.cte_aggregation_grouping);
        let multi_subgroup = subgroups.len() > 1;
        for subgroup in subgroups {
            let eligible = subgroup;
            let subgroup_key = multi_subgroup
                .then(|| eligible.first().map(|&(_, e)| e.product_key.as_str()))
                .flatten();

            // 2. Collect distinct valuation basis names across eligible VA policies.
            let basis_names = collect_subgroup_basis_names(&eligible, inner_loop_configs);
            if basis_names.is_empty() {
                continue;
            }

            // 3. Value each basis through `DeferredAnnuityFamily` + `step_month`,
            //    partitioning into homogeneous stochastic-config cohorts (#496 / H4)
            //    so heterogeneous policies in the same block each use their own
            //    `StochasticInnerConfig` and valuation settings rather than silently
            //    inheriting the first policy's config.
            struct VaFullEngineCohort<'e, 'c, 'a> {
                stoch: &'c StochasticInnerConfig,
                valuation: &'c InnerLoopValuation<'a>,
                fallback_disc: f64,
                entries: Vec<(usize, &'e PolicyStateEntry, usize)>,
            }
            let mut spec_cache: HashMap<
                &str,
                (
                    &actuarial_math::annuity::DeferredAnnuitySpec,
                    &HashMap<AssetClass, f64>,
                ),
            > = HashMap::new();
            let mut basis_cohorts: Vec<(&String, Option<usize>, VaFullEngineCohort<'_, '_, '_>)> =
                Vec::new();
            for basis_name in &basis_names {
                let mut cohorts: Vec<VaFullEngineCohort<'_, '_, '_>> = Vec::new();
                let mut mismatch_reason: Option<&'static str> = None;
                for &(pol_idx, entry) in &eligible {
                    let Some(cfg) = inner_loop_configs.get(&entry.product_key) else {
                        continue;
                    };
                    let Some((basis_idx, valuation)) = cfg
                        .valuations
                        .iter()
                        .enumerate()
                        .find(|(_, v)| v.basis_name == *basis_name)
                    else {
                        continue;
                    };
                    if !matches!(entry.contract, ContractState::DeferredAnnuity { .. }) {
                        continue;
                    }
                    let pkey_str = entry.product_key.as_str();
                    if !spec_cache.contains_key(pkey_str) {
                        let Some(annuity) = self
                            .products
                            .get(pkey_str)
                            .and_then(|p| p.as_deferred_annuity())
                        else {
                            continue;
                        };
                        let Some(va_tpl) = annuity.template.as_variable() else {
                            continue;
                        };
                        spec_cache.insert(pkey_str, (annuity.spec(), &va_tpl.default_allocation));
                    }
                    let cur_stoch = cfg.stochastic.as_ref().expect("verified stochastic");
                    if let Some(cohort) = cohorts.iter_mut().find(|c| {
                        super::inner_loop::stochastic_batch_params_mismatch(
                            c.stoch,
                            c.valuation,
                            cur_stoch,
                            valuation,
                            false,
                        )
                        .is_none()
                    }) {
                        cohort.entries.push((pol_idx, entry, basis_idx));
                    } else {
                        if let Some(first) = cohorts.first()
                            && mismatch_reason.is_none()
                        {
                            mismatch_reason = super::inner_loop::stochastic_batch_params_mismatch(
                                first.stoch,
                                first.valuation,
                                cur_stoch,
                                valuation,
                                false,
                            );
                        }
                        cohorts.push(VaFullEngineCohort {
                            stoch: cur_stoch,
                            valuation,
                            fallback_disc: valuation.assumptions.discount_rate,
                            entries: vec![(pol_idx, entry, basis_idx)],
                        });
                    }
                }
                if cohorts.len() > 1 {
                    let reason = mismatch_reason.unwrap_or("incompatible stochastic settings");
                    collector.record(Diagnostic {
                        severity: Severity::Warning,
                        category: DiagnosticCategory::KernelFallback,
                        context: DiagnosticContext::alm(block_id, alm_month),
                        message: format!(
                            "FullEngine VA block '{block_id}' basis '{basis_name}' has heterogeneous \
                             stochastic settings ({reason}); partitioning into {} homogeneous cohorts \
                             and summing cohort CTEs (va_full_engine_heterogeneous_cohorts)",
                            cohorts.len()
                        ),
                    });
                }
                let multi_cohort = cohorts.len() > 1;
                for (ci, cohort) in cohorts.into_iter().enumerate() {
                    basis_cohorts.push((basis_name, multi_cohort.then_some(ci), cohort));
                }
            }

            for (basis_name, cohort_idx, cohort) in basis_cohorts {
                let stoch = cohort.stoch;
                let fallback_disc = cohort.fallback_disc;
                let mut batch_entries: Vec<(usize, &PolicyStateEntry, usize)> =
                    Vec::with_capacity(cohort.entries.len());
                let mut truncated_count: usize = 0;
                let mut max_needed_months: u32 = 0;
                let mut max_horizon: u32 = 0;
                let mut policy_horizons: Vec<u32> = Vec::with_capacity(cohort.entries.len());

                let mut mort_failed = false;
                for &(pol_idx, entry, basis_idx) in &cohort.entries {
                    let cfg = &inner_loop_configs[&entry.product_key];
                    let valuation = &cfg.valuations[basis_idx];
                    let ContractState::DeferredAnnuity {
                        state: ref da_state,
                    } = entry.contract
                    else {
                        continue;
                    };
                    let pkey_str = entry.product_key.as_str();
                    let (spec, _) = spec_cache[pkey_str];
                    let inner_horizon_months = effective_va_inner_horizon(stoch);
                    let (horizon, truncated_needed) = compute_va_policy_horizon(
                        spec,
                        da_state,
                        entry.state.policy_month,
                        entry.state.attained_age_months,
                        inner_horizon_months,
                    );
                    // B6: validate mortality table coverage across the policy's active
                    // inner horizon so FullEngine also refuses silent zero mortality.
                    let start_yr = entry.state.policy_month.saturating_sub(1) / 12 + 1;
                    let end_yr = va_policy_end_year(entry.state.policy_month, horizon);
                    let mut missing_mort_yr: Option<u32> = None;
                    for yr in start_yr..=end_yr {
                        let cal_yr = entry.state.issue_year.map(|iy| iy + yr - 1);
                        if get_effective_mortality_rate(
                            valuation.assumptions.mortality,
                            valuation.assumptions.underwriting,
                            spec.issue_age,
                            yr,
                            cal_yr,
                        )
                        .is_none()
                        {
                            missing_mort_yr = Some(yr);
                            break;
                        }
                    }
                    if let Some(missing_yr) = missing_mort_yr {
                        let msg = format!(
                            "FullEngine VA mortality lookup missing for policy '{}' (product '{}', \
                             issue_age={}, policy_year={}) within active horizon ({horizon}m) \
                             (va_mortality_lookup_missing)",
                            entry.policy_id, pkey_str, spec.issue_age, missing_yr
                        );
                        collector.record(Diagnostic {
                            severity: Severity::Error,
                            category: DiagnosticCategory::ReserveCalculationFailed,
                            context: DiagnosticContext::alm(block_id, alm_month)
                                .with_affected_policies(
                                    cohort.entries.iter().map(|&(_, e, _)| e.policy_id.as_str()),
                                ),
                            message: msg,
                        });
                        for &(_, e, _) in &cohort.entries {
                            outcome.failed_ids.insert(e.policy_id.clone());
                        }
                        mort_failed = true;
                        break;
                    }
                    if let Some(needed) = truncated_needed {
                        truncated_count += 1;
                        max_needed_months = max_needed_months.max(needed);
                    }
                    max_horizon = max_horizon.max(horizon);
                    policy_horizons.push(horizon);
                    batch_entries.push((pol_idx, entry, basis_idx));
                }

                if mort_failed || batch_entries.is_empty() || max_horizon == 0 {
                    continue;
                }
                record_va_horizon_truncation_diagnostic(
                    collector,
                    block_id,
                    basis_name,
                    alm_month,
                    effective_va_inner_horizon(stoch),
                    truncated_count,
                    max_needed_months,
                );

                let (cached_scenarios, factor_source) = match self.resolve_va_inner_scenarios(
                    stoch,
                    alm_month,
                    reserve_ctx.econ.factor_values,
                    reserve_ctx.econ.risk_free_rate,
                    fallback_disc,
                    false,
                ) {
                    Ok(pair) => pair,
                    Err(e) => {
                        let msg = format!(
                            "FullEngine VA inner scenario generation failed for block '{block_id}' \
                             basis '{basis_name}' ({e}) (va_inner_scenario_generation_failed)"
                        );
                        tracing::warn!(
                            block = %block_id,
                            month = alm_month,
                            basis = %basis_name,
                            error = %e,
                            "{msg}"
                        );
                        collector.record(Diagnostic {
                            severity: Severity::Error,
                            category: DiagnosticCategory::ReserveCalculationFailed,
                            context: DiagnosticContext::alm(block_id, alm_month)
                                .with_affected_policies(
                                    batch_entries.iter().map(|&(_, e, _)| e.policy_id.as_str()),
                                ),
                            message: msg,
                        });
                        for &(_, e, _) in &batch_entries {
                            outcome.failed_ids.insert(e.policy_id.clone());
                        }
                        continue;
                    }
                };
                record_va_factor_source_diagnostic(
                    collector,
                    block_id,
                    alm_month,
                    factor_source,
                    reserve_ctx.econ.risk_free_rate,
                );

                let num_scenarios = cached_scenarios.num_scenarios;
                let max_t = cached_scenarios.max_inner_months as usize;
                let disc_stride = max_t + 1;
                let active_months = (max_horizon as usize).min(max_t);
                let mut failed_reason: Option<String> = None;

                // Block-level aggregate net cash flows per `(scenario, month)` for true
                // aggregate GPVAD: `max_{t} sum_i PV_{i,t}` (B5).
                let mut block_cf = vec![0.0_f64; num_scenarios * active_months];

                for (pos, &(_pol_idx, entry, basis_idx)) in batch_entries.iter().enumerate() {
                    let horizon = (policy_horizons[pos] as usize).min(active_months);
                    if horizon == 0 {
                        continue;
                    }
                    let cfg = &inner_loop_configs[&entry.product_key];
                    let valuation = &cfg.valuations[basis_idx];
                    let (spec, default_allocation) = spec_cache[entry.product_key.as_str()];
                    let ContractState::DeferredAnnuity {
                        state: ref da_state,
                    } = entry.contract
                    else {
                        continue;
                    };
                    let allocation = entry
                        .vul_returns
                        .as_ref()
                        .map(|r| r.allocations())
                        .unwrap_or(default_allocation);
                    let proj_assump = ProjectionAssumptions {
                        mortality: valuation.assumptions.mortality,
                        underwriting: valuation.assumptions.underwriting,
                        lapse: valuation.assumptions.lapse,
                        discount_rate: valuation.assumptions.discount_rate,
                        max_years: None,
                    };
                    let prem_terms = PremiumTerms {
                        annual: entry.overrides.annual_premium,
                        mode: 1,
                    };
                    let init_clock = PolicyClock {
                        policy_month: entry.state.policy_month,
                        attained_age_months: entry.state.attained_age_months,
                        issue_year: entry.state.issue_year,
                    };

                    for n in 0..num_scenarios {
                        let slice = &cached_scenarios.rn_returns[n * max_t..n * max_t + horizon];
                        let vul_ret = vul_return_assumption_from_va_slice(
                            allocation,
                            slice,
                            entry.state.policy_month,
                        );
                        let family = DeferredAnnuityFamily {
                            spec,
                            crediting: CreditingTerms::SeparateAccount {
                                allocation,
                                returns: &vul_ret,
                            },
                            withdrawal_utilization: valuation.assumptions.withdrawal_utilization,
                            annuitization_mortality: Some(valuation.assumptions.mortality),
                            annuitization_underwriting: valuation.assumptions.underwriting,
                            valuation_discount_rate: valuation.assumptions.discount_rate,
                        };
                        let mut st = PolicyMonthState {
                            inforce: entry.state.inforce,
                            clock: init_clock,
                            rates: Default::default(),
                            contract: da_state.clone(),
                        };
                        for t in 0..horizon {
                            let cur_pm = st.clock.policy_month;
                            let step_opt = match step_month(
                                &family,
                                &mut st,
                                &proj_assump,
                                prem_terms,
                                &0.0,
                            ) {
                                Ok(s) => s,
                                Err(e) => {
                                    failed_reason = Some(format!(
                                        "FullEngine VA step_month failed for policy '{}' at month {cur_pm}: {e} (va_mortality_lookup_missing)",
                                        entry.policy_id
                                    ));
                                    break;
                                }
                            };
                            let Some(step) = step_opt else {
                                break;
                            };
                            let av = step.contract.eom_account_value;
                            let deaths = step.bom_inforce * step.mortality_rate;
                            let lapses = (step.bom_inforce - deaths) * step.lapse_rate;
                            let db_excess = (step.death_benefit - av).max(0.0);
                            let mat_excess_total = if step.maturity_benefit > 0.0 {
                                (step.maturity_benefit - step.eom_inforce * av).max(0.0)
                            } else {
                                0.0
                            };
                            let guarantee_claims = deaths * db_excess
                                + step.contract.glwb_payment
                                + step.contract.gmab_topup
                                + mat_excess_total
                                + step.contract.gmib_payment;
                            let rider_fees = step.contract.gmdb_fee
                                + step.contract.glwb_fee
                                + step.contract.gmab_fee
                                + step.contract.gmmb_fee
                                + step.contract.gmib_fee;
                            let surrender_charge_total = step.contract.surrender_charge_income;
                            let total_fees = step.contract.contract_charges
                                + rider_fees
                                + step.contract.withdrawal_surrender_charge
                                + surrender_charge_total;
                            let mat_count = if step.maturity_benefit > 0.0 {
                                step.eom_inforce
                            } else {
                                0.0
                            };
                            let company_exp = evaluate_va_full_engine_expenses(
                                valuation,
                                cur_pm,
                                (t + 1) as u32,
                                step.bom_inforce,
                                step.contract.bom_account_value,
                                step.premium,
                                deaths,
                                lapses,
                                mat_count,
                                step.death_benefit,
                            );
                            let company_comm = match evaluate_full_engine_commissions(
                                valuation,
                                cur_pm,
                                step.bom_inforce,
                                step.premium,
                                entry.overrides.annual_premium,
                            ) {
                                Ok(c) => c,
                                Err(e) => {
                                    failed_reason = Some(format!(
                                        "FullEngine VA commission evaluation failed for policy '{}' at month {cur_pm}: {e}",
                                        entry.policy_id
                                    ));
                                    break;
                                }
                            };
                            block_cf[n * active_months + t] +=
                                guarantee_claims + company_exp + company_comm - total_fees;
                        }
                        if failed_reason.is_some() {
                            break;
                        }
                    }
                    if failed_reason.is_some() {
                        break;
                    }
                }

                if let Some(reason) = failed_reason {
                    collector.record(Diagnostic {
                        severity: Severity::Error,
                        category: DiagnosticCategory::ReserveCalculationFailed,
                        context: DiagnosticContext::alm(block_id, alm_month)
                            .with_affected_policies(
                                batch_entries.iter().map(|&(_, e, _)| e.policy_id.as_str()),
                            ),
                        message: reason,
                    });
                    for &(_, e, _) in &batch_entries {
                        outcome.failed_ids.insert(e.policy_id.clone());
                    }
                    continue;
                }

                // Aggregate block-level GPVAD per inner scenario: `max_{t >= 0} sum_{u=0..=t} cf[u] * disc[u+1]`.
                let mut scenario_gpvads = Vec::with_capacity(num_scenarios);
                for n in 0..num_scenarios {
                    let d_off = n * disc_stride;
                    let inv_d0 = 1.0 / cached_scenarios.rn_disc[d_off];
                    let mut cum_pv = 0.0_f64;
                    let mut max_def = 0.0_f64;
                    for t in 0..active_months {
                        let disc = cached_scenarios.rn_disc[d_off + t + 1] * inv_d0;
                        cum_pv += block_cf[n * active_months + t] * disc;
                        if cum_pv > max_def {
                            max_def = cum_pv;
                        }
                    }
                    scenario_gpvads.push(max_def);
                }

                let gpvad_cte = compute_cte(&scenario_gpvads, stoch.cte_level)
                    .map(|r| r.reserve)
                    .unwrap_or(0.0);
                let av_total: f64 = batch_entries
                    .iter()
                    .map(|&(_, e, _)| e.state.account_value * e.state.inforce)
                    .sum();
                let csv_total: f64 = batch_entries
                    .iter()
                    .map(|&(_, e, _)| e.state.surrender_value * e.state.inforce)
                    .sum();
                let total_ag43_reserve = (av_total + gpvad_cte).max(csv_total).max(0.0);

                let (carry_seeds, dispatched_ids) = build_va_carry_seeds(
                    &batch_entries,
                    basis_name,
                    total_ag43_reserve,
                    av_total,
                    fallback_disc,
                );
                *pre_reserves.entry(basis_name.clone()).or_insert(0.0) += total_ag43_reserve;
                outcome.carry_seeds.extend(carry_seeds);
                outcome.dispatched_ids.extend(dispatched_ids);
                let entry = (
                    stochastic_provenance_key(
                        block_id,
                        alm_month,
                        subgroup_key,
                        basis_name,
                        cohort_idx,
                        "va",
                    ),
                    build_va_reserve_provenance(
                        stoch.cte_level,
                        num_scenarios,
                        av_total,
                        false,
                        ReserveModelTier::FullEngine,
                    ),
                );
                self.record_provenance_entries([entry], collector, block_id, alm_month);

                tracing::info!(
                    block = %block_id,
                    month = alm_month,
                    basis = %basis_name,
                    policies = batch_entries.len(),
                    scenarios = num_scenarios,
                    cte_level = stoch.cte_level,
                    av_total,
                    gpvad_cte,
                    total_reserve = total_ag43_reserve,
                    model_tier = "full_engine",
                    factor_source = factor_source.as_str(),
                    "VA AG 43 / VM-21 stochastic reserves computed (FullEngine)"
                );
            }
        }

        outcome
    }

    /// Scan a block's policies for firing in-force VA stochastic contracts and
    /// enforce mixed-block / contract-state guards identically across both
    /// single-block and cross-block batched VA dispatch (#478).
    fn collect_va_block_eligibility<'a, 'p>(
        &self,
        policies: &'p [PolicyStateEntry],
        alm_month: u32,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        already_dispatched: Option<&HashSet<String>>,
    ) -> ScreenedEligibility<'p> {
        screen_block_eligibility(
            policies,
            alm_month,
            inner_loop_configs,
            already_dispatched,
            self.cte_aggregation_grouping,
            "mixed VA and non-VA stochastic policies in the same block",
            |e, _| {
                let is_va = self
                    .products
                    .get(&e.product_key)
                    .and_then(|p| p.as_deferred_annuity())
                    .is_some_and(|a| a.template.as_variable().is_some());
                if !is_va {
                    return FamilyClassification::Other;
                }
                if matches!(e.contract, ContractState::DeferredAnnuity { .. }) {
                    FamilyClassification::Member(Ok(()))
                } else {
                    FamilyClassification::Member(Err(
                        "VA policy missing ContractState::DeferredAnnuity",
                    ))
                }
            },
        )
    }

    /// Pack one logical group of eligible VA policies for `basis_name`, building
    /// deduplicated mortality/lapse tables and running all kernel eligibility
    /// checks (heterogeneous stochastic settings, missing mortality within
    /// horizon, flat company expenses, `pack_va_policy`). Shared by single-block
    /// and cross-block batched dispatch (#478).
    #[expect(clippy::too_many_arguments)]
    fn pack_va_policies_for_basis<'a, 'p, 'c>(
        &self,
        eligible: &[(usize, &'p PolicyStateEntry)],
        basis_name: &str,
        block_id: &str,
        alm_month: u32,
        inner_loop_configs: &'c HashMap<String, InnerLoopConfig<'a>>,
        collector: &DiagnosticCollector,
        emit_refusal_diagnostics: bool,
        greeks_delta_mode: Option<DeltaSeedMode>,
    ) -> VaPackOutcome<'p, 'c> {
        use super::reserve_backstops::{
            GpuRoutingRefusal as Refusal, KernelRefusalReason as Reason,
        };
        let abort = |r: Reason| VaPackOutcome::Aborted(Refusal::IneligibleMechanic(r.key()));
        let mut va_policies: Vec<VaPolicyF64> = Vec::with_capacity(eligible.len());
        let mut va_openings: Vec<VaPathStateF64> = Vec::with_capacity(eligible.len());
        let mut va_policy_meta: Vec<VaGreeksPolicyMetaF64> = if greeks_delta_mode.is_some() {
            Vec::with_capacity(eligible.len())
        } else {
            Vec::new()
        };
        let mut entries: Vec<(usize, &'p PolicyStateEntry, usize)> =
            Vec::with_capacity(eligible.len());

        if greeks_delta_mode.is_some()
            && let Err(missing) = KernelRegistry::supports_all_mechanics(
                KernelId::VariableAnnuityGreeks,
                MechanicId::ALL_VA,
            )
        {
            if emit_refusal_diagnostics {
                collector.record(Diagnostic {
                    severity: Severity::Warning,
                    category: DiagnosticCategory::KernelFallback,
                    context: DiagnosticContext::alm(block_id, alm_month),
                    message: format!(
                        "KernelId::VariableAnnuityGreeks allow-list rejected mechanic {missing:?} \
                         on block '{block_id}' basis '{basis_name}'"
                    ),
                });
            }
            return abort(Reason::UnsupportedProductMechanic);
        }

        // Deduplicate mortality and lapse rows by `(product_key, issue_age, issue_year)`.
        let mut mort_cell_map: VaMortCellMap<'p> = HashMap::new();
        let mut mort_keys: Vec<(&'p str, u32, Option<u32>)> = Vec::new();
        let mut mortality_table: Vec<f64> = Vec::new();
        let mut lapse_cell_map: VaLapseCellMap<'p> = HashMap::new();
        let mut lapse_keys: Vec<(&'p str, u32)> = Vec::new();
        let mut lapse_table: Vec<f64> = Vec::new();
        let mut pending_held_flat_lapse: HashMap<
            (&'p str, u32),
            (&'a actuarial_math::decrement::LapseTable, u32, u32),
        > = HashMap::new();
        let mut spec_cache: HashMap<
            &'p str,
            (
                &actuarial_math::annuity::DeferredAnnuitySpec,
                &HashMap<AssetClass, f64>,
            ),
        > = HashMap::new();

        let mut stoch_cfg_ref: Option<&'c StochasticInnerConfig> = None;
        let mut val_ref: Option<&'c InnerLoopValuation<'a>> = None;
        let mut fallback_disc = 0.03_f64;
        let mut max_horizon = 0_u32;
        let mut truncated_count: usize = 0;
        let mut max_needed_months: u32 = 0;

        let record_diag = |category: DiagnosticCategory, message: String| {
            if emit_refusal_diagnostics {
                collector.record(Diagnostic {
                    severity: Severity::Warning,
                    category,
                    context: DiagnosticContext::alm(block_id, alm_month),
                    message,
                });
            }
        };

        for &(pol_idx, entry) in eligible {
            let Some(cfg) = inner_loop_configs.get(&entry.product_key) else {
                continue;
            };
            let Some((basis_idx, valuation)) = cfg
                .valuations
                .iter()
                .enumerate()
                .find(|(_, v)| v.basis_name == basis_name)
            else {
                continue;
            };
            let ContractState::DeferredAnnuity {
                state: ref da_state,
            } = entry.contract
            else {
                continue;
            };
            let pkey_str = entry.product_key.as_str();
            if !spec_cache.contains_key(pkey_str) {
                let Some(annuity) = self
                    .products
                    .get(pkey_str)
                    .and_then(|p| p.as_deferred_annuity())
                else {
                    continue;
                };
                let Some(va_tpl) = annuity.template.as_variable() else {
                    continue;
                };
                spec_cache.insert(pkey_str, (annuity.spec(), &va_tpl.default_allocation));
            }
            let (spec, default_allocation) = spec_cache[pkey_str];

            let cur_stoch = cfg.stochastic.as_ref().expect("verified stochastic");
            if let (Some(prev_stoch), Some(prev_val)) = (stoch_cfg_ref, val_ref) {
                if let Some(reason) = super::inner_loop::stochastic_batch_params_mismatch(
                    prev_stoch, prev_val, cur_stoch, valuation, false,
                ) {
                    record_diag(
                        DiagnosticCategory::KernelFallback,
                        format!(
                            "routing VA block '{block_id}' basis '{basis_name}' to FullEngine \
                             due to heterogeneous batch parameters ({reason})"
                        ),
                    );
                    if emit_refusal_diagnostics {
                        super::reserve_backstops::record_fallback_gap_if_any(
                            collector,
                            super::reserve_backstops::StochasticKernelFamily::VariableAnnuity,
                            super::reserve_backstops::KernelRefusalReason::HeterogeneousStochasticSettings,
                            block_id,
                            alm_month,
                            basis_name,
                        );
                    }
                    return abort(Reason::HeterogeneousStochasticSettings);
                }
            } else {
                stoch_cfg_ref = Some(cur_stoch);
                val_ref = Some(valuation);
                fallback_disc = valuation.assumptions.discount_rate;
            }

            let inner_horizon_months = effective_va_inner_horizon(cur_stoch);
            let (horizon, truncated_needed) = compute_va_policy_horizon(
                spec,
                da_state,
                entry.state.policy_month,
                entry.state.attained_age_months,
                inner_horizon_months,
            );
            if let Some(needed) = truncated_needed {
                truncated_count += 1;
                max_needed_months = max_needed_months.max(needed);
            }
            max_horizon = max_horizon.max(horizon);

            let mort_key = (pkey_str, spec.issue_age, entry.state.issue_year);
            let (mort_cell_idx, first_missing_yr) =
                if let Some(&entry_pair) = mort_cell_map.get(&mort_key) {
                    entry_pair
                } else {
                    let c = mort_keys.len() as u16;
                    mort_keys.push(mort_key);
                    let missing = populate_va_mortality_row(
                        valuation,
                        spec.issue_age,
                        entry.state.issue_year,
                        &mut mortality_table,
                    );
                    mort_cell_map.insert(mort_key, (c, missing));
                    (c, missing)
                };
            if let Some(missing_yr) = first_missing_yr
                && missing_yr <= va_policy_end_year(entry.state.policy_month, horizon)
            {
                if emit_refusal_diagnostics {
                    record_diag(
                        DiagnosticCategory::AssumptionsMissing,
                        format!(
                            "VA mortality lookup missing for policy '{}' (product '{pkey_str}', \
                             issue_age={}, policy_year={missing_yr}) within active horizon \
                             ({horizon}m); routing VA block '{block_id}' to FullEngine instead \
                             of defaulting mortality to 0 (va_mortality_lookup_missing)",
                            entry.policy_id, spec.issue_age
                        ),
                    );
                } else {
                    tracing::warn!(
                        block = %block_id,
                        policy_id = %entry.policy_id,
                        issue_age = spec.issue_age,
                        policy_year = missing_yr,
                        "VA mortality lookup missing in batched GPU precompute; deferring block to single-block path"
                    );
                }
                return abort(Reason::MissingTableLookup);
            }

            let lapse_key = (pkey_str, spec.issue_age);
            let (lapse_cell_idx, missing_lapse_mask, held_flat_lapse_mask) =
                if let Some(&entry_triple) = lapse_cell_map.get(&lapse_key) {
                    entry_triple
                } else {
                    let c = lapse_keys.len() as u16;
                    lapse_keys.push(lapse_key);
                    let mut missing_mask = 0u128;
                    let mut held_mask = 0u128;
                    if let Some(l) = valuation.assumptions.lapse {
                        for yr in 1..=VA_TABLE_STRIDE_YEARS {
                            let params = LapseLookupParams {
                                issue_age: spec.issue_age,
                                policy_year: yr,
                            };
                            // Match CPU `conventions::annual_lapse`, UL `build_gpu_lapse_table`,
                            // and RILA/IUL `build_indexed_lapse_table_f64` via `checked_base_rate_unannounced`
                            // so dense `RateTable`s resolve correctly (#746 F1) and invalid raw
                            // probabilities refuse instead of clamping to 0.0/1.0 (#746 F3).
                            match l.checked_base_rate_unannounced(&params) {
                                Some(rate) if rate.is_finite() => {
                                    if l.holds_flat_at(yr) {
                                        held_mask |= 1u128 << (yr - 1);
                                    }
                                    lapse_table.push(monthly_decrement(rate));
                                }
                                _ => {
                                    missing_mask |= 1u128 << (yr - 1);
                                    lapse_table.push(0.0);
                                }
                            }
                        }
                    } else {
                        lapse_table
                            .extend(std::iter::repeat_n(0.0, VA_TABLE_STRIDE_YEARS as usize));
                    }
                    lapse_cell_map.insert(lapse_key, (c, missing_mask, held_mask));
                    (c, missing_mask, held_mask)
                };
            let start_yr =
                (entry.state.policy_month.saturating_sub(1) / 12 + 1).min(VA_TABLE_STRIDE_YEARS);
            let end_yr = va_policy_end_year(entry.state.policy_month, horizon);
            let active_missing_yr = if horizon > 0 && start_yr <= end_yr {
                (start_yr..=end_yr).find(|&yr| (missing_lapse_mask & (1u128 << (yr - 1))) != 0)
            } else {
                None
            };
            let active_held_yr = if horizon > 0 && start_yr <= end_yr {
                (start_yr..=end_yr).find(|&yr| (held_flat_lapse_mask & (1u128 << (yr - 1))) != 0)
            } else {
                None
            };
            if let Some(missing_yr) = active_missing_yr {
                if emit_refusal_diagnostics {
                    record_diag(
                        DiagnosticCategory::AssumptionsMissing,
                        format!(
                            "VA lapse lookup missing for policy '{}' (product '{pkey_str}', \
                             issue_age={}, policy_year={missing_yr}) within active horizon \
                             ({horizon}m); routing VA block '{block_id}' to FullEngine instead \
                             of defaulting lapse to 0 (va_lapse_lookup_missing)",
                            entry.policy_id, spec.issue_age
                        ),
                    );
                } else {
                    tracing::warn!(
                        block = %block_id,
                        policy_id = %entry.policy_id,
                        issue_age = spec.issue_age,
                        policy_year = missing_yr,
                        "VA lapse lookup missing in batched GPU precompute; deferring block to single-block path"
                    );
                }
                return abort(Reason::MissingTableLookup);
            }
            if let (Some(held_yr), Some(lapse)) = (active_held_yr, valuation.assumptions.lapse) {
                pending_held_flat_lapse
                    .entry(lapse_key)
                    .and_modify(|(_, _, existing_yr)| {
                        *existing_yr = (*existing_yr).min(held_yr);
                    })
                    .or_insert((lapse, spec.issue_age, held_yr));
            }

            let allocation = entry
                .vul_returns
                .as_ref()
                .map(|r| r.allocations())
                .unwrap_or(default_allocation);
            let clock = PolicyClock {
                policy_month: entry.state.policy_month,
                attained_age_months: entry.state.attained_age_months,
                issue_year: entry.state.issue_year,
            };
            let single_premium = if entry.state.policy_month == 1 {
                entry.overrides.annual_premium
            } else {
                0.0
            };
            let withdrawal_utilization = valuation.assumptions.withdrawal_utilization;
            if !valuation.assumptions.commissions.is_empty() {
                let reason = super::reserve_backstops::KernelRefusalReason::Commissions;
                record_diag(
                    DiagnosticCategory::KernelFallback,
                    format!(
                        "routing VA block '{block_id}' basis '{basis_name}' to FullEngine \
                         instead of KernelId::VariableAnnuity ({})",
                        reason.message()
                    ),
                );
                if emit_refusal_diagnostics {
                    super::reserve_backstops::record_fallback_gap_if_any(
                        collector,
                        super::reserve_backstops::StochasticKernelFamily::VariableAnnuity,
                        reason,
                        block_id,
                        alm_month,
                        basis_name,
                    );
                }
                return abort(reason);
            }
            let maintenance_expense_monthly = match extract_va_flat_monthly_expense(valuation) {
                Ok(exp) => exp,
                Err(reason) => {
                    record_diag(
                        DiagnosticCategory::KernelFallback,
                        format!(
                            "routing VA block '{block_id}' basis '{basis_name}' to FullEngine \
                             instead of KernelId::VariableAnnuity ({})",
                            reason.message()
                        ),
                    );
                    if emit_refusal_diagnostics {
                        super::reserve_backstops::record_fallback_gap_if_any(
                            collector,
                            super::reserve_backstops::StochasticKernelFamily::VariableAnnuity,
                            reason,
                            block_id,
                            alm_month,
                            basis_name,
                        );
                    }
                    return abort(reason);
                }
            };

            let pack_inputs = VaPackInputs {
                spec,
                state: da_state,
                allocation,
                clock,
                inforce: entry.state.inforce,
                single_premium,
                withdrawal_utilization,
                horizon_months: horizon,
                mort_cell_idx,
                lapse_cell_idx,
                annuitization_mortality: Some(valuation.assumptions.mortality),
                annuitization_underwriting: valuation.assumptions.underwriting,
                valuation_discount_rate: valuation.assumptions.discount_rate,
            };
            match pack_va_policy(&pack_inputs) {
                Ok((pol, open)) => {
                    let pol = pol.with_maintenance_expense_monthly(maintenance_expense_monthly);
                    if let Some(delta_mode) = greeks_delta_mode {
                        match pack_va_policy_greeks_meta(&pack_inputs, &pol, &open, delta_mode) {
                            Ok(meta) => va_policy_meta.push(meta),
                            Err(e) => {
                                record_diag(
                                    DiagnosticCategory::KernelFallback,
                                    format!(
                                        "routing VA block '{block_id}' to FullEngine instead of \
                                         KernelId::VariableAnnuityGreeks (policy '{}' failed \
                                         AD metadata pack: {e})",
                                        entry.policy_id
                                    ),
                                );
                                return abort(Reason::UnsupportedProductMechanic);
                            }
                        }
                    }
                    va_policies.push(pol);
                    va_openings.push(open);
                    entries.push((pol_idx, entry, basis_idx));
                }
                Err(e) => {
                    tracing::warn!(
                        block = %block_id,
                        policy_id = %entry.policy_id,
                        error = %e,
                        emit_refusal_diagnostics,
                        "VA policy pack failed; aborting simplified kernel for block"
                    );
                    record_diag(
                        DiagnosticCategory::KernelFallback,
                        format!(
                            "routing VA block '{block_id}' to FullEngine instead of \
                             KernelId::VariableAnnuity to preserve block-level CTE \
                             (policy '{}' failed pack: {e})",
                            entry.policy_id
                        ),
                    );
                    return abort(Reason::UnsupportedProductMechanic);
                }
            }
        }

        let Some(stoch) = stoch_cfg_ref else {
            return VaPackOutcome::Empty;
        };
        if va_policies.is_empty() || max_horizon == 0 {
            return VaPackOutcome::Empty;
        }
        for (_, (lapse, issue_age, held_yr)) in pending_held_flat_lapse {
            self.record_lapse_tail_carry_forward(
                collector,
                block_id,
                alm_month,
                basis_name,
                lapse,
                Some(issue_age),
                held_yr,
            );
        }
        VaPackOutcome::Packed(Box::new(PackedVaPolicyBatch {
            stoch,
            fallback_disc,
            va_policies,
            va_openings,
            va_policy_meta,
            entries,
            mort_keys,
            mortality_table,
            lapse_keys,
            lapse_table,
            truncated_count,
            max_needed_months,
        }))
    }

    /// Dispatch stochastic AG 43 / VM-21 inner-loop reserves for Variable Annuity
    /// (`DeferredAnnuity` with `SeparateAccount`) policies using
    /// `KernelId::VariableAnnuity` (`run_va_nested`).
    ///
    /// Runs on GPU (`wgpu` Metal/Vulkan) when `selected_tier == SimplifiedKernel`
    /// and a `reserve_dispatcher` is attached, falling back cleanly to the fused
    /// `f64` Rayon CPU kernel (`run_va_nested_cpu_f64`) otherwise.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn dispatch_va_stochastic_reserves<'a>(
        &self,
        policies: &[PolicyStateEntry],
        alm_month: u32,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        block_id: &str,
        selected_tier: ReserveModelTier,
        reserve_ctx: &ReserveComputeContext<'_>,
        already_dispatched: &HashSet<String>,
        collector: &DiagnosticCollector,
        pre_reserves: &mut HashMap<String, f64>,
    ) -> StochasticDispatchOutcome {
        // Fast path (#445): consume precomputed result from the month-level
        // fused cross-block GPU dispatch when present.
        if selected_tier == ReserveModelTier::SimplifiedKernel
            && let Ok(mut guard) = self.scenario_state().precomputed_va_month.lock()
            && let Some(pre) = guard.remove(block_id)
        {
            for (k, v) in pre.pre_reserves {
                *pre_reserves.entry(k).or_insert(0.0) += v;
            }
            if !pre.va_greeks.is_empty() {
                self.record_va_block_greeks(block_id, alm_month, pre.va_greeks);
            }
            return pre.outcome;
        }

        let outcome = StochasticDispatchOutcome::default();
        let va_greeks_cfg = self.active_va_greeks_config();
        let greeks_delta_mode = va_greeks_cfg.and_then(|c| c.delta_mode);

        // 1. Collect firing in-force VA policies carrying a stochastic inner config.
        let eligible = match self.collect_va_block_eligibility(
            policies,
            alm_month,
            inner_loop_configs,
            Some(already_dispatched),
        ) {
            ScreenedEligibility::Empty => return outcome,
            ScreenedEligibility::Refused { reasons, refusal } => {
                record_alm_warning(
                    collector,
                    DiagnosticCategory::KernelFallback,
                    block_id,
                    alm_month,
                    format!(
                        "routing VA block '{}' to FullEngine instead of KernelId::VariableAnnuity \
                         to preserve block-level CTE ({})",
                        block_id,
                        reasons.join(", ")
                    ),
                );
                return StochasticDispatchOutcome::refused(refusal);
            }
            ScreenedEligibility::Eligible(v) => v,
        };

        let prefer_gpu = selected_tier == ReserveModelTier::SimplifiedKernel
            && self
                .reserve_dispatcher
                .as_ref()
                .is_some_and(|d| d.has_local_gpu());
        let executor = self.dispatcher_name();

        // 2. Stage per-subgroup/per-basis outputs so commitment is strictly all-or-nothing (A4, F3).
        let mut staged = StagedDispatchCommit::default();
        let mut staged_greeks: HashMap<String, VaBlockGreeks> = HashMap::new();

        let groups = partition_by_cte_grouping(eligible, self.cte_aggregation_grouping);
        let multi_subgroup = groups.len() > 1;
        for eligible in groups {
            let subgroup_key = multi_subgroup
                .then(|| eligible.first().map(|&(_, e)| e.product_key.as_str()))
                .flatten();
            let basis_names = collect_subgroup_basis_names(&eligible, inner_loop_configs);
            if basis_names.is_empty() {
                continue;
            }

            for basis_name in &basis_names {
                let packed = match self.pack_va_policies_for_basis(
                    &eligible,
                    basis_name,
                    block_id,
                    alm_month,
                    inner_loop_configs,
                    collector,
                    true,
                    greeks_delta_mode,
                ) {
                    VaPackOutcome::Empty => continue,
                    VaPackOutcome::Aborted(r) => return StochasticDispatchOutcome::refused(r),
                    VaPackOutcome::Packed(b) => b,
                };
                record_va_horizon_truncation_diagnostic(
                    collector,
                    block_id,
                    basis_name,
                    alm_month,
                    effective_va_inner_horizon(packed.stoch),
                    packed.truncated_count,
                    packed.max_needed_months,
                );

                // Look up or generate inner risk-neutral scenario matrices anchored
                // to the current outer factor state, sharing one full-horizon
                // (`VA_MAX_INNER_MONTHS = 360`) batch across blocks in the same
                // month (and across outer AIRG scenarios via `run_preserving_caches`).
                let (cached_scenarios, factor_source) = match self.resolve_va_inner_scenarios(
                    packed.stoch,
                    alm_month,
                    reserve_ctx.econ.factor_values,
                    reserve_ctx.econ.risk_free_rate,
                    packed.fallback_disc,
                    prefer_gpu,
                ) {
                    Ok(pair) => pair,
                    Err(e) => {
                        let msg = format!(
                            "VA inner scenario generation failed for block '{block_id}' \
                             basis '{basis_name}' ({e}) (va_inner_scenario_generation_failed)"
                        );
                        tracing::warn!(
                            block = %block_id,
                            month = alm_month,
                            basis = %basis_name,
                            error = %e,
                            "{msg}"
                        );
                        collector.record(Diagnostic {
                            severity: Severity::Error,
                            category: DiagnosticCategory::ReserveCalculationFailed,
                            context: DiagnosticContext::alm(block_id, alm_month)
                                .with_affected_policies(
                                    packed.entries.iter().map(|&(_, e, _)| e.policy_id.as_str()),
                                ),
                            message: msg,
                        });
                        continue;
                    }
                };
                record_va_factor_source_diagnostic(
                    collector,
                    block_id,
                    alm_month,
                    factor_source,
                    reserve_ctx.econ.risk_free_rate,
                );

                let run_primal = || {
                    let mut results = execute_va_nested_groups(
                        &[VaPolicyGroup {
                            policies: &packed.va_policies,
                            openings: &packed.va_openings,
                        }],
                        &cached_scenarios,
                        &packed.mortality_table,
                        &packed.lapse_table,
                        prefer_gpu,
                        collector,
                        block_id,
                        alm_month,
                        basis_name,
                        false,
                    );
                    let result = results.pop().expect("1 group produces 1 VaNestedResult");
                    finalize_va_group_reserve_from_pvs(
                        block_id,
                        alm_month,
                        basis_name,
                        &packed.entries,
                        &result.switch_points[0].scenario_pvs,
                        result.used_gpu,
                        result.elapsed_ms,
                        packed.stoch.cte_level,
                        packed.fallback_disc,
                        cached_scenarios.num_scenarios,
                        factor_source,
                        None,
                    )
                };
                let finalized = if let Some(vg_cfg) = va_greeks_cfg {
                    match execute_va_greeks_groups(
                        &[VaGreeksPolicyGroup {
                            policies: &packed.va_policies,
                            openings: &packed.va_openings,
                            policy_meta: &packed.va_policy_meta,
                        }],
                        &cached_scenarios,
                        &packed.mortality_table,
                        &packed.lapse_table,
                        vg_cfg,
                        prefer_gpu,
                        collector,
                        block_id,
                        alm_month,
                        basis_name,
                        false,
                    ) {
                        Ok(mut g_results) => {
                            let g_res = g_results.pop().expect("1 group produces 1 VaGreeksResult");
                            if let Some(mut bg) = VaBlockGreeks::from_result(
                                alm_month,
                                &g_res,
                                ReserveModelTier::SimplifiedKernel,
                                ReserveModelTier::SimplifiedKernel,
                                GreeksMethod::AdForward,
                            ) {
                                if vg_cfg.compute_krd {
                                    let (pv_base, krds) = compute_va_block_krd_profile(
                                        &packed.va_policies,
                                        &packed.va_openings,
                                        &cached_scenarios,
                                        &packed.mortality_table,
                                        &packed.lapse_table,
                                        reserve_ctx.econ,
                                        packed.stoch.cte_level,
                                        collector,
                                        block_id,
                                        alm_month,
                                    );
                                    bg.krd_profile = krds;
                                    bg.krd_pv_base = pv_base;
                                    bg.krd_covered_policies = packed.va_policies.len();
                                }
                                staged_greeks
                                    .entry(basis_name.clone())
                                    .and_modify(|existing| existing.merge_subgroup(&bg))
                                    .or_insert(bg);
                            }
                            finalize_va_group_reserve_from_pvs(
                                block_id,
                                alm_month,
                                basis_name,
                                &packed.entries,
                                &g_res.switch_points[0].scenario_pvs,
                                g_res.used_gpu,
                                g_res.elapsed_ms,
                                packed.stoch.cte_level,
                                packed.fallback_disc,
                                cached_scenarios.num_scenarios,
                                factor_source,
                                None,
                            )
                        }
                        Err(e) => {
                            collector.record(Diagnostic {
                                severity: Severity::Error,
                                category: DiagnosticCategory::ReserveCalculationFailed,
                                context: DiagnosticContext::alm(block_id, alm_month)
                                    .with_affected_policies(
                                        packed
                                            .entries
                                            .iter()
                                            .map(|&(_, e, _)| e.policy_id.as_str()),
                                    ),
                                message: format!(
                                    "VA Greeks refused for block '{block_id}' basis '{basis_name}': {e}"
                                ),
                            });
                            run_primal()
                        }
                    }
                } else {
                    run_primal()
                };

                let bkt = super::stochastic_dispatch::classify_execution(
                    prefer_gpu,
                    finalized.used_gpu,
                    cfg!(feature = "gpu"),
                    executor,
                );
                staged.push_basis(
                    basis_name.clone(),
                    stochastic_provenance_key(
                        block_id,
                        alm_month,
                        subgroup_key,
                        basis_name,
                        None,
                        "va",
                    ),
                    finalized.total_ag43_reserve,
                    finalized.provenance,
                    finalized.carry_seeds,
                    finalized.dispatched_ids,
                );
                staged.push_basis_routing(basis_name.clone(), bkt);
            }
        }

        // All bases succeeded: commit reserves and tag every committed basis as
        // `ReserveModelTier::SimplifiedKernel` (whether executed on GPU or the
        // `run_va_nested_cpu_f64` IR mirror — A9).
        let outcome = staged.commit(self, pre_reserves, true, collector, block_id, alm_month);
        if !staged_greeks.is_empty() {
            self.record_va_block_greeks(block_id, alm_month, staged_greeks);
        }

        outcome
    }

    /// Compute or refuse VA Greeks for a block whose reported reserve ran on
    /// `ReserveModelTier::FullEngine`, honoring `va_greeks.full_engine_policy`
    /// (`spec/ad-chunking-and-ul-greeks` REQ-010, REQ-102).
    pub(super) fn compute_va_block_greeks_cpu_fallback<'a>(
        &self,
        policies: &[PolicyStateEntry],
        alm_month: u32,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        block_id: &str,
        reserve_ctx: &ReserveComputeContext<'_>,
        collector: &DiagnosticCollector,
    ) {
        let Some(vg_cfg) = self.active_va_greeks_config() else {
            return;
        };
        let Some(delta_mode) = vg_cfg.delta_mode else {
            return;
        };
        match vg_cfg.full_engine_policy {
            FullEngineGreeksPolicy::Refuse => {
                collector.record(Diagnostic {
                    severity: Severity::Error,
                    category: DiagnosticCategory::ReserveCalculationFailed,
                    context: DiagnosticContext::alm(block_id, alm_month).with_affected_policies(
                        policies
                            .iter()
                            .filter(|e| e.state.is_inforce())
                            .map(|e| e.policy_id.as_str()),
                    ),
                    message: format!(
                        "VA Greeks refused for FullEngine-reserved block '{block_id}': \
                         reserve ran on FullEngine while va_greeks.full_engine_policy is 'refuse'; \
                         configure 'bump_full_engine' or explicit 'simplified_kernel_proxy'"
                    ),
                });
                return;
            }
            FullEngineGreeksPolicy::BumpFullEngine => {
                self.compute_va_block_greeks_full_engine_bump(
                    policies,
                    alm_month,
                    inner_loop_configs,
                    block_id,
                    reserve_ctx,
                    vg_cfg,
                    delta_mode,
                    collector,
                );
                return;
            }
            FullEngineGreeksPolicy::SimplifiedKernelProxy => {
                collector.record(Diagnostic {
                    severity: Severity::Warning,
                    category: DiagnosticCategory::KernelFallback,
                    context: DiagnosticContext::alm(block_id, alm_month),
                    message: format!(
                        "greeks_simplified_kernel_proxy_for_full_engine: computing VA Greeks for \
                         FullEngine-reserved block '{block_id}' using SimplifiedKernel CPU AD proxy"
                    ),
                });
            }
        }
        let eligible = match self.collect_va_block_eligibility(
            policies,
            alm_month,
            inner_loop_configs,
            None,
        ) {
            ScreenedEligibility::Empty => return,
            ScreenedEligibility::Refused { reasons, .. } => {
                collector.record(Diagnostic {
                    severity: Severity::Error,
                    category: DiagnosticCategory::ReserveCalculationFailed,
                    context: DiagnosticContext::alm(block_id, alm_month).with_affected_policies(
                        policies
                            .iter()
                            .filter(|e| e.state.is_inforce())
                            .map(|e| e.policy_id.as_str()),
                    ),
                    message: format!(
                        "VA Greeks SimplifiedKernelProxy refused for '{block_id}': {}",
                        reasons.join(", ")
                    ),
                });
                return;
            }
            ScreenedEligibility::Eligible(v) => v,
        };
        let mut staged: HashMap<String, VaBlockGreeks> = HashMap::new();
        for group in partition_by_cte_grouping(eligible, self.cte_aggregation_grouping) {
            let bases = collect_subgroup_basis_names(&group, inner_loop_configs);
            for basis_name in &bases {
                let packed = match self.pack_va_policies_for_basis(
                    &group,
                    basis_name,
                    block_id,
                    alm_month,
                    inner_loop_configs,
                    collector,
                    true,
                    Some(delta_mode),
                ) {
                    VaPackOutcome::Packed(p) => p,
                    VaPackOutcome::Empty => continue,
                    VaPackOutcome::Aborted(_) => {
                        collector.record(Diagnostic {
                            severity: Severity::Error,
                            category: DiagnosticCategory::ReserveCalculationFailed,
                            context: DiagnosticContext::alm(block_id, alm_month)
                                .with_affected_policies(
                                    group.iter().map(|&(_, e)| e.policy_id.as_str()),
                                ),
                            message: format!(
                                "VA Greeks SimplifiedKernelProxy could not pack block '{block_id}' \
                                 basis '{basis_name}' (unsupported kernel mechanics or heterogeneous \
                                 group); no VA Greeks produced — configure \
                                 full_engine_policy = 'bump_full_engine'"
                            ),
                        });
                        continue;
                    }
                };
                let cached = match self.resolve_va_inner_scenarios(
                    packed.stoch,
                    alm_month,
                    reserve_ctx.econ.factor_values,
                    reserve_ctx.econ.risk_free_rate,
                    packed.fallback_disc,
                    false,
                ) {
                    Ok((c, _)) => c,
                    Err(e) => {
                        collector.record(Diagnostic {
                            severity: Severity::Error,
                            category: DiagnosticCategory::ReserveCalculationFailed,
                            context: DiagnosticContext::alm(block_id, alm_month)
                                .with_affected_policies(
                                    packed.entries.iter().map(|&(_, e, _)| e.policy_id.as_str()),
                                ),
                            message: format!(
                                "VA Greeks scenarios failed for '{block_id}'/{basis_name}: {e}"
                            ),
                        });
                        continue;
                    }
                };
                match execute_va_greeks_groups(
                    &[VaGreeksPolicyGroup {
                        policies: &packed.va_policies,
                        openings: &packed.va_openings,
                        policy_meta: &packed.va_policy_meta,
                    }],
                    &cached,
                    &packed.mortality_table,
                    &packed.lapse_table,
                    vg_cfg,
                    false,
                    collector,
                    block_id,
                    alm_month,
                    basis_name,
                    false,
                ) {
                    Ok(mut results) => {
                        let res = results.pop().expect("1 VaGreeksResult");
                        if let Some(mut bg) = VaBlockGreeks::from_result(
                            alm_month,
                            &res,
                            ReserveModelTier::FullEngine,
                            ReserveModelTier::SimplifiedKernel,
                            GreeksMethod::AdForward,
                        ) {
                            if vg_cfg.compute_krd {
                                let (pv_base, krds) = compute_va_block_krd_profile(
                                    &packed.va_policies,
                                    &packed.va_openings,
                                    &cached,
                                    &packed.mortality_table,
                                    &packed.lapse_table,
                                    reserve_ctx.econ,
                                    packed.stoch.cte_level,
                                    collector,
                                    block_id,
                                    alm_month,
                                );
                                bg.krd_profile = krds;
                                bg.krd_pv_base = pv_base;
                                bg.krd_covered_policies = packed.va_policies.len();
                            }
                            staged
                                .entry(basis_name.clone())
                                .and_modify(|cur| cur.merge_subgroup(&bg))
                                .or_insert(bg);
                        }
                    }
                    Err(e) => collector.record(Diagnostic {
                        severity: Severity::Error,
                        category: DiagnosticCategory::ReserveCalculationFailed,
                        context: DiagnosticContext::alm(block_id, alm_month)
                            .with_affected_policies(
                                packed.entries.iter().map(|&(_, e, _)| e.policy_id.as_str()),
                            ),
                        message: format!("VA Greeks refused for '{block_id}'/{basis_name}: {e}"),
                    }),
                }
            }
        }
        self.record_va_block_greeks(block_id, alm_month, staged);
    }

    /// Compute central-finite-difference VA Greeks directly on `FullEngine`
    /// (`DeferredAnnuityFamily` + `step_month`) when `va_greeks.full_engine_policy`
    /// is [`FullEngineGreeksPolicy::BumpFullEngine`].
    #[expect(clippy::too_many_arguments)]
    fn compute_va_block_greeks_full_engine_bump<'a>(
        &self,
        policies: &[PolicyStateEntry],
        alm_month: u32,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        block_id: &str,
        reserve_ctx: &ReserveComputeContext<'_>,
        vg_cfg: &VaGreeksConfig,
        delta_mode: DeltaSeedMode,
        collector: &DiagnosticCollector,
    ) {
        let Some(plan) = (match vg_cfg.build_chunk_plan() {
            Ok(p) => p,
            Err(e) => {
                collector.record(Diagnostic {
                    severity: Severity::Error,
                    category: DiagnosticCategory::ReserveCalculationFailed,
                    context: DiagnosticContext::alm(block_id, alm_month).with_affected_policies(
                        policies
                            .iter()
                            .filter(|e| e.state.is_inforce())
                            .map(|e| e.policy_id.as_str()),
                    ),
                    message: format!(
                        "VA Greeks FullEngine bump config invalid for '{block_id}': {e}"
                    ),
                });
                return;
            }
        }) else {
            return;
        };
        let requested_keys: Vec<VaSensitivity> = plan
            .chunks()
            .iter()
            .flat_map(|c| c.lane_keys().map(|(_, k)| k))
            .chain(plan.host_only().iter().copied())
            .collect();
        let eligible = match self.collect_va_block_eligibility(
            policies,
            alm_month,
            inner_loop_configs,
            None,
        ) {
            ScreenedEligibility::Eligible(v) => v,
            ScreenedEligibility::Empty => return,
            ScreenedEligibility::Refused { reasons, .. } => {
                collector.record(Diagnostic {
                    severity: Severity::Error,
                    category: DiagnosticCategory::ReserveCalculationFailed,
                    context: DiagnosticContext::alm(block_id, alm_month).with_affected_policies(
                        policies
                            .iter()
                            .filter(|e| e.state.is_inforce())
                            .map(|e| e.policy_id.as_str()),
                    ),
                    message: format!(
                        "VA Greeks FullEngine bump refused for '{block_id}': {}",
                        reasons.join(", ")
                    ),
                });
                return;
            }
        };
        let mut spec_cache: HashMap<&str, (&DeferredAnnuitySpec, &HashMap<AssetClass, f64>)> =
            HashMap::new();
        for &(_, entry) in &eligible {
            let pkey = entry.product_key.as_str();
            if spec_cache.contains_key(pkey) {
                continue;
            }
            if let Some(crate::alm::BlockProduct::DeferredAnnuity(va)) =
                self.products.get(pkey).map(Arc::as_ref)
                && let actuarial_math::annuity::DeferredAnnuityTemplate::Variable(tpl) =
                    &va.template
            {
                spec_cache.insert(pkey, (va.spec(), &tpl.default_allocation));
            }
        }

        let mut staged: HashMap<String, VaBlockGreeks> = HashMap::new();
        for group in partition_by_cte_grouping(eligible, self.cte_aggregation_grouping) {
            let bases = collect_subgroup_basis_names(&group, inner_loop_configs);
            for basis_name in &bases {
                let mut stoch_ref: Option<&StochasticInnerConfig> = None;
                let mut fallback_disc = 0.0_f64;
                type FullEngineBatchEntry<'a, 'e, 'v> = (
                    &'e PolicyStateEntry,
                    &'v InnerLoopValuation<'a>,
                    &'v DeferredAnnuitySpec,
                    &'v HashMap<AssetClass, f64>,
                    u32,
                );
                let mut batch: Vec<FullEngineBatchEntry<'a, '_, '_>> = Vec::new();
                for &(_, entry) in &group {
                    let Some(cfg) = inner_loop_configs.get(&entry.product_key) else {
                        continue;
                    };
                    let Some(stoch) = cfg.stochastic.as_ref() else {
                        continue;
                    };
                    let Some(val) = cfg.valuations.iter().find(|v| v.basis_name == *basis_name)
                    else {
                        continue;
                    };
                    let Some(&(spec, default_alloc)) = spec_cache.get(entry.product_key.as_str())
                    else {
                        continue;
                    };
                    let ContractState::DeferredAnnuity {
                        state: ref da_state,
                    } = entry.contract
                    else {
                        continue;
                    };
                    let (horizon, _) = compute_va_policy_horizon(
                        spec,
                        da_state,
                        entry.state.policy_month,
                        entry.state.attained_age_months,
                        effective_va_inner_horizon(stoch),
                    );
                    if horizon == 0 {
                        continue;
                    }
                    if stoch_ref.is_none() {
                        stoch_ref = Some(stoch);
                        fallback_disc = val.assumptions.discount_rate;
                    }
                    batch.push((entry, val, spec, default_alloc, horizon));
                }
                let Some(stoch) = stoch_ref else { continue };
                let cached = match self.resolve_va_inner_scenarios(
                    stoch,
                    alm_month,
                    reserve_ctx.econ.factor_values,
                    reserve_ctx.econ.risk_free_rate,
                    fallback_disc,
                    false,
                ) {
                    Ok((c, _)) => c,
                    Err(e) => {
                        collector.record(Diagnostic {
                            severity: Severity::Error,
                            category: DiagnosticCategory::ReserveCalculationFailed,
                            context: DiagnosticContext::alm(block_id, alm_month)
                                .with_affected_policies(
                                    batch.iter().map(|&(e, ..)| e.policy_id.as_str()),
                                ),
                            message: format!(
                                "VA Greeks FullEngine bump scenarios failed for '{block_id}'/{basis_name}: {e}"
                            ),
                        });
                        continue;
                    }
                };
                if requested_keys
                    .iter()
                    .any(|k| matches!(k, VaSensitivity::Rho(RateRhoMode::RiskNeutralGbmDrift)))
                    && !cached.is_risk_neutral_gbm
                {
                    collector.record(Diagnostic {
                        severity: Severity::Error,
                        category: DiagnosticCategory::ReserveCalculationFailed,
                        context: DiagnosticContext::alm(block_id, alm_month)
                            .with_affected_policies(
                                batch.iter().map(|&(e, ..)| e.policy_id.as_str()),
                            ),
                        message: format!(
                            "VA Greeks refused for '{block_id}'/{basis_name}: \
                             RateRhoMode::RiskNeutralGbmDrift requires RiskNeutral scenarios"
                        ),
                    });
                    continue;
                }

                // Compute live opening delta_basis and per-asset-class bases.
                let mut delta_basis = 0.0_f64;
                let mut class_bases = [0.0_f64; 7];
                for &(entry, _, spec, default_alloc, _) in &batch {
                    let ContractState::DeferredAnnuity {
                        state: ref da_state,
                    } = entry.contract
                    else {
                        continue;
                    };
                    let alloc = entry
                        .vul_returns
                        .as_ref()
                        .map(|r| r.allocations())
                        .unwrap_or(default_alloc);
                    let sa_eff = full_engine_effective_subaccounts(spec, da_state, alloc);
                    for c in 0..7 {
                        class_bases[c] += entry.state.inforce * sa_eff[c];
                        delta_basis += entry.state.inforce * delta_mode.class_weight(c) * sa_eff[c];
                    }
                }

                let base_pvs = match eval_va_full_engine_gpvads(
                    &batch,
                    &cached,
                    FullEngineBump::None,
                ) {
                    Ok(v) => v,
                    Err(e) => {
                        collector.record(Diagnostic {
                            severity: Severity::Error,
                            category: DiagnosticCategory::ReserveCalculationFailed,
                            context: DiagnosticContext::alm(block_id, alm_month)
                                .with_affected_policies(
                                    batch.iter().map(|&(e, ..)| e.policy_id.as_str()),
                                ),
                            message: format!(
                                "VA Greeks FullEngine bump failed for '{block_id}'/{basis_name}: {e}"
                            ),
                        });
                        continue;
                    }
                };
                let (primal_mean, primal_cte70, primal_cte95, tie70, tie95) =
                    summarize_gpvad_stats(&base_pvs);

                let central_diff = |plus: FullEngineBump,
                                    minus: FullEngineBump,
                                    denom: f64|
                 -> Result<(f64, f64, f64), String> {
                    if denom == 0.0 {
                        return Ok((0.0, 0.0, 0.0));
                    }
                    let vp = eval_va_full_engine_gpvads(&batch, &cached, plus)?;
                    let vm = eval_va_full_engine_gpvads(&batch, &cached, minus)?;
                    let (mp, c70p, c95p, _, _) = summarize_gpvad_stats(&vp);
                    let (mm, c70m, c95m, _, _) = summarize_gpvad_stats(&vm);
                    Ok((
                        (mp - mm) / denom,
                        (c70p - c70m) / denom,
                        (c95p - c95m) / denom,
                    ))
                };

                let mut delta_triple = (0.0, 0.0, 0.0);
                let mut rho_triple = (0.0, 0.0, 0.0);
                let mut fee_triple = (0.0, 0.0, 0.0);
                let mut mortality_cte70 = None;
                let mut extra_sensitivities: BTreeMap<VaSensitivity, VaSensitivityTriple> =
                    BTreeMap::new();
                let mut bump_err: Option<String> = None;

                let mode_delta_basis = |m: DeltaSeedMode| -> f64 {
                    class_bases
                        .iter()
                        .enumerate()
                        .map(|(c, &b)| m.class_weight(c) * b)
                        .sum()
                };

                for &key in &requested_keys {
                    let res = match key {
                        VaSensitivity::Delta(m) => {
                            let eps = 1e-4;
                            central_diff(
                                FullEngineBump::Delta { mode: m, eps },
                                FullEngineBump::Delta { mode: m, eps: -eps },
                                2.0 * eps * mode_delta_basis(m),
                            )
                        }
                        VaSensitivity::AssetClassDelta(ac) => {
                            let eps = 1e-4;
                            let basis_c = class_bases[ac.index()];
                            central_diff(
                                FullEngineBump::AssetClassDelta {
                                    class_idx: ac.index(),
                                    eps,
                                },
                                FullEngineBump::AssetClassDelta {
                                    class_idx: ac.index(),
                                    eps: -eps,
                                },
                                2.0 * eps * basis_c,
                            )
                        }
                        VaSensitivity::Rho(m) => {
                            let dh = 1e-4;
                            central_diff(
                                FullEngineBump::Rho { mode: m, dh },
                                FullEngineBump::Rho { mode: m, dh: -dh },
                                2.0 * dh,
                            )
                        }
                        VaSensitivity::Fee(t) => {
                            let dh = 1e-5;
                            central_diff(
                                FullEngineBump::Fee { target: t, dh },
                                FullEngineBump::Fee { target: t, dh: -dh },
                                2.0 * dh,
                            )
                        }
                        VaSensitivity::Mortality => {
                            let dh = 1e-4;
                            central_diff(
                                FullEngineBump::Mortality { rel_dh: dh },
                                FullEngineBump::Mortality { rel_dh: -dh },
                                2.0 * dh,
                            )
                        }
                        VaSensitivity::Lapse => {
                            let dh = 1e-4;
                            central_diff(
                                FullEngineBump::Lapse { rel_dh: dh },
                                FullEngineBump::Lapse { rel_dh: -dh },
                                2.0 * dh,
                            )
                        }
                        VaSensitivity::Vega(target) => {
                            let dh = 1e-4;
                            central_diff(
                                FullEngineBump::Vega { target, dh },
                                FullEngineBump::Vega { target, dh: -dh },
                                2.0 * dh,
                            )
                        }
                    };
                    let (mean, cte70, cte95) = match res {
                        Ok(t) => t,
                        Err(e) => {
                            bump_err = Some(e);
                            break;
                        }
                    };
                    if key == VaSensitivity::Delta(delta_mode) {
                        delta_triple = (mean, cte70, cte95);
                    } else if key == VaSensitivity::Rho(vg_cfg.rate_rho_mode) {
                        rho_triple = (mean, cte70, cte95);
                    } else if key == VaSensitivity::Fee(vg_cfg.fee_target) {
                        fee_triple = (mean, cte70, cte95);
                    } else if key == VaSensitivity::Mortality && vg_cfg.compute_mortality {
                        mortality_cte70 = Some(cte70);
                    } else {
                        let basis = match key {
                            VaSensitivity::Delta(m) => mode_delta_basis(m),
                            VaSensitivity::AssetClassDelta(ac) => class_bases[ac.index()],
                            _ => 0.0,
                        };
                        extra_sensitivities.insert(
                            key,
                            VaSensitivityTriple {
                                mean,
                                cte70,
                                cte95,
                                basis,
                            },
                        );
                    }
                }
                if let Some(e) = bump_err {
                    collector.record(Diagnostic {
                        severity: Severity::Error,
                        category: DiagnosticCategory::ReserveCalculationFailed,
                        context: DiagnosticContext::alm(block_id, alm_month)
                            .with_affected_policies(
                                batch.iter().map(|&(e, ..)| e.policy_id.as_str()),
                            ),
                        message: format!(
                            "VA Greeks FullEngine bump failed for '{block_id}'/{basis_name}: {e}"
                        ),
                    });
                    continue;
                }

                let bg = VaBlockGreeks {
                    month: alm_month,
                    delta_basis,
                    primal_mean,
                    primal_cte70,
                    primal_cte95,
                    delta_mean: delta_triple.0,
                    delta_cte70: delta_triple.1,
                    delta_cte95: delta_triple.2,
                    rho_mean: rho_triple.0,
                    rho_cte70: rho_triple.1,
                    rho_cte95: rho_triple.2,
                    fee_mean: fee_triple.0,
                    fee_cte70: fee_triple.1,
                    fee_cte95: fee_triple.2,
                    mortality_cte70,
                    extra_sensitivities,
                    krd_profile: Vec::new(),
                    krd_pv_base: 0.0,
                    krd_covered_policies: 0,
                    boundary_tie_cte70: tie70,
                    boundary_tie_cte95: tie95,
                    delta_mode,
                    rate_rho_mode: vg_cfg.rate_rho_mode,
                    fee_target: vg_cfg.fee_target,
                    model_tier: ReserveModelTier::FullEngine,
                    reserve_model_tier: ReserveModelTier::FullEngine,
                    method: GreeksMethod::FullEngineBump,
                    accumulation_mode: AccumulationMode::ExactCpuF64,
                };
                staged
                    .entry(basis_name.clone())
                    .and_modify(|cur| cur.merge_subgroup(&bg))
                    .or_insert(bg);
            }
        }
        self.record_va_block_greeks(block_id, alm_month, staged);
    }

    /// Returns `true` when this run should use the month-level fused cross-block
    /// VA GPU pass (`#445`): requires `>= 2` VA stochastic blocks and a configured
    /// GPU/reserve dispatcher.
    ///
    /// When `parallel_blocks` is `false` (sequential block loop), cross-block
    /// batching always wins by collapsing `B` synchronous submissions into 1.
    /// When `parallel_blocks` is `true` and blocks are already large
    /// (`>= 1,024` VA policies/block, spawning `>= 4 × num_scenarios` workgroups
    /// that saturate modern GPUs on their own), pipelining per-block Rayon
    /// threads (still reusing persistent [`GpuVaScenarioBuffer`] + `skip_backbone`)
    /// avoids a month-wide barrier so CPU outer stepping and packing overlap with
    /// GPU execution. Smaller blocks (`< 1,024` VA policies/block) fuse into a
    /// single cross-block dispatch so GPU occupancy stays high.
    pub(super) fn should_batch_va_month<'a>(
        &self,
        blocks: &[BlockState],
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        parallel_blocks: bool,
    ) -> bool {
        const PARALLEL_PIPELINE_BLOCK_POLICIES: usize = 1_024;
        if blocks.len() < 2 || self.reserve_dispatcher.is_none() {
            return false;
        }
        let mut va_stoch_blocks = 0usize;
        let mut total_va_policies = 0usize;
        for block in blocks {
            let va_count = block
                .policies
                .iter()
                .filter(|e| {
                    inner_loop_configs
                        .get(&e.product_key)
                        .is_some_and(|c| c.stochastic.is_some())
                        && self
                            .products
                            .get(&e.product_key)
                            .and_then(|p| p.as_deferred_annuity())
                            .is_some_and(|a| a.template.as_variable().is_some())
                        && matches!(e.contract, ContractState::DeferredAnnuity { .. })
                })
                .count();
            if va_count > 0 {
                va_stoch_blocks += 1;
                total_va_policies += va_count;
            }
        }
        if va_stoch_blocks < 2 {
            return false;
        }
        if !parallel_blocks {
            return true;
        }
        (total_va_policies / va_stoch_blocks) < PARALLEL_PIPELINE_BLOCK_POLICIES
    }

    /// Pack all firing VA blocks at `alm_month` into one fused cross-block GPU
    /// dispatch (`run_va_nested_grouped`) per `(basis_name, scenario_key)` using
    /// persistent `GpuVaScenarioBuffer` handles (`#445`), storing per-block
    /// outputs in `self.precomputed_va_month` for O(1) lookup during Phase 5.
    ///
    /// When `parallel_blocks` is true, per-block policy packing and post-dispatch
    /// CTE / carry-seed allocation run in parallel across Rayon threads so host
    /// work scales with CPU cores rather than serializing in front of the GPU.
    pub(super) fn precompute_batched_va_reserves<'a, 'b>(
        &self,
        blocks: &'b [BlockState],
        alm_month: u32,
        econ: &MonthlyEconomicData,
        inner_loop_configs: &'b HashMap<String, InnerLoopConfig<'a>>,
        collector: &DiagnosticCollector,
        parallel_blocks: bool,
    ) {
        let scenario = self.scenario_state();
        if let Ok(mut guard) = scenario.precomputed_va_month.lock() {
            guard.clear();
        }
        if !self
            .reserve_dispatcher
            .as_ref()
            .is_some_and(|d| d.has_local_gpu())
            || self
                .full_mechanics_horizon_months
                .is_some_and(|h| alm_month <= h)
            || self.cte_aggregation_grouping == CteAggregationGrouping::ProductKey
        {
            return;
        }
        let started = std::time::Instant::now();
        let mut executed_any_firing = false;
        let va_greeks_cfg = self.active_va_greeks_config();
        let greeks_delta_mode = va_greeks_cfg.and_then(|c| c.delta_mode);

        // Collect distinct basis names from configured VA products (O(products), not O(policies)).
        let mut basis_names: Vec<String> = Vec::new();
        for (pkey, cfg) in inner_loop_configs {
            if cfg.stochastic.is_none() {
                continue;
            }
            let is_va = self
                .products
                .get(pkey)
                .and_then(|p| p.as_deferred_annuity())
                .is_some_and(|a| a.template.as_variable().is_some());
            if is_va {
                for v in &cfg.valuations {
                    if !basis_names.contains(&v.basis_name) {
                        basis_names.push(v.basis_name.clone());
                    }
                }
            }
        }
        if basis_names.is_empty() {
            return;
        }
        basis_names.sort();

        // Scan each block's VA eligibility once across all bases using the same
        // mixed-block / contract-state guard as single-block dispatch.
        let mut aborted_blocks: HashSet<String> = HashSet::new();
        let mut eligible_blocks: Vec<(&'b BlockState, Vec<(usize, &'b PolicyStateEntry)>)> =
            Vec::with_capacity(blocks.len());
        for block in blocks {
            match self.collect_va_block_eligibility(
                &block.policies,
                alm_month,
                inner_loop_configs,
                None,
            ) {
                ScreenedEligibility::Empty => {}
                ScreenedEligibility::Refused { .. } => {
                    aborted_blocks.insert(block.block_id.clone());
                }
                ScreenedEligibility::Eligible(v) => eligible_blocks.push((block, v)),
            }
        }
        if eligible_blocks.is_empty() {
            return;
        }

        let mut per_block_results: HashMap<String, PrecomputedVaBlockResult> = HashMap::new();
        let mut per_block_provenance: HashMap<String, Vec<(String, AggregateReserveProvenance)>> =
            HashMap::new();
        let mut per_block_truncations: HashMap<String, Vec<(String, u32, usize, u32)>> =
            HashMap::new();

        for basis_name in &basis_names {
            struct LocalPackedBlock<'b> {
                key: VaScenarioCacheKey,
                block_id: String,
                packed: PackedVaPolicyBatch<'b, 'b>,
            }
            enum PackBlockOutcome<'b> {
                NotApplicable,
                Aborted(String),
                Packed(Box<LocalPackedBlock<'b>>),
            }
            struct PackedBlock<'b> {
                block_id: String,
                va_policies: Vec<VaPolicyF64>,
                va_openings: Vec<VaPathStateF64>,
                va_policy_meta: Vec<VaGreeksPolicyMetaF64>,
                entries: Vec<(usize, &'b PolicyStateEntry, usize)>,
                cte_level: f64,
                fallback_disc: f64,
            }
            struct ScenarioBucket<'b> {
                stoch: &'b StochasticInnerConfig,
                fallback_disc: f64,
                mort_cell_map: HashMap<(&'b str, u32, Option<u32>), u16>,
                lapse_cell_map: HashMap<(&'b str, u32), u16>,
                mortality_table: Vec<f64>,
                lapse_table: Vec<f64>,
                blocks: Vec<PackedBlock<'b>>,
            }

            let pack_one_block = |(block, eligible): &(
                &'b BlockState,
                Vec<(usize, &'b PolicyStateEntry)>,
            )|
             -> PackBlockOutcome<'b> {
                if aborted_blocks.contains(&block.block_id) {
                    return PackBlockOutcome::NotApplicable;
                }
                match self.pack_va_policies_for_basis(
                    eligible,
                    basis_name,
                    &block.block_id,
                    alm_month,
                    inner_loop_configs,
                    collector,
                    false,
                    greeks_delta_mode,
                ) {
                    VaPackOutcome::Empty => PackBlockOutcome::NotApplicable,
                    VaPackOutcome::Aborted(_) => PackBlockOutcome::Aborted(block.block_id.clone()),
                    VaPackOutcome::Packed(packed) => {
                        let key = self.scenario_cache_key(
                            packed.stoch,
                            alm_month,
                            econ.factor_values,
                            econ.risk_free_rate,
                            packed.fallback_disc,
                        );
                        PackBlockOutcome::Packed(Box::new(LocalPackedBlock {
                            key,
                            block_id: block.block_id.clone(),
                            packed: *packed,
                        }))
                    }
                }
            };

            let outcomes: Vec<PackBlockOutcome<'_>> = if parallel_blocks {
                eligible_blocks.par_iter().map(pack_one_block).collect()
            } else {
                eligible_blocks.iter().map(pack_one_block).collect()
            };
            let mut packed_blocks: Vec<LocalPackedBlock<'_>> = Vec::new();
            for item in outcomes {
                match item {
                    PackBlockOutcome::NotApplicable => {}
                    PackBlockOutcome::Aborted(bid) => {
                        aborted_blocks.insert(bid);
                    }
                    PackBlockOutcome::Packed(blk) => packed_blocks.push(*blk),
                }
            }

            let stride = VA_TABLE_STRIDE_YEARS as usize;
            let mut bucket_keys: Vec<VaScenarioCacheKey> = Vec::new();
            let mut buckets: HashMap<VaScenarioCacheKey, ScenarioBucket<'_>> = HashMap::new();

            for item in packed_blocks {
                let mut local = item.packed;
                if local.truncated_count > 0 {
                    per_block_truncations
                        .entry(item.block_id.clone())
                        .or_default()
                        .push((
                            basis_name.clone(),
                            effective_va_inner_horizon(local.stoch),
                            local.truncated_count,
                            local.max_needed_months,
                        ));
                }
                let bucket = buckets.entry(item.key).or_insert_with(|| {
                    bucket_keys.push(item.key);
                    ScenarioBucket {
                        stoch: local.stoch,
                        fallback_disc: local.fallback_disc,
                        mort_cell_map: HashMap::new(),
                        lapse_cell_map: HashMap::new(),
                        mortality_table: Vec::new(),
                        lapse_table: Vec::new(),
                        blocks: Vec::new(),
                    }
                });

                let mut mort_remap: Vec<u16> = Vec::with_capacity(local.mort_keys.len());
                let mut needs_remap = false;
                for (local_idx, &mk) in local.mort_keys.iter().enumerate() {
                    let global_idx = if let Some(&g) = bucket.mort_cell_map.get(&mk) {
                        g
                    } else {
                        let g = bucket.mort_cell_map.len() as u16;
                        bucket.mort_cell_map.insert(mk, g);
                        let start = local_idx * stride;
                        bucket
                            .mortality_table
                            .extend_from_slice(&local.mortality_table[start..start + stride]);
                        g
                    };
                    if global_idx as usize != local_idx {
                        needs_remap = true;
                    }
                    mort_remap.push(global_idx);
                }

                let mut lapse_remap: Vec<u16> = Vec::with_capacity(local.lapse_keys.len());
                for (local_idx, &lk) in local.lapse_keys.iter().enumerate() {
                    let global_idx = if let Some(&g) = bucket.lapse_cell_map.get(&lk) {
                        g
                    } else {
                        let g = bucket.lapse_cell_map.len() as u16;
                        bucket.lapse_cell_map.insert(lk, g);
                        let start = local_idx * stride;
                        bucket
                            .lapse_table
                            .extend_from_slice(&local.lapse_table[start..start + stride]);
                        g
                    };
                    if global_idx as usize != local_idx {
                        needs_remap = true;
                    }
                    lapse_remap.push(global_idx);
                }

                if needs_remap {
                    for pol in &mut local.va_policies {
                        pol.set_table_cells(
                            mort_remap[pol.mort_cell_idx()],
                            lapse_remap[pol.lapse_cell_idx()],
                        );
                    }
                }

                bucket.blocks.push(PackedBlock {
                    block_id: item.block_id,
                    va_policies: local.va_policies,
                    va_openings: local.va_openings,
                    va_policy_meta: local.va_policy_meta,
                    entries: local.entries,
                    cte_level: local.stoch.cte_level,
                    fallback_disc: local.fallback_disc,
                });
            }

            for key in bucket_keys {
                let bucket = &buckets[&key];
                if bucket.blocks.is_empty() {
                    continue;
                }
                executed_any_firing = true;
                let (cached_scenarios, factor_source) = match self.resolve_va_inner_scenarios(
                    bucket.stoch,
                    alm_month,
                    econ.factor_values,
                    econ.risk_free_rate,
                    bucket.fallback_disc,
                    true,
                ) {
                    Ok(pair) => pair,
                    Err(e) => {
                        tracing::warn!(
                            month = alm_month,
                            basis = %basis_name,
                            blocks = bucket.blocks.len(),
                            error = %e,
                            "batched VA inner scenario generation failed; deferring blocks to single-block path for error diagnostics"
                        );
                        for blk in &bucket.blocks {
                            aborted_blocks.insert(blk.block_id.clone());
                        }
                        continue;
                    }
                };
                let first_block_id = bucket.blocks[0].block_id.as_str();
                record_va_factor_source_diagnostic(
                    collector,
                    first_block_id,
                    alm_month,
                    factor_source,
                    econ.risk_free_rate,
                );
                let batched_blocks = bucket.blocks.len();
                let num_scenarios = cached_scenarios.num_scenarios;
                type RawBatchedVaOut = (Vec<f64>, bool, f64, Option<VaBlockGreeks>);
                let raw_results: Vec<RawBatchedVaOut> = if let Some(vg_cfg) = va_greeks_cfg {
                    let groups: Vec<VaGreeksPolicyGroup<'_>> = bucket
                        .blocks
                        .iter()
                        .map(|b| VaGreeksPolicyGroup {
                            policies: &b.va_policies,
                            openings: &b.va_openings,
                            policy_meta: &b.va_policy_meta,
                        })
                        .collect();
                    match execute_va_greeks_groups(
                        &groups,
                        &cached_scenarios,
                        &bucket.mortality_table,
                        &bucket.lapse_table,
                        vg_cfg,
                        true,
                        collector,
                        first_block_id,
                        alm_month,
                        basis_name,
                        true,
                    ) {
                        Ok(results) => {
                            let mut out = Vec::with_capacity(bucket.blocks.len());
                            for (blk, mut r) in bucket.blocks.iter().zip(results) {
                                let mut bg = VaBlockGreeks::from_result(
                                    alm_month,
                                    &r,
                                    ReserveModelTier::SimplifiedKernel,
                                    ReserveModelTier::SimplifiedKernel,
                                    GreeksMethod::AdForward,
                                );
                                if vg_cfg.compute_krd
                                    && let Some(ref mut g) = bg
                                {
                                    let (pv_base, krds) = compute_va_block_krd_profile(
                                        &blk.va_policies,
                                        &blk.va_openings,
                                        &cached_scenarios,
                                        &bucket.mortality_table,
                                        &bucket.lapse_table,
                                        econ,
                                        blk.cte_level,
                                        collector,
                                        &blk.block_id,
                                        alm_month,
                                    );
                                    g.krd_profile = krds;
                                    g.krd_pv_base = pv_base;
                                    g.krd_covered_policies = blk.va_policies.len();
                                }
                                let pvs = std::mem::take(&mut r.switch_points[0].scenario_pvs);
                                out.push((pvs, r.used_gpu, r.elapsed_ms, bg));
                            }
                            out
                        }
                        Err(e) => {
                            tracing::warn!(
                                month = alm_month,
                                basis = %basis_name,
                                error = %e,
                                "batched VA Greeks refused; deferring to single-block path"
                            );
                            for blk in &bucket.blocks {
                                aborted_blocks.insert(blk.block_id.clone());
                            }
                            continue;
                        }
                    }
                } else {
                    let groups: Vec<VaPolicyGroup<'_>> = bucket
                        .blocks
                        .iter()
                        .map(|b| VaPolicyGroup {
                            policies: &b.va_policies,
                            openings: &b.va_openings,
                        })
                        .collect();
                    execute_va_nested_groups(
                        &groups,
                        &cached_scenarios,
                        &bucket.mortality_table,
                        &bucket.lapse_table,
                        true,
                        collector,
                        first_block_id,
                        alm_month,
                        basis_name,
                        true,
                    )
                    .into_iter()
                    .map(|mut r| {
                        let pvs = std::mem::take(&mut r.switch_points[0].scenario_pvs);
                        (pvs, r.used_gpu, r.elapsed_ms, None)
                    })
                    .collect()
                };
                self.caches
                    .va_batched_gpu_dispatches
                    .fetch_add(1, Ordering::Relaxed);

                let build_block_result = |(blk, (pvs, used_gpu, elapsed_ms, bg)): (
                    &PackedBlock<'_>,
                    RawBatchedVaOut,
                )| {
                    let finalized = finalize_va_group_reserve_from_pvs(
                        &blk.block_id,
                        alm_month,
                        basis_name,
                        &blk.entries,
                        &pvs,
                        used_gpu,
                        elapsed_ms,
                        blk.cte_level,
                        blk.fallback_disc,
                        num_scenarios,
                        factor_source,
                        Some(batched_blocks),
                    );
                    (blk.block_id.clone(), finalized, bg)
                };
                let finished: Vec<_> = if parallel_blocks {
                    bucket
                        .blocks
                        .par_iter()
                        .zip(raw_results.into_par_iter())
                        .map(build_block_result)
                        .collect()
                } else {
                    bucket
                        .blocks
                        .iter()
                        .zip(raw_results)
                        .map(build_block_result)
                        .collect()
                };

                let executor = self.dispatcher_name();
                for (block_id, finalized, block_greeks) in finished {
                    per_block_provenance
                        .entry(block_id.clone())
                        .or_default()
                        .push((
                            format!("{block_id}_m{alm_month}_{basis_name}_va"),
                            finalized.provenance,
                        ));
                    let slot = per_block_results.entry(block_id).or_insert_with(|| {
                        PrecomputedVaBlockResult {
                            pre_reserves: HashMap::new(),
                            outcome: StochasticDispatchOutcome::default(),
                            va_greeks: HashMap::new(),
                        }
                    });
                    *slot.pre_reserves.entry(basis_name.clone()).or_insert(0.0) +=
                        finalized.total_ag43_reserve;
                    if let Some(bg) = block_greeks {
                        slot.va_greeks
                            .entry(basis_name.clone())
                            .and_modify(|existing| existing.merge_subgroup(&bg))
                            .or_insert(bg);
                    }
                    // Every precomputed VA block ran `KernelId::VariableAnnuity`
                    // (GPU or IR CPU mirror), so tag `SimplifiedKernel` (A9).
                    slot.outcome.gpu_bases.insert(basis_name.clone());
                    let bucket = super::stochastic_dispatch::classify_execution(
                        true,
                        finalized.used_gpu,
                        cfg!(feature = "gpu"),
                        executor,
                    );
                    slot.outcome
                        .record_executed_basis(basis_name.clone(), bucket);
                    if slot.outcome.carry_seeds.is_empty() {
                        slot.outcome.carry_seeds = finalized.carry_seeds;
                    } else {
                        slot.outcome.carry_seeds.extend(finalized.carry_seeds);
                    }
                    if slot.outcome.dispatched_ids.is_empty() {
                        slot.outcome.dispatched_ids = finalized.dispatched_ids;
                    } else {
                        slot.outcome.dispatched_ids.extend(finalized.dispatched_ids);
                    }
                }
            }
        }

        // Remove any block that aborted on any basis so `dispatch_va_stochastic_reserves`
        // handles it cleanly and emits its all-or-nothing fallback diagnostics without
        // leaking partial provenance or duplicate truncation warnings.
        for bid in &aborted_blocks {
            per_block_results.remove(bid);
            per_block_provenance.remove(bid);
            per_block_truncations.remove(bid);
        }

        for (block_id, truncs) in per_block_truncations {
            for (basis_name, inner_horizon_months, truncated_count, max_needed_months) in truncs {
                record_va_horizon_truncation_diagnostic(
                    collector,
                    &block_id,
                    &basis_name,
                    alm_month,
                    inner_horizon_months,
                    truncated_count,
                    max_needed_months,
                );
            }
        }
        for (bid, entries) in per_block_provenance {
            self.record_provenance_entries(entries, collector, &bid, alm_month);
        }

        if let Ok(mut guard) = scenario.precomputed_va_month.lock() {
            *guard = per_block_results;
        }
        let elapsed_nanos = started.elapsed().as_nanos() as u64;
        scenario
            .reserve_nanos
            .fetch_add(elapsed_nanos, Ordering::Relaxed);
        let bucket = if executed_any_firing {
            &scenario.reserve_firing_nanos
        } else {
            &scenario.reserve_no_work_nanos
        };
        bucket.fetch_add(elapsed_nanos, Ordering::Relaxed);
    }

    fn scenario_cache_key(
        &self,
        stoch: &StochasticInnerConfig,
        alm_month: u32,
        outer_factors: Option<[f64; 3]>,
        outer_risk_free_rate: f64,
        fallback_disc: f64,
    ) -> VaScenarioCacheKey {
        let (initial_factors, _) =
            resolve_va_initial_factors(stoch, outer_factors, outer_risk_free_rate);
        let seed = va_inner_seed(
            stoch.seed,
            alm_month,
            self.current_outer_scenario_index(),
            self.va_common_random_numbers,
        );
        VaScenarioCacheKey {
            template_hash: hash_scenario_template(&stoch.scenario_template),
            num_scenarios: stoch.num_scenarios,
            max_inner_months: effective_va_inner_horizon(stoch),
            seed,
            initial_factors_bits: [
                initial_factors[0].to_bits(),
                initial_factors[1].to_bits(),
                initial_factors[2].to_bits(),
            ],
            fallback_disc_bits: fallback_disc.to_bits(),
        }
    }

    /// Resolve a cached [`CachedVaScenarioBatch`] for `(stoch, alm_month, factors,
    /// outer_risk_free_rate, fallback_disc)`, generating and inserting it at
    /// `effective_va_inner_horizon(stoch)` on cache miss (and pre-uploading a persistent
    /// [`GpuVaScenarioBuffer`] when `prefer_gpu` is true). Generation runs outside
    /// the cache lock so parallel blocks do not serialize while holding a write lock.
    fn resolve_va_inner_scenarios(
        &self,
        stoch: &StochasticInnerConfig,
        alm_month: u32,
        outer_factors: Option<[f64; 3]>,
        outer_risk_free_rate: f64,
        fallback_disc: f64,
        prefer_gpu: bool,
    ) -> Result<(Arc<CachedVaScenarioBatch>, VaInnerFactorSource), String> {
        let (initial_factors, factor_source) =
            resolve_va_initial_factors(stoch, outer_factors, outer_risk_free_rate);
        let max_inner_months = effective_va_inner_horizon(stoch);
        let seed = va_inner_seed(
            stoch.seed,
            alm_month,
            self.current_outer_scenario_index(),
            self.va_common_random_numbers,
        );
        let mut scen_cfg = stoch.scenario_template.clone();
        scen_cfg.num_scenarios = stoch.num_scenarios;
        scen_cfg.projection_months = max_inner_months;
        scen_cfg.seed = seed;
        scen_cfg.initial_factors = initial_factors;

        let key = self.scenario_cache_key(
            stoch,
            alm_month,
            outer_factors,
            outer_risk_free_rate,
            fallback_disc,
        );

        if let Ok(guard) = self.caches.va_scenario_cache.read()
            && let Some(hit) = guard.get(&key)
        {
            self.caches
                .va_scenario_cache_hits
                .fetch_add(1, Ordering::Relaxed);
            return Ok((hit, factor_source));
        }

        let is_risk_neutral_measure = scen_cfg.measure == Measure::RiskNeutral;
        let gbm_vol_meta = VaGbmVolMetadata::from_scenario_config(&scen_cfg);
        let scen_gen = ScenarioGenerator::new(scen_cfg)
            .map_err(|e| format!("ScenarioGenerator::new failed: {e}"))?;
        let generated = scen_gen.generate();
        let num_scenarios = generated.len();
        let (rn_returns, rn_disc, rn_rf, is_risk_neutral_gbm) = extract_va_scenario_matrices(
            &generated,
            max_inner_months as usize,
            fallback_disc,
            is_risk_neutral_measure,
        );
        let content_hash = va_scenario_content_hash(&rn_returns, &rn_disc);
        let gpu_buf = if prefer_gpu {
            upload_va_scenario_buffer_with_digest(
                &rn_returns,
                &rn_disc,
                num_scenarios,
                max_inner_months,
                Some(content_hash),
            )
        } else {
            None
        };
        let batch = Arc::new(CachedVaScenarioBatch {
            num_scenarios,
            max_inner_months,
            rn_returns,
            rn_disc,
            rn_rf,
            is_risk_neutral_gbm,
            gbm_vol_meta,
            content_hash,
            gpu_buf,
        });

        self.caches
            .va_scenario_cache_misses
            .fetch_add(1, Ordering::Relaxed);
        if let Ok(mut guard) = self.caches.va_scenario_cache.write() {
            Ok((guard.insert(key, batch), factor_source))
        } else {
            Ok((batch, factor_source))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;

    use actuarial_math::annuity::{
        BenefitBaseGrowth, DeferredAnnuityTemplate, FeeBasis, FeeFrequency, GmdbSpec, GmmbSpec,
        SeparateAccountOption, VaProductTemplate,
    };
    use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };
    use actuarial_math::policy_month::deferred_annuity::DeferredAnnuityState;
    use actuarial_math::scenario::{AssetClass, EquityParams, ScenarioConfig};
    use chrono::NaiveDate;
    use flexible_engine::inner_loop::{
        InnerLoopConfig, InnerLoopFrequency, InnerLoopValuation, StochasticInnerConfig,
    };
    use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState, VulReturnAssumption};

    use crate::alm::asset_model::{AssetModel, SimpleAssetModel};
    use crate::alm::credited_rate::{CreditedRateStrategy, PriorMonthEarned};
    use crate::alm::types::{
        AlmRunConfig, BlockState, ContractState, EconomicScenario, MonthlyEconomicData,
        PolicyStateEntry,
    };
    use crate::alm::{
        AlmOrchestrator, AlmParallelConfig, AssetPortfolio, BlockProduct,
        DeferredAnnuityBlockProduct,
    };

    struct VaTestFixture {
        orch: AlmOrchestrator,
        blocks: Vec<BlockState>,
        config: AlmRunConfig,
        asset_models: HashMap<String, Box<dyn AssetModel>>,
        strategies: HashMap<String, Box<dyn CreditedRateStrategy>>,
        mort: MortalityAssumptionSet,
        lapse: LapseTable,
        pkey: String,
    }

    fn test_va_fixture(projection_months: u32, gmmb_base_override: f64) -> VaTestFixture {
        let product_key = "VA_TEST_DBMB".to_string();
        let template = VaProductTemplate {
            product_code: product_key.clone(),
            me_rate: 0.0125,
            admin_rate: 0.0015,
            surrender_charge: vec![0.07, 0.06, 0.05],
            free_withdrawal_pct: 0.10,
            gmdb: Some(GmdbSpec::rop(0.0035)),
            glwb: None,
            gmab: None,
            gmmb: Some(GmmbSpec {
                fee_rate: 0.0050,
                fee_frequency: FeeFrequency::Monthly,
                fee_basis: FeeBasis::BenefitBase,
                growth: BenefitBaseGrowth::ReturnOfPremium,
                default_term_years: 5,
            }),
            gmib: None,
            rebalancing: Default::default(),
            options: vec![SeparateAccountOption {
                class: AssetClass::Equity,
                expense_annual: 0.0040,
                gross_return_annual: 0.06,
            }],
            default_allocation: HashMap::from([(AssetClass::Equity, 1.0)]),
        };
        let va = DeferredAnnuityBlockProduct::new(
            product_key.clone(),
            60,
            DeferredAnnuityTemplate::Variable(Box::new(template.clone())),
            HashMap::new(),
        );
        let mut products = HashMap::new();
        products.insert(
            product_key.clone(),
            Arc::new(BlockProduct::DeferredAnnuity(va)),
        );
        let orchestrator =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());

        let mut state = PolicyState::with_details(100_000.0, 100_000.0, 60);
        state.policy_month = 12;
        state.attained_age_months = 60 * 12 + 12;

        let da_state = DeferredAnnuityState {
            gmdb_base: gmmb_base_override,
            gmmb_base: gmmb_base_override,
            maturity_month: Some(60),
            ..Default::default()
        };

        let entry = PolicyStateEntry {
            policy_id: "VA_1".to_string(),
            state,
            product_key: product_key.clone(),
            product_id: product_key.clone(),
            overrides: PolicyOverrides {
                face_amount: 0.0,
                annual_premium: 0.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: NaiveDate::from_ymd_opt(2014, 1, 1).unwrap(),
            vul_returns: Some(VulReturnAssumption::Deterministic {
                allocations: template.default_allocation.clone(),
                returns: HashMap::from([(AssetClass::Equity, 0.06)]),
            }),
            contract: ContractState::DeferredAnnuity { state: da_state },
        };
        let blocks = vec![BlockState {
            block_id: "block_va".to_string(),
            asset_portfolio: AssetPortfolio::new(100_000.0),
            policies: vec![entry],
            credited_rates: BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        }];
        let econ = EconomicScenario {
            months: (0..=projection_months)
                .map(|m| MonthlyEconomicData {
                    month: m,
                    risk_free_rate: 0.03,
                    credit_spread: 0.005,
                    yield_curve: None,
                    factor_values: None,
                    derived: Vec::new(),
                    equity_return: None,
                })
                .collect(),
        };
        let config = AlmRunConfig {
            projection_months,
            seed_credited_rate: 0.03,
            economic_scenario: econ,
            projection_start_date: NaiveDate::from_ymd_opt(2015, 1, 1).unwrap(),
        };
        let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        asset_models.insert("block_va".to_string(), Box::new(SimpleAssetModel));
        let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        strategies.insert("block_va".to_string(), Box::new(PriorMonthEarned));

        let min_age = 20u32;
        let max_age = 120u32;
        let max_policy_year = 100u32;
        let mut mort_rates =
            Vec::with_capacity(((max_age - min_age + 1) * max_policy_year) as usize);
        for issue_age in min_age..=max_age {
            for yr in 1..=max_policy_year {
                let attained = issue_age + yr - 1;
                let q = (0.001 * 1.05_f64.powi(attained as i32 - 20)).min(1.0);
                mort_rates.push(q);
            }
        }
        let mort_table = MortalityTable::new(mort_rates, min_age, max_age, max_policy_year, 0);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&mort_table, &[]);
        let mortality = MortalityAssumptionSet::new(precomputed);
        let lapse = LapseTable::new_simple(
            vec![0.02; 40],
            LapseMetadata::new(
                "TEST_LAPSE".into(),
                "Unit Test".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            40,
        )
        .unwrap();

        VaTestFixture {
            orch: orchestrator,
            blocks,
            config,
            asset_models,
            strategies,
            mort: mortality,
            lapse,
            pkey: product_key,
        }
    }

    fn test_rn_stochastic_config(cte_level: f64) -> StochasticInnerConfig {
        let mut template = ScenarioConfig::goes_style_prescribed();
        template.num_scenarios = 16;
        template.projection_months = 60;
        template.equity = Some(EquityParams {
            mu: 0.03,
            sigma: 0.22,
            initial_value: 1.0,
            correlation_with_factors: [-0.2, 0.0, 0.0],
        });
        StochasticInnerConfig {
            scenario_template: template,
            num_scenarios: 16,
            cte_level,
            seed: 2026,
        }
    }

    #[test]
    fn va_stochastic_monthly_inner_loop_produces_ag43_reserve_above_av_and_monotonic_cte() {
        let VaTestFixture {
            orch,
            blocks: mut blocks_70,
            config,
            asset_models,
            strategies,
            mort,
            lapse,
            pkey,
        } = test_va_fixture(6, 150_000.0);
        let mut blocks_90 = blocks_70.clone();

        let assumptions = FlexibleAssumptions::new(&mort, 0.03)
            .with_lapse(&lapse)
            .with_discount_rate(0.03)
            .with_max_months(60);
        let mut assumptions_by_product = HashMap::new();
        assumptions_by_product.insert(pkey.clone(), assumptions.clone());

        let build_il = |cte_level: f64| {
            let mut m = HashMap::new();
            m.insert(
                pkey.clone(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "ag43_cte".to_string(),
                        assumptions: assumptions.clone(),
                        reserve_fn: Arc::new(|_| 0.0),
                        premium_per_payment: None,
                        floor_at_zero: true,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    }],
                    frequency: InnerLoopFrequency::Monthly,
                    stochastic: Some(test_rn_stochastic_config(cte_level)),
                },
            );
            m
        };

        let il_70 = build_il(0.70);
        let il_90 = build_il(0.90);

        let res_70 = orch.run(
            &mut blocks_70,
            &config,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&il_70),
            None,
        );
        let res_90 = orch.run(
            &mut blocks_90,
            &config,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&il_90),
            None,
        );

        let months_70 = &res_70.block_results["block_va"];
        let months_90 = &res_90.block_results["block_va"];
        assert_eq!(months_70.len(), 7);
        for (m70, m90) in months_70.iter().zip(months_90.iter()) {
            let r70 = *m70
                .total_reserves
                .get("ag43_cte")
                .expect("ag43_cte present");
            let r90 = *m90
                .total_reserves
                .get("ag43_cte")
                .expect("ag43_cte present");
            assert!(r70.is_finite() && r90.is_finite());
            // Deep in-the-money GMMB ($150k guarantee vs $100k AV) produces strictly positive GPVAD.
            assert!(
                r70 > m70.total_account_value * 1.10,
                "month {}: expected AG43 CTE70 ({r70:.2}) > 1.10 * AV ({:.2})",
                m70.month,
                m70.total_account_value
            );
            // Higher CTE level must be >= lower CTE level.
            assert!(
                r90 + 1e-6 >= r70,
                "month {}: expected CTE90 ({r90:.2}) >= CTE70 ({r70:.2})",
                m70.month
            );
        }
    }

    #[test]
    fn va_stochastic_window_then_anniversary_carries_flat_without_dropping_to_zero() {
        let VaTestFixture {
            orch,
            mut blocks,
            config,
            asset_models,
            strategies,
            mort,
            lapse,
            pkey,
        } = test_va_fixture(14, 140_000.0);

        let assumptions = FlexibleAssumptions::new(&mort, 0.03)
            .with_lapse(&lapse)
            .with_discount_rate(0.03)
            .with_max_months(60);
        let mut assumptions_by_product = HashMap::new();
        assumptions_by_product.insert(pkey.clone(), assumptions.clone());

        let mut il = HashMap::new();
        il.insert(
            pkey.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "ag43_cte70".to_string(),
                    assumptions: assumptions.clone(),
                    reserve_fn: Arc::new(|_| 0.0),
                    premium_per_payment: None,
                    floor_at_zero: true,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::WindowThenAnniversary { monthly_until: 3 },
                stochastic: Some(test_rn_stochastic_config(0.70)),
            },
        );

        let res = orch.run(
            &mut blocks,
            &config,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&il),
            None,
        );
        let months = &res.block_results["block_va"];
        assert_eq!(months.len(), 15);
        for m in months {
            let r = *m
                .total_reserves
                .get("ag43_cte70")
                .expect("ag43_cte70 present on every month including carried months");
            assert!(
                r > 50_000.0,
                "month {}: carried VA AG43 reserve must stay strictly positive, got {r:.2}",
                m.month
            );
        }
    }

    #[test]
    fn va_deterministic_without_inner_loop_config_leaves_reserves_untouched() {
        let VaTestFixture {
            orch,
            mut blocks,
            config,
            asset_models,
            strategies,
            mort,
            lapse,
            pkey,
        } = test_va_fixture(4, 140_000.0);
        let assumptions = FlexibleAssumptions::new(&mort, 0.03).with_lapse(&lapse);
        let mut assumptions_by_product = HashMap::new();
        assumptions_by_product.insert(pkey, assumptions);

        let res = orch.run(
            &mut blocks,
            &config,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            None,
            None,
        );
        for m in &res.block_results["block_va"] {
            assert!(
                !m.total_reserves.contains_key("ag43_cte70"),
                "deterministic VA run without inner_loop must not populate ag43_cte70"
            );
        }
    }

    #[test]
    fn va_scenario_cache_reuses_across_blocks_and_scenarios_bit_identically() {
        use actuarial_math::scenario::generator::{GeneratedMonth, GeneratedScenario};

        use crate::alm::scenario_runner::{ScenarioRunConfig, ScenarioRunner};

        let VaTestFixture {
            orch,
            blocks,
            config,
            mut asset_models,
            mut strategies,
            mort,
            lapse,
            pkey,
        } = test_va_fixture(3, 150_000.0);

        // Two identical VA blocks with distinct block IDs to exercise cross-block reuse.
        let mut block_b = blocks[0].clone();
        block_b.block_id = "block_va_b".to_string();
        block_b.policies[0].policy_id = "VA_2".to_string();
        asset_models.insert("block_va_b".to_string(), Box::new(SimpleAssetModel));
        strategies.insert("block_va_b".to_string(), Box::new(PriorMonthEarned));
        let two_blocks = vec![blocks[0].clone(), block_b];

        let assumptions = FlexibleAssumptions::new(&mort, 0.03)
            .with_lapse(&lapse)
            .with_discount_rate(0.03)
            .with_max_months(60);
        let mut assumptions_by_product = HashMap::new();
        assumptions_by_product.insert(pkey.clone(), assumptions.clone());

        let mut il = HashMap::new();
        il.insert(
            pkey.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "ag43_cte70".to_string(),
                    assumptions: assumptions.clone(),
                    reserve_fn: Arc::new(|_| 0.0),
                    premium_per_payment: None,
                    floor_at_zero: true,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Monthly,
                stochastic: Some(test_rn_stochastic_config(0.70)),
            },
        );

        let make_outer = |idx: u32, eq_r: f64| GeneratedScenario {
            scenario_index: idx,
            months: (0..=3)
                .map(|m| GeneratedMonth {
                    month: m,
                    risk_free_rate: 0.03,
                    credit_spread: 0.005,
                    yield_curve: vec![(12, 0.03), (120, 0.035)],
                    equity_return: Some(eq_r),
                    asset_class_returns: None,
                    factor_values: [0.0, 0.0, 0.0],
                    derived: Vec::new(),
                })
                .collect(),
        };
        let outer_scenarios = vec![make_outer(0, -0.02), make_outer(1, 0.03)];
        let run_cfg = ScenarioRunConfig {
            projection_months: 3,
            seed_credited_rate: 0.03,
            projection_start_date: config.projection_start_date,
        };

        // 2 outer scenarios × 4 months (0..=3) × 2 blocks = 16 dispatches.
        // Default `va_common_random_numbers = false` (B2): distinct outer scenarios
        // get independent inner RNG streams -> 8 misses (2 outer × 4 months) and
        // 8 hits across the 2 blocks within each (outer, month).
        let cached_res = ScenarioRunner::run(
            &outer_scenarios,
            &run_cfg,
            &two_blocks,
            &orch,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&il),
            None,
        );
        let (hits, misses) = orch.va_scenario_cache_stats();
        assert_eq!(
            misses, 8,
            "expected 1 CIR miss per (outer_scenario, month) = 2 × 4 = 8 under independent seeding"
        );
        assert_eq!(
            hits, 8,
            "expected 8 cache hits across the 2 blocks within each (outer_scenario, month)"
        );

        // Opt-in CRN (`with_va_common_random_numbers(true)`): outer scenarios share
        // the same seed + zero factor_values -> 4 misses (one per month) and 12 hits.
        let crn_orch = AlmOrchestrator::with_parallel_config(
            orch.products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_va_common_random_numbers(true);
        let _crn_res = ScenarioRunner::run(
            &outer_scenarios,
            &run_cfg,
            &two_blocks,
            &crn_orch,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&il),
            None,
        );
        assert_eq!(
            crn_orch.va_scenario_cache_stats(),
            (12, 4),
            "expected 12 hits and 4 misses when Common Random Numbers is explicitly enabled"
        );

        // Compare against fresh uncached single-block execution for exact bit-identity.
        orch.reset_run_state();
        assert_eq!(orch.va_scenario_cache_stats(), (0, 0));
        let fresh_res = ScenarioRunner::run(
            &outer_scenarios[..1],
            &run_cfg,
            &two_blocks[..1],
            &orch,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&il),
            None,
        );
        for (m_cached, m_fresh) in cached_res.scenario_results[0].1.block_results["block_va"]
            .iter()
            .zip(fresh_res.scenario_results[0].1.block_results["block_va"].iter())
        {
            assert_eq!(
                m_cached.total_reserves["ag43_cte70"].to_bits(),
                m_fresh.total_reserves["ag43_cte70"].to_bits(),
                "month {}: cached VA reserve must be bit-identical to uncached",
                m_cached.month
            );
        }
    }

    #[test]
    fn va_scenario_cache_respects_distinct_outer_cir_factors_and_bounds_capacity() {
        let VaTestFixture { orch, .. } = test_va_fixture(1, 140_000.0);
        let stoch = test_rn_stochastic_config(0.70);

        let (b1, src1) = orch
            .resolve_va_inner_scenarios(&stoch, 0, Some([0.02, 0.01, 0.005]), 0.03, 0.03, false)
            .expect("first factor state");
        let (b2, src2) = orch
            .resolve_va_inner_scenarios(&stoch, 0, Some([0.05, 0.01, 0.005]), 0.03, 0.03, false)
            .expect("second factor state");
        assert_eq!(src1, super::VaInnerFactorSource::OuterCirFactors);
        assert_eq!(src2, super::VaInnerFactorSource::OuterCirFactors);
        assert!(
            !Arc::ptr_eq(&b1, &b2),
            "distinct outer CIR factors must not collide in va_scenario_cache"
        );
        assert_ne!(
            b1.rn_disc[12].to_bits(),
            b2.rn_disc[12].to_bits(),
            "distinct outer CIR factors must produce distinct inner discount paths"
        );

        // Option A: factor-less outer scenarios with distinct risk_free_rate must
        // scale initial CIR factors and produce distinct inner discount paths.
        let (rf_lo, src_lo) = orch
            .resolve_va_inner_scenarios(&stoch, 0, None, 0.015, 0.03, false)
            .expect("low outer rf");
        let (rf_hi, src_hi) = orch
            .resolve_va_inner_scenarios(&stoch, 0, None, 0.065, 0.03, false)
            .expect("high outer rf");
        assert_eq!(src_lo, super::VaInnerFactorSource::ScaledFromOuterRf);
        assert_eq!(src_hi, super::VaInnerFactorSource::ScaledFromOuterRf);
        assert!(
            !Arc::ptr_eq(&rf_lo, &rf_hi),
            "distinct outer risk_free_rates must not collide in va_scenario_cache"
        );
        assert!(
            rf_lo.rn_disc[12] > rf_hi.rn_disc[12],
            "higher outer risk_free_rate must yield steeper inner discounting"
        );

        // Insert more than VA_SCENARIO_CACHE_MAX_ENTRIES distinct entries and verify cap.
        for m in 1..=(super::VA_SCENARIO_CACHE_MAX_ENTRIES as u32 + 8) {
            orch.resolve_va_inner_scenarios(&stoch, m, None, 0.03, 0.03, false)
                .expect("bounded cache insert");
        }
        let cache_len = orch.caches.va_scenario_cache.read().unwrap().len();
        assert_eq!(
            cache_len,
            super::VA_SCENARIO_CACHE_MAX_ENTRIES,
            "va_scenario_cache must stay bounded at VA_SCENARIO_CACHE_MAX_ENTRIES"
        );
    }

    #[test]
    fn va_multi_block_batched_dispatch_matches_per_block_bit_identically() {
        use actuarial_math::scenario::generator::{GeneratedMonth, GeneratedScenario};

        use crate::alm::reserve_dispatch::LocalDispatcher;
        use crate::alm::scenario_runner::{ScenarioRunConfig, ScenarioRunner};

        let VaTestFixture {
            orch: unbatched_orch,
            blocks,
            config,
            mut asset_models,
            mut strategies,
            mort,
            lapse,
            pkey,
        } = test_va_fixture(3, 150_000.0);

        // Build 3 heterogeneous VA blocks (distinct GMMB bases and policy counts)
        // so cross-block grouping has to demux per-block results cleanly.
        let mut block_a = blocks[0].clone();
        block_a.block_id = "block_va_a".to_string();

        let mut block_b = blocks[0].clone();
        block_b.block_id = "block_va_b".to_string();
        block_b.policies[0].policy_id = "VA_B1".to_string();
        if let ContractState::DeferredAnnuity { ref mut state } = block_b.policies[0].contract {
            state.gmdb_base = 180_000.0;
            state.gmmb_base = 180_000.0;
        }
        let mut b2 = block_b.policies[0].clone();
        b2.policy_id = "VA_B2".to_string();
        b2.state.account_value = 92_000.0;
        block_b.policies.push(b2);

        let mut block_c = blocks[0].clone();
        block_c.block_id = "block_va_c".to_string();
        block_c.policies[0].policy_id = "VA_C1".to_string();
        if let ContractState::DeferredAnnuity { ref mut state } = block_c.policies[0].contract {
            state.gmdb_base = 120_000.0;
            state.gmmb_base = 120_000.0;
        }

        for id in ["block_va_a", "block_va_b", "block_va_c"] {
            asset_models.insert(id.to_string(), Box::new(SimpleAssetModel));
            strategies.insert(id.to_string(), Box::new(PriorMonthEarned));
        }
        let three_blocks = vec![block_a, block_b, block_c];

        let assumptions = FlexibleAssumptions::new(&mort, 0.03)
            .with_lapse(&lapse)
            .with_discount_rate(0.03)
            .with_max_months(60);
        let mut assumptions_by_product = HashMap::new();
        assumptions_by_product.insert(pkey.clone(), assumptions.clone());

        let mut il = HashMap::new();
        il.insert(
            pkey.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "ag43_cte70".to_string(),
                    assumptions: assumptions.clone(),
                    reserve_fn: Arc::new(|_| 0.0),
                    premium_per_payment: None,
                    floor_at_zero: true,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Monthly,
                stochastic: Some(test_rn_stochastic_config(0.70)),
            },
        );

        let make_outer = |idx: u32, eq_r: f64| GeneratedScenario {
            scenario_index: idx,
            months: (0..=3)
                .map(|m| GeneratedMonth {
                    month: m,
                    risk_free_rate: 0.03,
                    credit_spread: 0.005,
                    yield_curve: vec![(12, 0.03), (120, 0.035)],
                    equity_return: Some(eq_r),
                    asset_class_returns: None,
                    factor_values: [0.0, 0.0, 0.0],
                    derived: Vec::new(),
                })
                .collect(),
        };
        let outer_scenarios = vec![make_outer(0, -0.02), make_outer(1, 0.03)];
        let run_cfg = ScenarioRunConfig {
            projection_months: 3,
            seed_credited_rate: 0.03,
            projection_start_date: config.projection_start_date,
        };

        // 1. Reference unbatched run (no reserve_dispatcher -> per-block CPU).
        let ref_res = ScenarioRunner::run(
            &outer_scenarios,
            &run_cfg,
            &three_blocks,
            &unbatched_orch,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&il),
            None,
        );
        assert_eq!(unbatched_orch.va_batched_gpu_dispatch_count(), 0);

        // 2. Batched run (LocalDispatcher attached -> 1 fused grouped dispatch
        //    per month across all 3 blocks: 2 scenarios × 4 months = 8 dispatches,
        //    NOT 24!).
        let batched_orch = AlmOrchestrator::with_parallel_config(
            unbatched_orch.products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_reserve_dispatcher(Arc::new(
            LocalDispatcher::with_worker_id("test-local").with_use_gpu(true),
        ));

        let batched_res = ScenarioRunner::run(
            &outer_scenarios,
            &run_cfg,
            &three_blocks,
            &batched_orch,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&il),
            None,
        );
        assert_eq!(
            batched_orch.va_batched_gpu_dispatch_count(),
            8,
            "expected 1 fused cross-block VA dispatch per month (2 scenarios × 4 months = 8)"
        );
        // Scenario cache under default independent outer seeding (B2): 1 fused lookup
        // per (outer_scenario, month) = 8 misses, 0 cross-outer hits.
        assert_eq!(batched_orch.va_scenario_cache_stats(), (0, 8));

        // Verify parity across every scenario, block, and month.
        for scen_i in 0..outer_scenarios.len() {
            for block_id in ["block_va_a", "block_va_b", "block_va_c"] {
                let ref_months = &ref_res.scenario_results[scen_i].1.block_results[block_id];
                let bat_months = &batched_res.scenario_results[scen_i].1.block_results[block_id];
                assert_eq!(ref_months.len(), bat_months.len());
                for (rm, bm) in ref_months.iter().zip(bat_months.iter()) {
                    let rv = rm.total_reserves["ag43_cte70"];
                    let bv = bm.total_reserves["ag43_cte70"];
                    #[cfg(not(feature = "gpu"))]
                    assert_eq!(
                        bv.to_bits(),
                        rv.to_bits(),
                        "scen {scen_i} {block_id} month {}: CPU batched reserve must be bit-identical",
                        rm.month
                    );
                    #[cfg(feature = "gpu")]
                    {
                        let rel = (bv - rv).abs() / rv.abs().max(1.0);
                        assert!(
                            rel < 1e-4,
                            "scen {scen_i} {block_id} month {}: GPU batched={bv:.4} vs ref={rv:.4} (rel={rel:.3e})",
                            rm.month
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn va_carry_months_single_block_vs_batched_are_bit_identical() {
        use crate::alm::AlmParallelConfig;
        use crate::alm::reserve_dispatch::LocalDispatcher;
        use crate::alm::scenario_runner::{ScenarioRunConfig, ScenarioRunner};
        use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};

        // Horizon 4 with WindowThenAnniversary { monthly_until: 1 } fires at
        // months 0 and 1, then CARRIES reserves through months 2, 3, 4.
        // Single-block and cross-block batched paths must use the exact same
        // monthly compounding formula and AV/inforce weighting so carried
        // reserves match across carry months!
        let VaTestFixture {
            orch: base_orch,
            blocks: base_blocks,
            config,
            mort,
            lapse,
            pkey,
            ..
        } = test_va_fixture(4, 150_000.0);

        let mut two_blocks = Vec::new();
        for (i, id) in ["block_carry_a", "block_carry_b"].iter().enumerate() {
            let mut b = base_blocks[0].clone();
            b.block_id = (*id).to_string();
            for (p_idx, pol) in b.policies.iter_mut().enumerate() {
                pol.policy_id = format!("CARRY_{i}_{p_idx}");
            }
            two_blocks.push(b);
        }

        let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        for id in ["block_carry_a", "block_carry_b"] {
            asset_models.insert(id.to_string(), Box::new(SimpleAssetModel));
            strategies.insert(id.to_string(), Box::new(PriorMonthEarned));
        }

        let assumptions = FlexibleAssumptions::new(&mort, 0.03)
            .with_lapse(&lapse)
            .with_discount_rate(0.06) // non-trivial rate where (1+r)^(1/12)-1 != r/12
            .with_max_months(60);
        let mut assumptions_by_product = HashMap::new();
        assumptions_by_product.insert(pkey.clone(), assumptions.clone());

        let mut il = HashMap::new();
        il.insert(
            pkey.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "ag43_cte70".to_string(),
                    assumptions: assumptions.clone(),
                    reserve_fn: Arc::new(|_| 0.0),
                    premium_per_payment: None,
                    floor_at_zero: true,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::WindowThenAnniversary { monthly_until: 1 },
                stochastic: Some(test_rn_stochastic_config(0.70)),
            },
        );

        let outer_scenarios = vec![GeneratedScenario {
            scenario_index: 0,
            months: (0..=4)
                .map(|m| GeneratedMonth {
                    month: m,
                    risk_free_rate: 0.04,
                    credit_spread: 0.005,
                    yield_curve: vec![(12, 0.04), (120, 0.045)],
                    equity_return: Some(-0.015),
                    asset_class_returns: None,
                    factor_values: [0.02, 0.01, 0.005],
                    derived: Vec::new(),
                })
                .collect(),
        }];
        let run_cfg = ScenarioRunConfig {
            projection_months: 4,
            seed_credited_rate: 0.03,
            projection_start_date: config.projection_start_date,
        };

        let unbatched_orch = AlmOrchestrator::with_parallel_config(
            base_orch.products.clone(),
            AlmParallelConfig::sequential(),
        );
        let batched_orch = AlmOrchestrator::with_parallel_config(
            base_orch.products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_reserve_dispatcher(Arc::new(
            LocalDispatcher::with_worker_id("test-carry").with_use_gpu(true),
        ));

        let ref_res = ScenarioRunner::run(
            &outer_scenarios,
            &run_cfg,
            &two_blocks,
            &unbatched_orch,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&il),
            None,
        );
        let bat_res = ScenarioRunner::run(
            &outer_scenarios,
            &run_cfg,
            &two_blocks,
            &batched_orch,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            Some(&il),
            None,
        );

        // Only months 0 and 1 fired (2 batched dispatches); months 2, 3, 4 carried.
        assert_eq!(batched_orch.va_batched_gpu_dispatch_count(), 2);

        for block_id in ["block_carry_a", "block_carry_b"] {
            let ref_m = &ref_res.scenario_results[0].1.block_results[block_id];
            let bat_m = &bat_res.scenario_results[0].1.block_results[block_id];
            assert_eq!(ref_m.len(), 5);
            for (rm, bm) in ref_m.iter().zip(bat_m.iter()) {
                let rv = rm.total_reserves["ag43_cte70"];
                let bv = bm.total_reserves["ag43_cte70"];
                #[cfg(not(feature = "gpu"))]
                assert_eq!(
                    bv.to_bits(),
                    rv.to_bits(),
                    "{block_id} month {}: carried VA reserve must match single-block to the bit \
                     (batched={bv:.6}, ref={rv:.6})",
                    rm.month
                );
                #[cfg(feature = "gpu")]
                {
                    let rel = (bv - rv).abs() / rv.abs().max(1.0);
                    assert!(
                        rel < 1e-4,
                        "{block_id} month {}: carried VA reserve drift (batched={bv:.4}, ref={rv:.4}, rel={rel:.3e})",
                        rm.month
                    );
                }
            }
        }
    }

    #[test]
    fn va_factorless_outer_anchors_to_outer_rf_and_records_diagnostic() {
        // Two runs whose outer scenarios carry NO latent CIR factors (`factor_values: None`)
        // but distinct outer risk-free rates (1.5% vs 7.5%). Under Option A, VA inner
        // CIR factors are synthesized from `outer_rf`, so the two runs MUST produce
        // distinct AG 43 reserves AND record `inner_factor_source=scaled_from_outer_rf`.
        let run_at_rf = |rf: f64| {
            let VaTestFixture {
                orch,
                mut blocks,
                mut config,
                asset_models,
                strategies,
                mort,
                lapse,
                pkey,
            } = test_va_fixture(1, 150_000.0);
            for m in &mut config.economic_scenario.months {
                m.factor_values = None;
                m.risk_free_rate = rf;
            }
            let assumptions = FlexibleAssumptions::new(&mort, 0.03)
                .with_lapse(&lapse)
                .with_discount_rate(0.03)
                .with_max_months(60);
            let mut assumptions_by_product = HashMap::new();
            assumptions_by_product.insert(pkey.clone(), assumptions.clone());
            let mut il = HashMap::new();
            il.insert(
                pkey.clone(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "ag43_cte".to_string(),
                        assumptions: assumptions.clone(),
                        reserve_fn: Arc::new(|_| 0.0),
                        premium_per_payment: None,
                        floor_at_zero: true,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    }],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(test_rn_stochastic_config(0.70)),
                },
            );
            let res = orch.run(
                &mut blocks,
                &config,
                &asset_models,
                &strategies,
                &assumptions_by_product,
                Some(&il),
                None,
            );
            let r0 = res.block_results["block_va"][0].total_reserves["ag43_cte"];
            let has_diag = res
                .diagnostics
                .iter()
                .any(|d| d.message.contains("scaled_from_outer_rf"));
            (r0, has_diag)
        };

        let (res_low_rf, diag_low) = run_at_rf(0.015);
        let (res_high_rf, diag_high) = run_at_rf(0.075);

        assert!(
            diag_low && diag_high,
            "factorless outer runs must record inner_factor_source=scaled_from_outer_rf diagnostic"
        );
        assert!(
            (res_low_rf - res_high_rf).abs() > 100.0,
            "higher outer risk_free_rate must shift VA inner discount curve and reserve: \
             low_rf={res_low_rf:.2}, high_rf={res_high_rf:.2}"
        );
        assert!(
            res_low_rf > res_high_rf,
            "lower discount rate (1.5%) must yield higher VA reserve than higher rate (7.5%): \
             low_rf={res_low_rf:.2}, high_rf={res_high_rf:.2}"
        );
    }

    #[test]
    fn va_lifetime_glwb_honors_extended_horizon_and_warns_when_truncated() {
        use crate::diagnostics::DiagnosticCategory;
        use actuarial_math::annuity::{GlwbSpec, RebalancingCadence};
        use actuarial_math::policy_month::deferred_annuity::{CreditState, DeferredAnnuityState};

        // 55-year-old Lifetime GLWB (issue_age >= for_life_min_age, finite_balance = false)
        // already depleted / low AV with active lifetime GWB withdrawals so lifetime
        // payments continue well past year 30 (age 85..100+).
        let product_key = "VA_LIFETIME_GLWB_M_NS_55".to_string();
        let template = VaProductTemplate {
            product_code: "VA_LIFETIME_GLWB".to_string(),
            me_rate: 0.01,
            admin_rate: 0.002,
            surrender_charge: vec![0.0; 10],
            free_withdrawal_pct: 0.10,
            options: vec![SeparateAccountOption {
                class: AssetClass::Equity,
                expense_annual: 0.005,
                gross_return_annual: 0.03,
            }],
            default_allocation: HashMap::from([(AssetClass::Equity, 1.0)]),
            gmdb: None,
            glwb: Some(GlwbSpec {
                growth: BenefitBaseGrowth::ReturnOfPremium,
                withdrawal_start_age: 55,
                gawa_grid: vec![(0, 0.06)],
                fee_rate: 0.01,
                fee_basis: FeeBasis::BenefitBase,
                fee_frequency: FeeFrequency::Monthly,
                for_life_min_age: 50,
                finite_balance: false,
            }),
            gmab: None,
            gmmb: None,
            gmib: None,
            rebalancing: RebalancingCadence::Monthly,
        };
        let product = BlockProduct::DeferredAnnuity(DeferredAnnuityBlockProduct::new(
            "VA_LIFETIME_GLWB".to_string(),
            55,
            DeferredAnnuityTemplate::Variable(Box::new(template)),
            HashMap::new(),
        ));
        let mut products = HashMap::new();
        products.insert(product_key.clone(), Arc::new(product));

        let min_age = 20u32;
        let max_age = 120u32;
        let max_policy_year = 100u32;
        let mut mort_rates =
            Vec::with_capacity(((max_age - min_age + 1) * max_policy_year) as usize);
        for issue_age in min_age..=max_age {
            for yr in 1..=max_policy_year {
                let attained = issue_age + yr - 1;
                let q = (0.0005 * 1.04_f64.powi(attained as i32 - 20)).min(0.5);
                mort_rates.push(q);
            }
        }
        let mort_table = MortalityTable::new(mort_rates, min_age, max_age, max_policy_year, 0);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&mort_table, &[]);
        let mort = MortalityAssumptionSet::new(precomputed);
        let lapse = LapseTable::new_simple(
            vec![0.0; 40],
            LapseMetadata::new(
                "ZERO_LAPSE".into(),
                "Unit Test".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            40,
        )
        .unwrap();

        let run_with_horizon = |proj_months: u32| {
            let orch = AlmOrchestrator::new(products.clone());
            let start_date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
            let mut state = PolicyState::with_details(10_000.0, 100_000.0, 55);
            state.policy_month = 1;
            state.attained_age_months = 55 * 12;
            let da_state = DeferredAnnuityState {
                account_value: 10_000.0,
                gwb: 200_000.0,
                initial_gwb_base: 200_000.0,
                gawa_pct: 0.06,
                gawa: 12_000.0,
                gawa_remaining: 12_000.0,
                has_withdrawn: true,
                credit: CreditState::SeparateAccount {
                    subaccounts: vec![10_000.0],
                },
                ..Default::default()
            };
            let mut blocks = vec![BlockState {
                block_id: "block_glwb".to_string(),
                asset_portfolio: AssetPortfolio::new(10_000.0),
                policies: vec![PolicyStateEntry {
                    policy_id: "GLWB_LIFE_1".to_string(),
                    state,
                    product_key: product_key.clone(),
                    product_id: "VA_LIFETIME_GLWB".to_string(),
                    overrides: PolicyOverrides {
                        face_amount: 100_000.0,
                        annual_premium: 0.0,
                        premium_mode: None,
                        minimum_monthly_premium: None,
                    },
                    issue_date: start_date,
                    vul_returns: Some(VulReturnAssumption::Deterministic {
                        allocations: HashMap::from([(AssetClass::Equity, 1.0)]),
                        returns: HashMap::from([(AssetClass::Equity, 0.03)]),
                    }),
                    contract: ContractState::DeferredAnnuity { state: da_state },
                }],
                credited_rates: BTreeMap::new(),
                earned_rate_history: Vec::new(),
                credited_rate_histories: BTreeMap::new(),
                credited_rate_history: Vec::new(),
                month_results: Vec::new(),
                dividend_scales: BTreeMap::new(),
            }];
            let econ = EconomicScenario {
                months: (0..=1)
                    .map(|m| MonthlyEconomicData {
                        month: m,
                        risk_free_rate: 0.03,
                        credit_spread: 0.005,
                        yield_curve: None,
                        factor_values: Some([0.015, 0.01, 0.005]),
                        derived: Vec::new(),
                        equity_return: None,
                    })
                    .collect(),
            };
            let config = AlmRunConfig {
                projection_months: 1,
                seed_credited_rate: 0.03,
                economic_scenario: econ,
                projection_start_date: start_date,
            };
            let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
            asset_models.insert("block_glwb".to_string(), Box::new(SimpleAssetModel));
            let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
            strategies.insert("block_glwb".to_string(), Box::new(PriorMonthEarned));

            let assumptions = FlexibleAssumptions::new(&mort, 0.03)
                .with_lapse(&lapse)
                .with_discount_rate(0.03)
                .with_max_months(proj_months);
            let mut assumptions_by_product = HashMap::new();
            assumptions_by_product.insert(product_key.clone(), assumptions.clone());

            let mut stoch = test_rn_stochastic_config(0.70);
            stoch.scenario_template.projection_months = proj_months;
            let mut il = HashMap::new();
            il.insert(
                product_key.clone(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "ag43_cte".to_string(),
                        assumptions,
                        reserve_fn: Arc::new(|_| 0.0),
                        premium_per_payment: None,
                        floor_at_zero: true,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    }],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(stoch),
                },
            );

            let res = orch.run(
                &mut blocks,
                &config,
                &asset_models,
                &strategies,
                &assumptions_by_product,
                Some(&il),
                None,
            );
            let r0 = res.block_results["block_glwb"][0].total_reserves["ag43_cte"];
            let truncated = res
                .diagnostics
                .iter()
                .any(|d| d.category == DiagnosticCategory::ProjectionTruncated);
            (r0, truncated)
        };

        let (res_360, trunc_360) = run_with_horizon(360);
        let (res_600, trunc_600) = run_with_horizon(600);

        assert!(
            trunc_360,
            "360-month horizon on age-55 Lifetime GLWB must emit ProjectionTruncated warning"
        );
        assert!(
            !trunc_600,
            "600-month horizon on age-55 Lifetime GLWB (reaches age 105 >= 100) must not emit truncation warning"
        );
        assert!(
            res_600 > res_360 + 5_000.0,
            "extended 600-month horizon must capture post-year-30 lifetime GLWB payments: \
             res_600={res_600:.2}, res_360={res_360:.2}"
        );
    }

    #[test]
    fn va_cpu_mirror_tags_simplified_kernel_and_mixed_va_ul_block_aborts_to_full_engine() {
        use crate::alm::reserve_dispatch::LocalDispatcher;
        use actuarial_math::gpvad::ReserveModelTier;
        use flexible_engine::UniversalLifeProduct;

        let VaTestFixture {
            orch,
            blocks: mut pure_blocks,
            mut config,
            asset_models,
            strategies,
            mort,
            lapse,
            pkey,
        } = test_va_fixture(1, 150_000.0);
        for m in &mut config.economic_scenario.months {
            m.factor_values = Some([0.03, 0.04, 0.045]);
        }

        let assumptions = FlexibleAssumptions::new(&mort, 0.03)
            .with_lapse(&lapse)
            .with_discount_rate(0.035);
        let il_va = HashMap::from([(
            pkey.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "ag43_cte".to_string(),
                    assumptions: assumptions.clone(),
                    reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Annual,
                stochastic: Some(test_rn_stochastic_config(0.70)),
            },
        )]);
        let assump_map = HashMap::from([(pkey.clone(), assumptions.clone())]);

        // 1a. Pure VA block WITHOUT reserve_dispatcher must run FullEngine
        //     (`DeferredAnnuityFamily` + `step_month`) and tag FullEngine (B4).
        let mut mixed_blocks = pure_blocks.clone();
        let mut kernel_blocks = pure_blocks.clone();
        let full_res = orch.run(
            &mut pure_blocks,
            &config,
            &asset_models,
            &strategies,
            &assump_map,
            Some(&il_va),
            None,
        );
        assert_eq!(
            full_res.block_results["block_va"][0].reserve_movements["ag43_cte"].model_tier,
            ReserveModelTier::FullEngine,
            "VA without reserve_dispatcher must run and tag FullEngine (B4)"
        );

        // 1b. Pure VA block WITH CPU-only LocalDispatcher (SimplifiedKernel) runs
        //     the CPU f64 IR mirror, tags SimplifiedKernel (A9), and matches FullEngine.
        let kernel_orch = AlmOrchestrator::with_parallel_config(
            orch.products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("test-va-cpu")));
        let kernel_res = kernel_orch.run(
            &mut kernel_blocks,
            &config,
            &asset_models,
            &strategies,
            &assump_map,
            Some(&il_va),
            None,
        );
        assert_eq!(
            kernel_res.block_results["block_va"][0].reserve_movements["ag43_cte"].model_tier,
            ReserveModelTier::SimplifiedKernel,
            "VA on CPU f64 IR mirror with SimplifiedKernel tier must tag SimplifiedKernel (A9)"
        );
        let full_val = full_res.block_results["block_va"][0].total_reserves["ag43_cte"];
        let kern_val = kernel_res.block_results["block_va"][0].total_reserves["ag43_cte"];
        let rel = (full_val - kern_val).abs() / full_val.abs().max(1.0);
        assert!(
            rel < 1e-9,
            "FullEngine ({full_val:.6}) vs SimplifiedKernel ({kern_val:.6}) VA reserve parity rel={rel:.2e}"
        );

        // 2. Mixed VA + UL stochastic block must abort both VA and UL kernel dispatch
        //    with structured Warning diagnostics so block CTE is never split (A4).
        let ul_prod = UniversalLifeProduct::new("UL_MIX", 45, 250_000.0, 4_000.0);
        let ul_state = PolicyState::from_ul_product(&ul_prod, 15_000.0);
        mixed_blocks[0].policies.push(PolicyStateEntry {
            policy_id: "UL_MIX_0".to_string(),
            product_id: "UL_MIX".to_string(),
            product_key: "UL_MIX".to_string(),
            state: ul_state,
            overrides: PolicyOverrides {
                face_amount: 250_000.0,
                annual_premium: 4_000.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: NaiveDate::from_ymd_opt(2014, 1, 1).unwrap(),
            vul_returns: None,
            contract: ContractState::None,
        });
        let mut mixed_products = orch.products.clone();
        mixed_products.insert(
            "UL_MIX".to_string(),
            Arc::new(BlockProduct::UniversalLife(ul_prod)),
        );
        let ul_assump = FlexibleAssumptions::new(&mort, 0.04).with_discount_rate(0.045);
        let mut mixed_il = il_va;
        mixed_il.insert(
            "UL_MIX".to_string(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "ag43_cte".to_string(),
                    assumptions: ul_assump.clone(),
                    reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Annual,
                stochastic: Some(test_rn_stochastic_config(0.70)),
            },
        );
        let mut mixed_assump = assump_map;
        mixed_assump.insert("UL_MIX".to_string(), ul_assump);

        let mixed_orch =
            AlmOrchestrator::with_parallel_config(mixed_products, AlmParallelConfig::sequential())
                .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("test-mixed")));
        let mixed_res = mixed_orch.run(
            &mut mixed_blocks,
            &config,
            &asset_models,
            &strategies,
            &mixed_assump,
            Some(&mixed_il),
            None,
        );
        assert!(
            mixed_res
                .diagnostics
                .iter()
                .any(|d| d.message.contains("mixed VA and non-VA stochastic")),
            "expected mixed VA+UL abort diagnostic, got: {:?}",
            mixed_res.diagnostics
        );
        assert!(
            mixed_res
                .diagnostics
                .iter()
                .any(|d| d.message.contains("mixed fixed UL and other stochastic")),
            "expected mixed UL+VA abort diagnostic, got: {:?}",
            mixed_res.diagnostics
        );
    }

    #[test]
    fn ul_heterogeneous_batch_params_routes_to_full_engine_instead_of_clobbering() {
        use crate::alm::reserve_dispatch::LocalDispatcher;
        use actuarial_math::gpvad::ReserveModelTier;
        use flexible_engine::UniversalLifeProduct;

        let VaTestFixture {
            mut config, mort, ..
        } = test_va_fixture(1, 100_000.0);
        for m in &mut config.economic_scenario.months {
            m.factor_values = Some([0.03, 0.04, 0.045]);
        }

        let ul_a = UniversalLifeProduct::new("UL_A", 40, 200_000.0, 3_000.0);
        let ul_b = UniversalLifeProduct::new("UL_B", 45, 250_000.0, 4_000.0);
        let state_a = PolicyState::from_ul_product(&ul_a, 10_000.0);
        let state_b = PolicyState::from_ul_product(&ul_b, 12_000.0);

        let policies = vec![
            PolicyStateEntry {
                policy_id: "P_A".to_string(),
                product_id: "UL_A".to_string(),
                product_key: "UL_A".to_string(),
                state: state_a,
                overrides: PolicyOverrides {
                    face_amount: 200_000.0,
                    annual_premium: 3_000.0,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: NaiveDate::from_ymd_opt(2014, 1, 1).unwrap(),
                vul_returns: None,
                contract: ContractState::None,
            },
            PolicyStateEntry {
                policy_id: "P_B".to_string(),
                product_id: "UL_B".to_string(),
                product_key: "UL_B".to_string(),
                state: state_b,
                overrides: PolicyOverrides {
                    face_amount: 250_000.0,
                    annual_premium: 4_000.0,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: NaiveDate::from_ymd_opt(2014, 1, 1).unwrap(),
                vul_returns: None,
                contract: ContractState::None,
            },
        ];
        let block = BlockState {
            block_id: "UL_HET".to_string(),
            asset_portfolio: AssetPortfolio::new(50_000.0),
            policies,
            credited_rates: BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        };

        let products = HashMap::from([
            (
                "UL_A".to_string(),
                Arc::new(BlockProduct::UniversalLife(ul_a)),
            ),
            (
                "UL_B".to_string(),
                Arc::new(BlockProduct::UniversalLife(ul_b)),
            ),
        ]);
        let assump_a = FlexibleAssumptions::new(&mort, 0.04).with_discount_rate(0.045);
        // Deliberately different discount rate on UL_B under the same basis name (A10).
        let assump_b = FlexibleAssumptions::new(&mort, 0.04).with_discount_rate(0.060);
        let stoch_a = test_rn_stochastic_config(0.70);
        let stoch_b = stoch_a.clone();

        let il = HashMap::from([
            (
                "UL_A".to_string(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "statutory".to_string(),
                        assumptions: assump_a.clone(),
                        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                        premium_per_payment: None,
                        floor_at_zero: false,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    }],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(stoch_a),
                },
            ),
            (
                "UL_B".to_string(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "statutory".to_string(),
                        assumptions: assump_b.clone(),
                        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                        premium_per_payment: None,
                        floor_at_zero: false,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    }],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(stoch_b),
                },
            ),
        ]);
        let assump_map = HashMap::from([
            ("UL_A".to_string(), assump_a),
            ("UL_B".to_string(), assump_b),
        ]);
        let models: HashMap<String, Box<dyn AssetModel>> = HashMap::from([(
            "UL_HET".to_string(),
            Box::new(SimpleAssetModel) as Box<dyn AssetModel>,
        )]);
        let strats: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::from([(
            "UL_HET".to_string(),
            Box::new(PriorMonthEarned) as Box<dyn CreditedRateStrategy>,
        )]);
        let orch = AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
            .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("test-het")));
        let mut blocks = vec![block];
        let res = orch.run(
            &mut blocks,
            &config,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.message.contains("mismatched discount_rate")),
            "expected batch parameter mismatch diagnostic, got: {:?}",
            res.diagnostics
        );
        assert!(
            res.block_results["UL_HET"][0]
                .reserve_movements
                .get("statutory")
                .is_none_or(|mv| mv.model_tier == ReserveModelTier::FullEngine),
            "heterogeneous-param block must stay on FullEngine"
        );
    }

    /// B6: a mortality lookup failure inside a VA policy's active inner horizon
    /// must NOT silently default to zero mortality; it must record an
    /// `AssumptionsMissing` (`va_mortality_lookup_missing`) diagnostic and abort
    /// the VA kernel dispatch cleanly.
    #[test]
    fn va_missing_mortality_within_horizon_emits_diagnostic_and_aborts_kernel() {
        let mut f = test_va_fixture(1, 0.0);
        // Replace the mortality table with one covering only policy years 1..=2
        // (far shorter than the 60-month GMMB maturity horizon).
        let short_table =
            MortalityTable::ultimate_only(HashMap::from([(60, 0.01), (61, 0.011)]), 60, 60, 2);
        let short_mort = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&short_table, &[]),
        );
        let stoch = test_rn_stochastic_config(0.70);
        let il = HashMap::from([(
            f.pkey.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "ag43_cte70".to_string(),
                    assumptions: FlexibleAssumptions::new(&short_mort, 0.0)
                        .with_lapse(&f.lapse)
                        .with_discount_rate(0.03),
                    reserve_fn: Arc::new(|_| 0.0),
                    premium_per_payment: None,
                    floor_at_zero: true,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Monthly,
                stochastic: Some(stoch),
            },
        )]);
        let assump = HashMap::from([(
            f.pkey.clone(),
            FlexibleAssumptions::new(&f.mort, 0.0)
                .with_lapse(&f.lapse)
                .with_discount_rate(0.03),
        )]);
        let mut kernel_blocks = f.blocks.clone();
        let res = f.orch.run(
            &mut f.blocks,
            &f.config,
            &f.asset_models,
            &f.strategies,
            &assump,
            Some(&il),
            None,
        );
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.message.contains("va_mortality_lookup_missing")),
            "FullEngine expected va_mortality_lookup_missing diagnostic, got: {:?}",
            res.diagnostics
        );
        assert!(
            !res.diagnostics
                .iter()
                .any(|d| d.message.contains("Product key not found")),
            "failed FullEngine VA must not fall through to UL loop with 'Product key not found', got: {:?}",
            res.diagnostics
        );
        assert!(
            res.diagnostics.iter().any(|d| d
                .message
                .contains("stochastic_reserve_completeness_missing")),
            "failed FullEngine VA must trigger completeness missing error, got: {:?}",
            res.diagnostics
        );

        let kernel_orch = AlmOrchestrator::with_parallel_config(
            f.orch.products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_reserve_dispatcher(Arc::new(
            crate::alm::reserve_dispatch::LocalDispatcher::with_worker_id("test-va-mort"),
        ));
        let kres = kernel_orch.run(
            &mut kernel_blocks,
            &f.config,
            &f.asset_models,
            &f.strategies,
            &assump,
            Some(&il),
            None,
        );
        assert!(
            kres.diagnostics
                .iter()
                .any(|d| d.message.contains("va_mortality_lookup_missing")),
            "SimplifiedKernel expected va_mortality_lookup_missing diagnostic, got: {:?}",
            kres.diagnostics
        );
        assert!(
            !kres
                .diagnostics
                .iter()
                .any(|d| d.message.contains("Product key not found")),
            "failed VA after kernel abort must not fall through to UL loop with 'Product key not found', got: {:?}",
            kres.diagnostics
        );
    }

    /// B5: verify that (1) VA AG 43 GPVAD computes true block-level aggregate
    /// `max_t sum_i PV_{i,t}` strictly below the old per-policy upper bound
    /// `sum_i max_t PV_{i,t}` when two policies peak at different maturities,
    /// (2) flat company maintenance expenses increase reserves identically on
    /// both `FullEngine` and `SimplifiedKernel`, and (3) inflated/non-flat
    /// expenses route cleanly to `FullEngine` with a `Warning` diagnostic.
    #[test]
    fn va_aggregate_gpvad_matches_full_engine_and_honors_company_expenses() {
        use crate::alm::reserve_dispatch::LocalDispatcher;
        use actuarial_math::gpvad::ReserveModelTier;
        use flexible_engine::assumption_bundle::{InflationConfig, InflationMode};
        use flexible_engine::assumptions::resolved::ResolvedExpenses;
        use flexible_engine::expense_category::{ColumnSpecs, DurationRow, ExpenseCategory};

        let mut f = test_va_fixture(1, 150_000.0);
        // Add a second VA policy in the SAME block with a staggered maturity
        // (18 months remaining vs 60 months remaining) so Policy 1 peaks early
        // (month 18 maturity payout) while Policy 0 continues collecting fees
        // and peaks much later (month 60).
        let mut pol_early = f.blocks[0].policies[0].clone();
        pol_early.policy_id = "VA_EARLY_MAT".to_string();
        pol_early.state.policy_month = 43; // 18 months left to 60-month GMMB maturity
        pol_early.state.attained_age_months = 60 * 12 + 42;
        if let ContractState::DeferredAnnuity { ref mut state } = pol_early.contract {
            state.gmmb_base = 160_000.0;
        }
        f.blocks[0].policies.push(pol_early);

        // Compute single-policy reserves separately to establish the per-policy
        // upper bound `sum_i max_t PV_{i,t}` (old behavior).
        let stoch = test_rn_stochastic_config(0.70);
        let run_block = |blocks_in: &[BlockState],
                         expenses: Option<&ResolvedExpenses>,
                         use_kernel: bool| {
            let mut assump = FlexibleAssumptions::new(&f.mort, 0.03)
                .with_lapse(&f.lapse)
                .with_discount_rate(0.03)
                .with_max_months(60);
            if let Some(exp) = expenses {
                assump = assump.with_expenses(exp);
            }
            let il = HashMap::from([(
                f.pkey.clone(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "ag43_cte70".to_string(),
                        assumptions: assump.clone(),
                        reserve_fn: Arc::new(|_| 0.0),
                        premium_per_payment: None,
                        floor_at_zero: true,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    }],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(stoch.clone()),
                },
            )]);
            let assump_map = HashMap::from([(f.pkey.clone(), assump)]);
            let mut orch = AlmOrchestrator::with_parallel_config(
                f.orch.products.clone(),
                AlmParallelConfig::sequential(),
            );
            if use_kernel {
                orch = orch
                    .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("test-b5")));
            }
            let mut blks = blocks_in.to_vec();
            let res = orch.run(
                &mut blks,
                &f.config,
                &f.asset_models,
                &f.strategies,
                &assump_map,
                Some(&il),
                None,
            );
            (
                res.block_results["block_va"][0].total_reserves["ag43_cte70"],
                res.block_results["block_va"][0].reserve_movements["ag43_cte70"].model_tier,
                res.diagnostics,
            )
        };

        // 1. Two-policy aggregate block GPVAD: FullEngine vs SimplifiedKernel must agree
        //    to < 1e-9, AND be <= sum of standalone single-policy reserves (subadditivity).
        let (agg_full, tier_full, _) = run_block(&f.blocks, None, false);
        let (agg_kern, tier_kern, _) = run_block(&f.blocks, None, true);
        assert_eq!(tier_full, ReserveModelTier::FullEngine);
        assert_eq!(tier_kern, ReserveModelTier::SimplifiedKernel);
        let rel_no_exp = (agg_full - agg_kern).abs() / agg_full.abs().max(1.0);
        assert!(
            rel_no_exp < 1e-9,
            "2-policy block aggregate GPVAD FullEngine ({agg_full:.4}) vs SimplifiedKernel ({agg_kern:.4}) rel={rel_no_exp:.2e}"
        );

        let mut blk0 = f.blocks.clone();
        blk0[0].policies.truncate(1);
        let mut blk1 = f.blocks.clone();
        blk1[0].policies.remove(0);
        let (r0, _, _) = run_block(&blk0, None, true);
        let (r1, _, _) = run_block(&blk1, None, true);
        assert!(
            agg_kern <= r0 + r1 + 1e-6,
            "aggregate block GPVAD ({agg_kern:.2}) must not exceed sum of standalone policy GPVADs ({:.2})",
            r0 + r1
        );

        // 2. Flat per-policy company maintenance expenses ($600/yr = $50/mo) must increase
        //    both FullEngine and SimplifiedKernel reserves identically (< 1e-9 parity).
        let make_exp = |inflation_rate: f64| {
            let mut columns = ColumnSpecs::default();
            columns.per_policy.inflate = inflation_rate.abs() > 1e-12;
            ResolvedExpenses::new(
                "va_maint".to_string(),
                InflationConfig {
                    mode: InflationMode::Flat,
                    base_date: None,
                    rate: Some(inflation_rate),
                    vector: None,
                    vector_frequency: Default::default(),
                    scenario_index: None,
                    real_rate: None,
                    margin: None,
                    rationale: String::new(),
                },
                vec![ExpenseCategory {
                    name: "maintenance".into(),
                    account: Some("00518500".to_string()),
                    deferrable: false,
                    columns,
                    durations: vec![DurationRow {
                        from: 1,
                        per_policy: 600.0,
                        fy_extra: 0.0,
                        pct_paid_premium: 0.0,
                        per_surrender: 0.0,
                        per_death: 0.0,
                        per_maturity: 0.0,
                        at_issue: 0.0,
                        per_thousand: 0.0,
                        pct_account_value: 0.0,
                        pct_nar: 0.0,
                        pct_first_year_premium: 0.0,
                    }],
                    adjustments: Vec::new(),
                }],
            )
        };
        let flat_exp = make_exp(0.0);
        let (exp_full, exp_tier_full, _) = run_block(&f.blocks, Some(&flat_exp), false);
        let (exp_kern, exp_tier_kern, _) = run_block(&f.blocks, Some(&flat_exp), true);
        assert_eq!(exp_tier_full, ReserveModelTier::FullEngine);
        assert_eq!(exp_tier_kern, ReserveModelTier::SimplifiedKernel);
        assert!(
            exp_kern > agg_kern + 100.0,
            "adding $600/yr company maintenance expenses must increase AG 43 GPVAD reserve: \
             with_exp={exp_kern:.2}, without_exp={agg_kern:.2}"
        );
        let rel_exp = (exp_full - exp_kern).abs() / exp_full.abs().max(1.0);
        assert!(
            rel_exp < 1e-9,
            "flat-expense FullEngine ({exp_full:.4}) vs SimplifiedKernel ({exp_kern:.4}) rel={rel_exp:.2e}"
        );

        // 3. Inflated company expenses cannot be represented as a constant scalar on GPU,
        //    so SimplifiedKernel must emit a Warning diagnostic and route cleanly to FullEngine.
        let inflated_exp = make_exp(0.03);
        let (inf_res, inf_tier, inf_diags) = run_block(&f.blocks, Some(&inflated_exp), true);
        assert_eq!(
            inf_tier,
            ReserveModelTier::FullEngine,
            "inflated VA expenses must route to FullEngine"
        );
        assert!(
            inf_diags.iter().any(|d| d
                .message
                .contains("inflated VA company expenses require FullEngine")),
            "expected inflated-expense fallback warning, got: {:?}",
            inf_diags
        );
        assert!(
            inf_res > exp_full,
            "3% inflated maintenance expenses ({inf_res:.2}) must exceed uninflated ({exp_full:.2})"
        );
    }

    /// #478 Item 3:
    /// 1. Failed VA inner scenario generation must emit `Severity::Error` +
    ///    `DiagnosticCategory::ReserveCalculationFailed` (`va_inner_scenario_generation_failed`)
    ///    on both `FullEngine` and `SimplifiedKernel` instead of silently skipping the basis.
    /// 2. When local GPU is requested (`LocalDispatcher::with_use_gpu(true)`) and
    ///    execution falls back to CPU (`used_gpu == false`), a `KernelFallback`
    ///    warning must be emitted.
    /// 3. A `RemoteDispatcher` with `observed_gpu = true` has `has_local_gpu() == false`,
    ///    so it must not trigger local VA GPU dispatch or emit a local GPU fallback warning.
    #[test]
    fn va_missing_scenarios_and_gpu_fallback_emit_structured_diagnostics() {
        use crate::alm::reserve_backstops::awkward_fixture::test_outer_econ;
        use crate::alm::reserve_dispatch::{LocalDispatcher, RemoteDispatcher, ReserveDispatcher};
        use crate::diagnostics::{DiagnosticCategory, Severity};
        use actuarial_math::gpvad::AccumulationMode;

        let f = test_va_fixture(1, 140_000.0);

        let run_va = |stoch: StochasticInnerConfig,
                      dispatcher: Option<Arc<dyn ReserveDispatcher>>| {
            let assump = FlexibleAssumptions::new(&f.mort, 0.03)
                .with_lapse(&f.lapse)
                .with_discount_rate(0.03)
                .with_max_months(60);
            let val = InnerLoopValuation {
                basis_name: "va_diag_test".to_string(),
                assumptions: assump.clone(),
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            };
            let mut inner_cfgs = HashMap::new();
            inner_cfgs.insert(
                "VA_TEST_DBMB".to_string(),
                InnerLoopConfig {
                    valuations: vec![val],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(stoch),
                },
            );
            let mut assump_map = HashMap::new();
            assump_map.insert("VA_TEST_DBMB".to_string(), assump);
            let mut orch = AlmOrchestrator::with_parallel_config(
                f.orch.products.clone(),
                AlmParallelConfig::sequential(),
            );
            if let Some(d) = dispatcher {
                orch = orch.with_reserve_dispatcher(d);
            }
            let mut blocks = f.blocks.clone();
            let cfg = AlmRunConfig {
                projection_months: 1,
                seed_credited_rate: 0.03,
                economic_scenario: test_outer_econ(1),
                projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            };
            let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
            asset_models.insert("block_va".to_string(), Box::new(SimpleAssetModel));
            let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
            strategies.insert("block_va".to_string(), Box::new(PriorMonthEarned));
            let out = orch.run(
                &mut blocks,
                &cfg,
                &asset_models,
                &strategies,
                &assump_map,
                Some(&inner_cfgs),
                None,
            );
            let prov = orch
                .stochastic_reserve_provenance()
                .expect("provenance lock")
                .get("block_va_m0_va_diag_test_va")
                .cloned();
            (out.diagnostics, prov)
        };

        // 1. Invalid scenario config (`num_scenarios = 0`) fails `ScenarioGenerator::new`:
        //    both FullEngine and SimplifiedKernel must record ReserveCalculationFailed.
        let mut bad_stoch = test_rn_stochastic_config(0.70);
        bad_stoch.num_scenarios = 0;
        let (full_diags, _) = run_va(bad_stoch.clone(), None);
        assert!(
            full_diags.iter().any(|d| {
                d.severity == Severity::Error
                    && d.category == DiagnosticCategory::ReserveCalculationFailed
                    && d.message.contains("va_inner_scenario_generation_failed")
            }),
            "FullEngine must emit ReserveCalculationFailed on invalid VA scenarios, got: {full_diags:?}"
        );
        let (kern_diags, _) = run_va(
            bad_stoch,
            Some(Arc::new(LocalDispatcher::with_worker_id("va-bad-scen"))),
        );
        assert!(
            kern_diags.iter().any(|d| {
                d.severity == Severity::Error
                    && d.category == DiagnosticCategory::ReserveCalculationFailed
                    && d.message.contains("va_inner_scenario_generation_failed")
            }),
            "SimplifiedKernel must emit ReserveCalculationFailed on invalid VA scenarios, got: {kern_diags:?}"
        );

        // 2. LocalDispatcher with `use_gpu = true`: whenever execution falls back to CPU
        //    (`ExactCpuF64`), a `KernelFallback` warning must be recorded.
        let good_stoch = test_rn_stochastic_config(0.70);
        let local_gpu = Arc::new(LocalDispatcher::default().with_use_gpu(true));
        let (gpu_diags, gpu_prov) = run_va(good_stoch.clone(), Some(local_gpu));
        let prov = gpu_prov.expect("VA provenance recorded");
        if prov.accumulation_mode != AccumulationMode::GpuWorkgroupF32Neumaier {
            assert!(
                gpu_diags
                    .iter()
                    .any(|d| d.category == DiagnosticCategory::KernelFallback),
                "requested local GPU falling back to CPU must emit KernelFallback warning, got: {gpu_diags:?}"
            );
        }

        // 3. RemoteDispatcher (even with remote GPU observed) must report `has_local_gpu() == false`
        //    and therefore must NOT emit local GPU fallback warnings on VA.
        let remote = RemoteDispatcher::new(vec!["http://127.0.0.1:1".to_string()]);
        remote.set_observed_gpu_for_test(true);
        assert!(remote.has_gpu());
        assert!(!remote.has_local_gpu());
        let (remote_diags, _) = run_va(good_stoch, Some(Arc::new(remote)));
        assert!(
            !remote_diags
                .iter()
                .any(|d| d.message.contains("va_gpu_fallback_to_cpu")),
            "RemoteDispatcher must not trigger local VA GPU probe/fallback, got: {remote_diags:?}"
        );
    }

    /// Unified VA dispatch (#478): when a multi-basis VA block succeeds on basis 1
    /// (`basis_a`) and aborts on basis 2 (`basis_b`, inflated company expenses) during
    /// `precompute_batched_va_reserves` alongside a healthy sibling block, the healthy
    /// block still commits via the batched `SimplifiedKernel` path while the aborted
    /// block clears all partial precomputed state (including `stochastic_reserve_provenance`)
    /// and routes both bases cleanly to `FullEngine`.
    #[test]
    fn va_batched_multi_basis_abort_clears_partial_provenance_and_falls_back_cleanly() {
        use crate::alm::reserve_dispatch::LocalDispatcher;
        use actuarial_math::gpvad::ReserveModelTier;
        use flexible_engine::assumption_bundle::{InflationConfig, InflationMode};
        use flexible_engine::assumptions::resolved::ResolvedExpenses;
        use flexible_engine::expense_category::{ColumnSpecs, DurationRow, ExpenseCategory};

        let mut f = test_va_fixture(1, 150_000.0);
        let pkey_ok = f.pkey.clone();
        let pkey_abort = "VA_TEST_ABORT".to_string();

        let mut products = f.orch.products.clone();
        products.insert(pkey_abort.clone(), Arc::clone(&products[&pkey_ok]));

        let mut block_ok = f.blocks[0].clone();
        block_ok.block_id = "va_ok".to_string();
        let mut block_abort = f.blocks[0].clone();
        block_abort.block_id = "va_abort".to_string();
        for p in &mut block_abort.policies {
            p.policy_id = format!("ABORT_{}", p.policy_id);
            p.product_key = pkey_abort.clone();
            p.product_id = pkey_abort.clone();
        }
        let mut blocks = vec![block_ok, block_abort];

        let mut columns = ColumnSpecs::default();
        columns.per_policy.inflate = true;
        let inflated_exp = ResolvedExpenses::new(
            "va_inflated".to_string(),
            InflationConfig {
                mode: InflationMode::Flat,
                base_date: None,
                rate: Some(0.03),
                vector: None,
                vector_frequency: Default::default(),
                scenario_index: None,
                real_rate: None,
                margin: None,
                rationale: String::new(),
            },
            vec![ExpenseCategory {
                name: "maintenance".into(),
                account: Some("00518500".to_string()),
                deferrable: false,
                columns,
                durations: vec![DurationRow {
                    from: 1,
                    per_policy: 600.0,
                    ..DurationRow::default()
                }],
                adjustments: Vec::new(),
            }],
        );

        let assump_plain = FlexibleAssumptions::new(&f.mort, 0.03)
            .with_lapse(&f.lapse)
            .with_discount_rate(0.035);
        let assump_inflated = FlexibleAssumptions::new(&f.mort, 0.03)
            .with_lapse(&f.lapse)
            .with_discount_rate(0.035)
            .with_expenses(&inflated_exp);
        let stoch = test_rn_stochastic_config(0.70);

        fn make_val<'a>(
            basis_name: &str,
            assump: FlexibleAssumptions<'a>,
        ) -> InnerLoopValuation<'a> {
            InnerLoopValuation {
                basis_name: basis_name.to_string(),
                assumptions: assump,
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }
        }

        // Sorted basis order processes `basis_a` (passes both blocks) before `basis_b`
        // (passes `va_ok`, aborts `va_abort` due to inflated expenses).
        let inner_cfgs = HashMap::from([
            (
                pkey_ok.clone(),
                InnerLoopConfig {
                    valuations: vec![
                        make_val("basis_a", assump_plain.clone()),
                        make_val("basis_b", assump_plain.clone()),
                    ],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(stoch.clone()),
                },
            ),
            (
                pkey_abort.clone(),
                InnerLoopConfig {
                    valuations: vec![
                        make_val("basis_a", assump_plain.clone()),
                        make_val("basis_b", assump_inflated),
                    ],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(stoch),
                },
            ),
        ]);
        let assump_map =
            HashMap::from([(pkey_ok, assump_plain.clone()), (pkey_abort, assump_plain)]);

        let orch = AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
            .with_reserve_dispatcher(Arc::new(LocalDispatcher::default().with_use_gpu(true)));

        for m in &mut f.config.economic_scenario.months {
            m.factor_values = Some([0.03, 0.04, 0.045]);
        }
        let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        asset_models.insert("va_ok".to_string(), Box::new(SimpleAssetModel));
        asset_models.insert("va_abort".to_string(), Box::new(SimpleAssetModel));
        let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        strategies.insert("va_ok".to_string(), Box::new(PriorMonthEarned));
        strategies.insert("va_abort".to_string(), Box::new(PriorMonthEarned));

        let res = orch.run(
            &mut blocks,
            &f.config,
            &asset_models,
            &strategies,
            &assump_map,
            Some(&inner_cfgs),
            None,
        );

        assert!(
            orch.va_batched_gpu_dispatch_count() >= 1,
            "multi-block VA run with local GPU dispatcher must exercise batched precompute"
        );
        // Healthy block ran both bases on SimplifiedKernel.
        assert_eq!(
            res.block_results["va_ok"][0].reserve_movements["basis_a"].model_tier,
            ReserveModelTier::SimplifiedKernel
        );
        assert_eq!(
            res.block_results["va_ok"][0].reserve_movements["basis_b"].model_tier,
            ReserveModelTier::SimplifiedKernel
        );
        // Aborted block routed ALL bases cleanly to FullEngine (all-or-nothing) and must
        // not retain stale SimplifiedKernel provenance from basis_a in the provenance map.
        assert_eq!(
            res.block_results["va_abort"][0].reserve_movements["basis_a"].model_tier,
            ReserveModelTier::FullEngine
        );
        assert_eq!(
            res.block_results["va_abort"][0].reserve_movements["basis_b"].model_tier,
            ReserveModelTier::FullEngine
        );
        let prov_map = orch
            .stochastic_reserve_provenance()
            .expect("provenance lock");
        assert_eq!(
            prov_map["va_ok_m0_basis_a_va"].model_tier,
            ReserveModelTier::SimplifiedKernel
        );
        assert_eq!(
            prov_map["va_abort_m0_basis_a_va"].model_tier,
            ReserveModelTier::FullEngine,
            "aborted multi-basis block must not leak SimplifiedKernel provenance for basis_a"
        );
        assert_eq!(
            prov_map["va_abort_m0_basis_b_va"].model_tier,
            ReserveModelTier::FullEngine
        );
    }

    #[test]
    fn va_product_key_subgroups_and_full_engine_cohorts_disambiguate_provenance_keys() {
        use crate::alm::reserve_dispatch::LocalDispatcher;
        use actuarial_math::gpvad::{CteAggregationGrouping, ReserveModelTier};

        let VaTestFixture {
            orch,
            blocks,
            mut config,
            asset_models,
            strategies,
            mort,
            lapse,
            pkey,
        } = test_va_fixture(1, 150_000.0);
        for m in &mut config.economic_scenario.months {
            m.factor_values = Some([0.03, 0.04, 0.045]);
        }

        let base_prod = Arc::clone(&orch.products[&pkey]);
        let key_a = "VA_KEY_A".to_string();
        let key_b = "VA_KEY_B".to_string();
        let products = HashMap::from([
            (key_a.clone(), Arc::clone(&base_prod)),
            (key_b.clone(), base_prod),
        ]);

        let mut pol_a = blocks[0].policies[0].clone();
        pol_a.policy_id = "VA_PA".into();
        pol_a.product_id = key_a.clone();
        pol_a.product_key = key_a.clone();
        pol_a.state.account_value = 100_000.0;

        let mut pol_b = blocks[0].policies[0].clone();
        pol_b.policy_id = "VA_PB".into();
        pol_b.product_id = key_b.clone();
        pol_b.product_key = key_b.clone();
        pol_b.state.account_value = 220_000.0;

        let mut two_key_block = blocks[0].clone();
        two_key_block.policies = vec![pol_a, pol_b];

        let assumptions = FlexibleAssumptions::new(&mort, 0.03)
            .with_lapse(&lapse)
            .with_discount_rate(0.035);
        let assump_map = HashMap::from([
            (key_a.clone(), assumptions.clone()),
            (key_b.clone(), assumptions.clone()),
        ]);
        let make_il = |cte: f64| InnerLoopConfig {
            valuations: vec![InnerLoopValuation {
                basis_name: "ag43_cte".into(),
                assumptions: assumptions.clone(),
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            frequency: InnerLoopFrequency::Annual,
            stochastic: Some(test_rn_stochastic_config(cte)),
        };
        let il = HashMap::from([
            (key_a.clone(), make_il(0.70)),
            (key_b.clone(), make_il(0.85)),
        ]);

        // 1. ProductKey grouping on SimplifiedKernel: both subgroups must persist distinct keys.
        let mut disp = LocalDispatcher::with_worker_id("va-pk-prov");
        disp.use_gpu = false;
        let kern_orch = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_cte_aggregation_grouping(CteAggregationGrouping::ProductKey)
        .with_reserve_dispatcher(Arc::new(disp));
        let mut kb = vec![two_key_block.clone()];
        kern_orch.run(
            &mut kb,
            &config,
            &asset_models,
            &strategies,
            &assump_map,
            Some(&il),
            None,
        );
        {
            let prov = kern_orch
                .stochastic_reserve_provenance()
                .expect("provenance lock");
            let pa = &prov["block_va_m0_VA_KEY_A_ag43_cte_va"];
            let pb = &prov["block_va_m0_VA_KEY_B_ag43_cte_va"];
            assert!((pa.cte_level - 0.70).abs() < 1e-12);
            assert!((pb.cte_level - 0.85).abs() < 1e-12);
            assert!((pa.starting_assets - 100_000.0).abs() < 1e-6);
            assert!((pb.starting_assets - 220_000.0).abs() < 1e-6);
            assert_eq!(pa.model_tier, ReserveModelTier::SimplifiedKernel);
            assert_eq!(pb.model_tier, ReserveModelTier::SimplifiedKernel);
        }

        // 2. ProductKey grouping on FullEngine: both subgroups must persist distinct keys.
        let full_pk_orch = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_cte_aggregation_grouping(CteAggregationGrouping::ProductKey);
        let mut fpk_b = vec![two_key_block.clone()];
        full_pk_orch.run(
            &mut fpk_b,
            &config,
            &asset_models,
            &strategies,
            &assump_map,
            Some(&il),
            None,
        );
        {
            let prov = full_pk_orch
                .stochastic_reserve_provenance()
                .expect("provenance lock");
            let pa = &prov["block_va_m0_VA_KEY_A_ag43_cte_va"];
            let pb = &prov["block_va_m0_VA_KEY_B_ag43_cte_va"];
            assert!((pa.cte_level - 0.70).abs() < 1e-12);
            assert!((pb.cte_level - 0.85).abs() < 1e-12);
            assert_eq!(pa.model_tier, ReserveModelTier::FullEngine);
            assert_eq!(pb.model_tier, ReserveModelTier::FullEngine);
        }

        // 3. Block grouping with heterogeneous stochastic configs on FullEngine:
        //    both cohorts must persist distinct `_c0_va` / `_c1_va` keys.
        let full_blk_orch =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                .with_cte_aggregation_grouping(CteAggregationGrouping::Block);
        let mut fblk_b = vec![two_key_block];
        full_blk_orch.run(
            &mut fblk_b,
            &config,
            &asset_models,
            &strategies,
            &assump_map,
            Some(&il),
            None,
        );
        {
            let prov = full_blk_orch
                .stochastic_reserve_provenance()
                .expect("provenance lock");
            let c0 = &prov["block_va_m0_ag43_cte_c0_va"];
            let c1 = &prov["block_va_m0_ag43_cte_c1_va"];
            assert!((c0.cte_level - 0.70).abs() < 1e-12);
            assert!((c1.cte_level - 0.85).abs() < 1e-12);
            assert_eq!(c0.model_tier, ReserveModelTier::FullEngine);
            assert_eq!(c1.model_tier, ReserveModelTier::FullEngine);
        }
    }

    /// Issue #480 Item 1 sibling sweep: `evaluate_va_full_engine_expenses` receives
    /// per-contract `bom_av` and `face_amount` (from `DeferredAnnuityFlows` / `MonthStep`)
    /// and must scale `account_value` and `net_amount_at_risk` by `bom_inforce` so
    /// `pct_account_value` and `pct_nar` stay strictly linear in `inforce`.
    #[test]
    fn va_full_engine_expenses_scale_linearly_with_inforce_for_av_and_nar() {
        use flexible_engine::assumption_bundle::{InflationConfig, InflationMode};
        use flexible_engine::assumptions::resolved::ResolvedExpenses;
        use flexible_engine::expense_category::{ColumnSpecs, DurationRow, ExpenseCategory};

        let table =
            MortalityTable::ultimate_only((0..=100).map(|a| (a, 0.005)).collect(), 0, 100, 100);
        let precomp = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
        let mortality = MortalityAssumptionSet::new(precomp);
        let resolved = ResolvedExpenses::new(
            "va_maint".to_string(),
            InflationConfig {
                mode: InflationMode::Flat,
                base_date: None,
                rate: Some(0.0),
                vector: None,
                vector_frequency: Default::default(),
                scenario_index: None,
                real_rate: None,
                margin: None,
                rationale: String::new(),
            },
            vec![ExpenseCategory {
                name: "va_maint".into(),
                account: None,
                deferrable: false,
                columns: ColumnSpecs::default(),
                durations: vec![DurationRow {
                    from: 1,
                    per_policy: 120.0,
                    per_thousand: 1.2,
                    pct_account_value: 0.012,
                    pct_nar: 0.006,
                    per_maturity: 50.0,
                    ..Default::default()
                }],
                adjustments: vec![],
            }],
        );
        let valuation = InnerLoopValuation {
            basis_name: "stat".into(),
            assumptions: FlexibleAssumptions::new(&mortality, 0.04).with_expenses(&resolved),
            reserve_fn: Arc::new(|_| 0.0),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        };

        // Per-contract bom_av = 100,000, face_amount (death_benefit) = 150,000 (NAR = 50,000).
        // Pool-level premium and event counts scale with bom_inforce.
        let full = super::evaluate_va_full_engine_expenses(
            &valuation, 13, 1, 1.0, 100_000.0, 1_000.0, 0.01, 0.02, 0.5, 150_000.0,
        );
        let half = super::evaluate_va_full_engine_expenses(
            &valuation, 13, 1, 0.5, 100_000.0, 500.0, 0.005, 0.01, 0.25, 150_000.0,
        );
        let expected_half = 0.5
            * (120.0 / 12.0
                + 1.2 * (150_000.0 / 1000.0) / 12.0
                + 0.012 * 100_000.0 / 12.0
                + 0.006 * 50_000.0 / 12.0
                + 50.0 * 0.5);
        assert!(
            (half - expected_half).abs() < 1e-12,
            "expected {expected_half}, got {half}"
        );
        assert!(
            (half - 0.5 * full).abs() < 1e-12,
            "VA FullEngine expenses must scale linearly in bom_inforce: full={full}, half={half}"
        );
    }

    fn multi_asset_va_fixture(num_blocks: usize, gmmb_base: f64) -> VaTestFixture {
        let mut base = test_va_fixture(1, gmmb_base);
        let alloc = HashMap::from([
            (AssetClass::Equity, 0.60),
            (AssetClass::Balanced, 0.20),
            (AssetClass::FixedIncome, 0.20),
        ]);
        let opt = |class, expense_annual, gross_return_annual| SeparateAccountOption {
            class,
            expense_annual,
            gross_return_annual,
        };
        let tpl = VaProductTemplate {
            product_code: base.pkey.clone(),
            me_rate: 0.0125,
            admin_rate: 0.0015,
            surrender_charge: vec![0.07, 0.06, 0.05],
            free_withdrawal_pct: 0.10,
            gmdb: Some(GmdbSpec::rop(0.0035)),
            glwb: None,
            gmab: None,
            gmmb: Some(GmmbSpec {
                fee_rate: 0.0050,
                fee_frequency: FeeFrequency::Monthly,
                fee_basis: FeeBasis::BenefitBase,
                growth: BenefitBaseGrowth::ReturnOfPremium,
                default_term_years: 5,
            }),
            gmib: None,
            rebalancing: Default::default(),
            options: vec![
                opt(AssetClass::Equity, 0.0040, 0.06),
                opt(AssetClass::Balanced, 0.0030, 0.045),
                opt(AssetClass::FixedIncome, 0.0020, 0.03),
            ],
            default_allocation: alloc.clone(),
        };
        let va = DeferredAnnuityBlockProduct::new(
            base.pkey.clone(),
            60,
            DeferredAnnuityTemplate::Variable(Box::new(tpl)),
            HashMap::new(),
        );
        base.orch = AlmOrchestrator::with_parallel_config(
            HashMap::from([(
                base.pkey.clone(),
                Arc::new(BlockProduct::DeferredAnnuity(va)),
            )]),
            AlmParallelConfig::sequential(),
        );
        let mut p0 = base.blocks[0].policies[0].clone();
        p0.vul_returns = Some(VulReturnAssumption::Deterministic {
            allocations: alloc,
            returns: HashMap::from([
                (AssetClass::Equity, 0.06),
                (AssetClass::Balanced, 0.045),
                (AssetClass::FixedIncome, 0.03),
            ]),
        });
        p0.contract = ContractState::DeferredAnnuity {
            state: DeferredAnnuityState {
                account_value: 100_000.0,
                gmdb_base: gmmb_base,
                gmmb_base,
                maturity_month: Some(60),
                ..Default::default()
            },
        };
        let blk0 = base.blocks.remove(0);
        base.asset_models.clear();
        base.strategies.clear();
        for b in 0..num_blocks {
            let bid = format!("block_va_{b}");
            let mut blk = blk0.clone();
            blk.block_id = bid.clone();
            blk.asset_portfolio = AssetPortfolio::new(400_000.0);
            blk.policies = (0..4u32)
                .map(|p| {
                    let mut e = p0.clone();
                    e.policy_id = format!("VA_{b}_{p}");
                    e
                })
                .collect();
            base.blocks.push(blk);
            base.asset_models
                .insert(bid.clone(), Box::new(SimpleAssetModel));
            base.strategies.insert(bid, Box::new(PriorMonthEarned));
        }
        base
    }

    fn run_va_greeks_case(
        num_blocks: usize,
        gmmb_base: f64,
        use_gpu: bool,
        vg_cfg: Option<actuarial_math::gpu::VaGreeksConfig>,
        num_scenarios: u32,
        measure: actuarial_math::scenario::config::Measure,
    ) -> crate::alm::types::AlmRunResult {
        use crate::alm::reserve_dispatch::LocalDispatcher;
        let mut fx = multi_asset_va_fixture(num_blocks, gmmb_base);
        if use_gpu {
            fx.orch = fx.orch.with_reserve_dispatcher(Arc::new(
                LocalDispatcher::with_worker_id("va-greeks-test").with_use_gpu(true),
            ));
        }
        if let Some(cfg) = vg_cfg {
            fx.orch = fx.orch.with_va_greeks(cfg).unwrap();
        }
        let mut stoch = test_rn_stochastic_config(0.70);
        stoch.num_scenarios = num_scenarios;
        stoch.scenario_template.measure = measure;
        let assump = FlexibleAssumptions::new(&fx.mort, 0.03).with_lapse(&fx.lapse);
        let cfg = InnerLoopConfig {
            frequency: InnerLoopFrequency::Monthly,
            valuations: vec![InnerLoopValuation {
                basis_name: "statutory".into(),
                assumptions: assump.clone(),
                reserve_fn: Arc::new(|_| 0.0),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            stochastic: Some(stoch),
        };
        let (assumps, inner) = (
            HashMap::from([(fx.pkey.clone(), assump)]),
            HashMap::from([(fx.pkey.clone(), cfg)]),
        );
        fx.orch.run_with_diagnostics(
            &mut fx.blocks,
            &fx.config,
            &fx.asset_models,
            &fx.strategies,
            &assumps,
            Some(&inner),
            None,
            &crate::diagnostics::DiagnosticCollector::new(),
        )
    }

    #[test]
    fn va_greeks_validation_and_disabled_bit_identity() {
        use crate::alm::scenario_runner::ScenarioSummary;
        use crate::alm::types::VaBlockGreeks;
        use actuarial_math::gpu::VaGreeksConfig;
        use actuarial_math::scenario::config::Measure;

        let err = multi_asset_va_fixture(1, 120_000.0)
            .orch
            .with_va_greeks(VaGreeksConfig {
                enabled: true,
                delta_mode: None,
                ..Default::default()
            })
            .err()
            .expect("enabled va_greeks without delta_mode must fail loudly");
        assert!(err.contains("delta_mode"), "unexpected error: {err}");

        let disabled = VaGreeksConfig {
            enabled: false,
            delta_mode: None,
            ..Default::default()
        };
        let r0 = run_va_greeks_case(1, 120_000.0, false, None, 16, Measure::RiskNeutral);
        let r1 = run_va_greeks_case(
            1,
            120_000.0,
            false,
            Some(disabled.clone()),
            16,
            Measure::RiskNeutral,
        );
        let (m0, m1) = (
            &r0.block_results["block_va_0"][0],
            &r1.block_results["block_va_0"][0],
        );
        assert_eq!(
            m0.total_reserves["statutory"].to_bits(),
            m1.total_reserves["statutory"].to_bits()
        );
        assert_eq!(
            m0.cash_flows.net_cash_flow.to_bits(),
            m1.cash_flows.net_cash_flow.to_bits()
        );
        assert!(m0.va_greeks.is_none() && m1.va_greeks.is_none());
        assert!(VaBlockGreeks::manifest_provenance(Some(&disabled), std::iter::empty()).is_none());
        assert!(
            ScenarioSummary::from_alm_result(0, r1)
                .greeks_profile
                .is_empty()
        );
    }

    #[test]
    fn alm_va_greeks_end_to_end_gpu_vs_cpu_parity_and_manifest_provenance() {
        use crate::alm::scenario_runner::ScenarioSummary;
        use crate::alm::types::VaBlockGreeks;
        use actuarial_math::gpu::{
            DeltaSeedMode, FeeSensitivityTarget, GPU_VA_GREEKS_ABS_FLOOR,
            GPU_VA_GREEKS_CTE70_REL_TOL, GPU_VA_GREEKS_CTE95_REL_TOL,
            GPU_VA_GREEKS_DELTA_ABS_FLOOR, RateRhoMode, VaGreeksConfig,
        };
        use actuarial_math::gpvad::{AccumulationMode, ReserveModelTier};
        use actuarial_math::scenario::config::Measure;

        for (delta_mode, rate_rho_mode, expected_weight) in [
            (DeltaSeedMode::EquityOnly, RateRhoMode::DiscountOnly, 0.72),
            (
                DeltaSeedMode::TotalAccountValue,
                RateRhoMode::RiskNeutralGbmDrift,
                1.00,
            ),
        ] {
            let vg_cfg = VaGreeksConfig {
                enabled: true,
                delta_mode: Some(delta_mode),
                rate_rho_mode,
                fee_target: FeeSensitivityTarget::AllFees,
                compute_krd: false,
                compute_mortality: false,
                extra_sensitivities: Vec::new(),
                full_engine_policy:
                    actuarial_math::ad::FullEngineGreeksPolicy::SimplifiedKernelProxy,
            };
            let res_cpu = run_va_greeks_case(
                1,
                130_000.0,
                false,
                Some(vg_cfg.clone()),
                20,
                Measure::RiskNeutral,
            );
            let res_gpu = run_va_greeks_case(
                1,
                130_000.0,
                true,
                Some(vg_cfg.clone()),
                20,
                Measure::RiskNeutral,
            );
            let cpu_g = res_cpu.block_results["block_va_0"][0]
                .va_greeks
                .as_ref()
                .unwrap()["statutory"]
                .clone();
            let gpu_g = res_gpu.block_results["block_va_0"][0]
                .va_greeks
                .as_ref()
                .unwrap()["statutory"]
                .clone();
            assert_eq!(cpu_g.accumulation_mode, AccumulationMode::ExactCpuF64);
            assert_eq!(cpu_g.reserve_model_tier, ReserveModelTier::FullEngine);
            assert_eq!(cpu_g.model_tier, ReserveModelTier::SimplifiedKernel);
            assert_eq!(cpu_g.method, actuarial_math::ad::GreeksMethod::AdForward);
            assert_eq!(gpu_g.reserve_model_tier, ReserveModelTier::SimplifiedKernel);
            assert_eq!(gpu_g.model_tier, ReserveModelTier::SimplifiedKernel);
            assert_eq!(gpu_g.method, actuarial_math::ad::GreeksMethod::AdForward);
            assert!(cpu_g.delta_basis > 0.0 && cpu_g.primal_cte70.is_finite());

            let prov = VaBlockGreeks::manifest_provenance(
                Some(&vg_cfg),
                res_gpu
                    .block_results
                    .values()
                    .flatten()
                    .filter_map(|m| m.va_greeks.as_ref())
                    .flat_map(|m| m.values()),
            )
            .expect("manifest provenance");
            assert_eq!(
                (prov.delta_mode, prov.rate_rho_mode, prov.fee_target),
                (delta_mode, rate_rho_mode, FeeSensitivityTarget::AllFees)
            );
            assert_eq!(
                (
                    prov.kernel_id.as_str(),
                    prov.model_tier,
                    prov.accumulation_mode
                ),
                (
                    "variable_annuity_greeks",
                    ReserveModelTier::SimplifiedKernel,
                    gpu_g.accumulation_mode
                )
            );
            let av_total = res_gpu.block_results["block_va_0"][0].total_account_value;
            assert!((gpu_g.delta_basis / av_total - expected_weight).abs() < 1e-6);

            let tols = [
                GPU_VA_GREEKS_CTE70_REL_TOL,
                GPU_VA_GREEKS_CTE70_REL_TOL,
                GPU_VA_GREEKS_CTE95_REL_TOL,
            ];
            let assert_triple = |tag: &str, gs: [f64; 3], cs: [f64; 3], is_d: bool| {
                let floor = if is_d {
                    GPU_VA_GREEKS_DELTA_ABS_FLOOR
                } else {
                    GPU_VA_GREEKS_ABS_FLOOR * 4.0
                };
                for i in 0..3 {
                    assert!(
                        (gs[i] - cs[i]).abs() <= tols[i] * cs[i].abs().max(gs[i].abs()) + floor,
                        "{delta_mode:?}/{rate_rho_mode:?} {tag}[{i}]: {} vs {}",
                        gs[i],
                        cs[i]
                    );
                }
            };
            assert_triple(
                "pv",
                [gpu_g.primal_mean, gpu_g.primal_cte70, gpu_g.primal_cte95],
                [cpu_g.primal_mean, cpu_g.primal_cte70, cpu_g.primal_cte95],
                false,
            );
            assert_triple(
                "delta",
                [gpu_g.delta_mean, gpu_g.delta_cte70, gpu_g.delta_cte95],
                [cpu_g.delta_mean, cpu_g.delta_cte70, cpu_g.delta_cte95],
                true,
            );
            assert_triple(
                "rho",
                [gpu_g.rho_mean, gpu_g.rho_cte70, gpu_g.rho_cte95],
                [cpu_g.rho_mean, cpu_g.rho_cte70, cpu_g.rho_cte95],
                false,
            );
            assert_triple(
                "fee",
                [gpu_g.fee_mean, gpu_g.fee_cte70, gpu_g.fee_cte95],
                [cpu_g.fee_mean, cpu_g.fee_cte70, cpu_g.fee_cte95],
                false,
            );
            let summary = ScenarioSummary::from_alm_result(0, res_gpu);
            assert_eq!(summary.greeks_profile["statutory"].len(), 2);
            assert_eq!(summary.greeks_profile["statutory"][0], gpu_g);
            assert_eq!(summary.greeks_profile["statutory"][1].month, 1);
        }
    }

    #[test]
    fn alm_va_greeks_batched_cross_block_and_fallback_diagnostics() {
        use crate::diagnostics::{DiagnosticCategory, Severity};
        use actuarial_math::gpu::{DeltaSeedMode, RateRhoMode, VaGreeksConfig, VegaVolTarget};
        use actuarial_math::gpvad::{AccumulationMode, ReserveModelTier};
        use actuarial_math::scenario::config::Measure;

        let res_b = run_va_greeks_case(
            2,
            130_000.0,
            true,
            Some(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                ..Default::default()
            }),
            16,
            Measure::RiskNeutral,
        );
        let g0 = &res_b.block_results["block_va_0"][0]
            .va_greeks
            .as_ref()
            .unwrap()["statutory"];
        let g1 = &res_b.block_results["block_va_1"][0]
            .va_greeks
            .as_ref()
            .unwrap()["statutory"];
        assert!(
            (g0.delta_cte70 - g1.delta_cte70).abs() < 1e-6
                && (g0.rho_cte70 - g1.rho_cte70).abs() < 1e-3
        );

        let res_m = run_va_greeks_case(
            1,
            130_000.0,
            true,
            Some(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::TotalAccountValue),
                compute_mortality: true,
                extra_sensitivities: vec![
                    actuarial_math::gpu::VaSensitivity::Lapse,
                    actuarial_math::gpu::VaSensitivity::AssetClassDelta(AssetClass::Equity),
                    actuarial_math::gpu::VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm),
                ],
                ..Default::default()
            }),
            12,
            Measure::RiskNeutral,
        );
        let gm = &res_m.block_results["block_va_0"][0]
            .va_greeks
            .as_ref()
            .unwrap()["statutory"];
        assert!(gm.mortality_cte70.is_some_and(|v| v.is_finite()));
        assert!(
            gm.extra_sensitivities
                .get(&actuarial_math::gpu::VaSensitivity::Lapse)
                .is_some_and(|t| t.cte70.is_finite())
        );
        assert!(
            gm.extra_sensitivities
                .get(&actuarial_math::gpu::VaSensitivity::AssetClassDelta(
                    AssetClass::Equity
                ))
                .is_some_and(|t| t.cte70.is_finite() && t.basis > 0.0)
        );
        assert!(
            gm.extra_sensitivities
                .get(&actuarial_math::gpu::VaSensitivity::Vega(
                    VegaVolTarget::SingleEquityGbm
                ))
                .is_some_and(|t| t.cte70.is_finite() && t.cte70 > 0.0)
        );
        if cfg!(feature = "gpu") {
            assert_eq!(
                gm.accumulation_mode,
                AccumulationMode::GpuWorkgroupF32Neumaier
            );
            assert!(
                !res_m
                    .diagnostics
                    .iter()
                    .any(|d| d.category == DiagnosticCategory::KernelFallback
                        && d.message.contains("VariableAnnuityGreeks")),
                "chunked VA Mortality + Lapse must execute on GPU without CPU fallback, got: {:?}",
                res_m.diagnostics
            );
        }

        // Default FullEngineGreeksPolicy::Refuse refuses FullEngine-reserved blocks loudly.
        let res_refuse = run_va_greeks_case(
            1,
            130_000.0,
            false,
            Some(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                ..Default::default()
            }),
            12,
            Measure::RiskNeutral,
        );
        assert!(
            res_refuse.block_results["block_va_0"][0]
                .va_greeks
                .is_none()
        );
        assert!(res_refuse.diagnostics.iter().any(|d| {
            d.severity == Severity::Error
                && d.category == DiagnosticCategory::ReserveCalculationFailed
                && d.message.contains("full_engine_policy")
        }));

        // FullEngineGreeksPolicy::BumpFullEngine computes FullEngine Greeks directly and matches AD.
        let res_bump = run_va_greeks_case(
            1,
            130_000.0,
            false,
            Some(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                compute_mortality: true,
                extra_sensitivities: vec![
                    actuarial_math::gpu::VaSensitivity::Lapse,
                    actuarial_math::gpu::VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm),
                ],
                full_engine_policy: actuarial_math::ad::FullEngineGreeksPolicy::BumpFullEngine,
                ..Default::default()
            }),
            12,
            Measure::RiskNeutral,
        );
        let gb = &res_bump.block_results["block_va_0"][0]
            .va_greeks
            .as_ref()
            .unwrap()["statutory"];
        assert_eq!(gb.reserve_model_tier, ReserveModelTier::FullEngine);
        assert_eq!(gb.model_tier, ReserveModelTier::FullEngine);
        assert_eq!(gb.method, actuarial_math::ad::GreeksMethod::FullEngineBump);
        assert_eq!(gb.accumulation_mode, AccumulationMode::ExactCpuF64);
        assert!(gb.mortality_cte70.is_some_and(|v| v.is_finite()));
        assert!(
            gb.extra_sensitivities
                .get(&actuarial_math::gpu::VaSensitivity::Lapse)
                .is_some_and(|t| t.cte70.is_finite())
        );

        let res_proxy = run_va_greeks_case(
            1,
            130_000.0,
            false,
            Some(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                compute_mortality: true,
                extra_sensitivities: vec![
                    actuarial_math::gpu::VaSensitivity::Lapse,
                    actuarial_math::gpu::VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm),
                ],
                full_engine_policy:
                    actuarial_math::ad::FullEngineGreeksPolicy::SimplifiedKernelProxy,
                ..Default::default()
            }),
            12,
            Measure::RiskNeutral,
        );
        assert!(res_proxy.diagnostics.iter().any(|d| {
            d.severity == Severity::Warning
                && d.category == DiagnosticCategory::KernelFallback
                && d.message
                    .contains("greeks_simplified_kernel_proxy_for_full_engine")
        }));
        let gp = &res_proxy.block_results["block_va_0"][0]
            .va_greeks
            .as_ref()
            .unwrap()["statutory"];
        assert!((gb.delta_cte70 - gp.delta_cte70).abs() < 1e-3);
        assert!(
            (gb.rho_cte70 - gp.rho_cte70).abs() <= 2e-2 * gp.rho_cte70.abs().max(1.0),
            "FullEngineBump rho={} vs AD rho={}",
            gb.rho_cte70,
            gp.rho_cte70
        );
        assert!(
            (gb.fee_cte70 - gp.fee_cte70).abs() <= 2e-2 * gp.fee_cte70.abs().max(1.0),
            "FullEngineBump fee={} vs AD fee={}",
            gb.fee_cte70,
            gp.fee_cte70
        );
        let bm = gb.mortality_cte70.unwrap();
        let pm = gp.mortality_cte70.unwrap();
        assert!(
            (bm - pm).abs() <= 2e-2 * pm.abs().max(1.0),
            "FullEngineBump mort={bm} vs AD mort={pm}"
        );
        let bl = gb.extra_sensitivities[&actuarial_math::gpu::VaSensitivity::Lapse].cte70;
        let pl = gp.extra_sensitivities[&actuarial_math::gpu::VaSensitivity::Lapse].cte70;
        assert!(
            (bl - pl).abs() <= 2e-2 * pl.abs().max(1.0),
            "FullEngineBump lapse={bl} vs AD lapse={pl}"
        );
        let bv = gb.extra_sensitivities
            [&actuarial_math::gpu::VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm)]
            .cte70;
        let pv = gp.extra_sensitivities
            [&actuarial_math::gpu::VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm)]
            .cte70;
        assert!(
            (bv - pv).abs() <= 2e-2 * pv.abs().max(1.0),
            "FullEngineBump vega={bv} vs AD vega={pv}"
        );

        // Vega on RealWorld scenarios must be refused loudly.
        let res_rw_vega = run_va_greeks_case(
            1,
            130_000.0,
            true,
            Some(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                extra_sensitivities: vec![actuarial_math::gpu::VaSensitivity::Vega(
                    VegaVolTarget::SingleEquityGbm,
                )],
                ..Default::default()
            }),
            12,
            Measure::RealWorld,
        );
        assert!(
            res_rw_vega.block_results["block_va_0"][0]
                .va_greeks
                .is_none()
        );
        assert!(res_rw_vega.diagnostics.iter().any(|d| {
            d.severity == Severity::Error
                && d.category == DiagnosticCategory::ReserveCalculationFailed
                && d.message.contains("Vega")
        }));

        let res_rw = run_va_greeks_case(
            1,
            130_000.0,
            false,
            Some(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                rate_rho_mode: RateRhoMode::RiskNeutralGbmDrift,
                full_engine_policy:
                    actuarial_math::ad::FullEngineGreeksPolicy::SimplifiedKernelProxy,
                ..Default::default()
            }),
            12,
            Measure::RealWorld,
        );
        assert!(res_rw.block_results["block_va_0"][0].va_greeks.is_none());
        assert!(res_rw.diagnostics.iter().any(|d| {
            d.severity == Severity::Error
                && d.category == DiagnosticCategory::ReserveCalculationFailed
                && d.message.contains("RiskNeutralGbmDrift")
        }));
    }

    #[test]
    fn alm_va_greeks_compute_krd_populates_profile_and_pairs_hedge_gaps() {
        use crate::alm::duration::pair_key_rate_gaps;
        use crate::alm::scenario_runner::ScenarioSummary;
        use crate::alm::yield_curve::YieldCurve;
        use actuarial_math::gpu::{DeltaSeedMode, VaGreeksConfig};
        use actuarial_math::scenario::config::Measure;

        let curve = YieldCurve::new(vec![
            (3, 0.030),
            (12, 0.035),
            (24, 0.039),
            (60, 0.043),
            (120, 0.047),
            (360, 0.051),
        ]);
        let mut fx = multi_asset_va_fixture(1, 130_000.0);
        for m in &mut fx.config.economic_scenario.months {
            m.yield_curve = Some(curve.clone());
        }
        fx.orch = fx
            .orch
            .with_va_greeks(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                compute_krd: true,
                full_engine_policy:
                    actuarial_math::ad::FullEngineGreeksPolicy::SimplifiedKernelProxy,
                ..Default::default()
            })
            .unwrap();
        let mut stoch = test_rn_stochastic_config(0.70);
        stoch.num_scenarios = 16;
        stoch.scenario_template.measure = Measure::RiskNeutral;
        let assump = FlexibleAssumptions::new(&fx.mort, 0.03).with_lapse(&fx.lapse);
        let cfg = InnerLoopConfig {
            frequency: InnerLoopFrequency::Monthly,
            valuations: vec![InnerLoopValuation {
                basis_name: "statutory".into(),
                assumptions: assump.clone(),
                reserve_fn: Arc::new(|_| 0.0),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            stochastic: Some(stoch),
        };
        let (assumps, inner) = (
            HashMap::from([(fx.pkey.clone(), assump)]),
            HashMap::from([(fx.pkey.clone(), cfg)]),
        );
        let res = fx.orch.run_with_diagnostics(
            &mut fx.blocks,
            &fx.config,
            &fx.asset_models,
            &fx.strategies,
            &assumps,
            Some(&inner),
            None,
            &crate::diagnostics::DiagnosticCollector::new(),
        );
        let bg = &res.block_results["block_va_0"][0]
            .va_greeks
            .as_ref()
            .unwrap()["statutory"];
        assert_eq!(bg.krd_profile.len(), 6, "all 6 par tenors populated");
        assert!(bg.krd_profile.iter().all(|&(_, d)| d.is_finite()));
        assert!(
            bg.krd_profile.iter().any(|&(_, d)| d.abs() > 1e-4),
            "expected non-trivial VA KRD profile: {:?}",
            bg.krd_profile
        );

        let asset_krd: Vec<(u32, f64)> = curve.tenors().iter().map(|&(t, _)| (t, 0.4)).collect();
        let (gaps, unmatched) = pair_key_rate_gaps(&bg.krd_profile, &asset_krd);
        assert_eq!(gaps.len(), 6);
        assert!(unmatched.is_empty());

        let expected_krd = bg.krd_profile.clone();
        let summary = ScenarioSummary::from_alm_result(0, res);
        assert_eq!(
            summary.greeks_profile["statutory"][0].krd_profile,
            expected_krd
        );
    }

    /// GMIB Mortality parity across `SimplifiedKernel` AD and `FullEngineBump`
    /// for both `LumpSumPv` and `LifeAnnuityStream`: both tiers shock
    /// annuitization mortality in `life_annuity_factor` (`a_val / a_guar` and
    /// `r_g = 1 / a_guar`), so `mortality_cte70` agrees within tight tolerance.
    #[test]
    fn alm_va_gmib_mortality_ad_matches_full_engine_bump_for_both_settlements() {
        use actuarial_math::ad::FullEngineGreeksPolicy;
        use actuarial_math::annuity::{GmibSettlement, GmibSpec};
        use actuarial_math::gpu::{DeltaSeedMode, VaGreeksConfig};
        use actuarial_math::scenario::config::Measure;

        for (label, settlement) in [
            ("lump_sum_pv", GmibSettlement::LumpSumPv),
            ("life_annuity_stream", GmibSettlement::LifeAnnuityStream),
        ] {
            let build_gmib_run = |use_dispatcher: bool| {
                let mut fx = multi_asset_va_fixture(1, 0.0);
                let alloc = HashMap::from([
                    (AssetClass::Equity, 0.60),
                    (AssetClass::Balanced, 0.20),
                    (AssetClass::FixedIncome, 0.20),
                ]);
                let opt = |class, expense_annual, gross_return_annual| SeparateAccountOption {
                    class,
                    expense_annual,
                    gross_return_annual,
                };
                let tpl = VaProductTemplate {
                    product_code: fx.pkey.clone(),
                    me_rate: 0.0125,
                    admin_rate: 0.0015,
                    surrender_charge: vec![0.07, 0.06, 0.05],
                    free_withdrawal_pct: 0.10,
                    gmdb: Some(GmdbSpec::rop(0.0035)),
                    glwb: None,
                    gmab: None,
                    gmmb: None,
                    gmib: Some(GmibSpec {
                        fee_rate: 0.0065,
                        fee_frequency: FeeFrequency::Annual,
                        fee_basis: FeeBasis::AccountValue,
                        growth: BenefitBaseGrowth::RollUp {
                            rate: 0.05,
                            cap_multiple: None,
                            stop_age: None,
                            stop_on_withdrawal: false,
                        },
                        default_term_years: 3,
                        guaranteed_rate: 0.05,
                        valuation_discount_rate: Some(0.025),
                        settlement,
                        election_rate: 1.0,
                    }),
                    rebalancing: Default::default(),
                    options: vec![
                        opt(AssetClass::Equity, 0.0040, 0.06),
                        opt(AssetClass::Balanced, 0.0030, 0.045),
                        opt(AssetClass::FixedIncome, 0.0020, 0.03),
                    ],
                    default_allocation: alloc,
                };
                let va = DeferredAnnuityBlockProduct::new(
                    fx.pkey.clone(),
                    60,
                    DeferredAnnuityTemplate::Variable(Box::new(tpl)),
                    HashMap::new(),
                );
                let mut orch = AlmOrchestrator::with_parallel_config(
                    HashMap::from([(
                        fx.pkey.clone(),
                        Arc::new(crate::alm::BlockProduct::DeferredAnnuity(va)),
                    )]),
                    AlmParallelConfig::sequential(),
                );
                if use_dispatcher {
                    orch = orch.with_reserve_dispatcher(Arc::new(
                        crate::alm::reserve_dispatch::LocalDispatcher::default(),
                    ));
                }
                orch = orch
                    .with_va_greeks(VaGreeksConfig {
                        enabled: true,
                        delta_mode: Some(DeltaSeedMode::EquityOnly),
                        compute_mortality: true,
                        full_engine_policy: FullEngineGreeksPolicy::BumpFullEngine,
                        ..Default::default()
                    })
                    .unwrap();

                for p in &mut fx.blocks[0].policies {
                    if let ContractState::DeferredAnnuity { state } = &mut p.contract {
                        state.gmmb_base = 0.0;
                        state.gmib_base = 160_000.0;
                        state.maturity_month = Some(36);
                    }
                }
                let mut stoch = test_rn_stochastic_config(0.70);
                stoch.num_scenarios = 16;
                stoch.scenario_template.projection_months = 72;
                stoch.scenario_template.measure = Measure::RiskNeutral;
                let assump = FlexibleAssumptions::new(&fx.mort, 0.03).with_lapse(&fx.lapse);
                let cfg = InnerLoopConfig {
                    frequency: InnerLoopFrequency::Monthly,
                    valuations: vec![InnerLoopValuation {
                        basis_name: "statutory".into(),
                        assumptions: assump.clone(),
                        reserve_fn: Arc::new(|_| 0.0),
                        premium_per_payment: None,
                        floor_at_zero: false,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    }],
                    stochastic: Some(stoch),
                };
                let (assumps, inner) = (
                    HashMap::from([(fx.pkey.clone(), assump)]),
                    HashMap::from([(fx.pkey.clone(), cfg)]),
                );
                let res = orch.run_with_diagnostics(
                    &mut fx.blocks,
                    &fx.config,
                    &fx.asset_models,
                    &fx.strategies,
                    &assumps,
                    Some(&inner),
                    None,
                    &crate::diagnostics::DiagnosticCollector::new(),
                );
                res.block_results["block_va_0"][0]
                    .va_greeks
                    .as_ref()
                    .expect("va_greeks populated")["statutory"]
                    .clone()
            };

            let ad = build_gmib_run(true);
            let fe = build_gmib_run(false);
            let ad_m = ad.mortality_cte70.expect("AD mortality");
            let fe_m = fe.mortality_cte70.expect("FullEngine mortality");
            assert!(
                ad_m.abs() > 10.0,
                "{label}: expected non-trivial GMIB mortality sensitivity, got AD={ad_m}, FE={fe_m}"
            );
            let rel = (ad_m - fe_m).abs() / fe_m.abs().max(1.0);
            assert!(
                rel < 1e-3,
                "{label}: GMIB Mortality mismatch between SimplifiedKernel AD ({ad_m:.6}) \
                 and FullEngineBump ({fe_m:.6}), rel={rel:.3e}"
            );
        }
    }

    /// `FullEngineGreeksPolicy::BumpFullEngine` extra `Delta` uses its own mode's
    /// basis both as the FD denominator and in `VaSensitivityTriple.basis` (never
    /// reusing the primary mode's basis or recording `basis: 0.0`).
    #[test]
    fn alm_va_full_engine_bump_extra_delta_uses_mode_specific_basis() {
        use actuarial_math::ad::FullEngineGreeksPolicy;
        use actuarial_math::gpu::{DeltaSeedMode, VaGreeksConfig, VaSensitivity};
        use actuarial_math::scenario::config::Measure;

        let run_case = |primary: DeltaSeedMode, extra: Vec<VaSensitivity>| {
            let res = run_va_greeks_case(
                1,
                130_000.0,
                false,
                Some(VaGreeksConfig {
                    enabled: true,
                    delta_mode: Some(primary),
                    extra_sensitivities: extra,
                    full_engine_policy: FullEngineGreeksPolicy::BumpFullEngine,
                    ..Default::default()
                }),
                16,
                Measure::RiskNeutral,
            );
            res.block_results["block_va_0"][0]
                .va_greeks
                .as_ref()
                .expect("va_greeks populated")["statutory"]
                .clone()
        };

        let standalone_tot = run_case(DeltaSeedMode::TotalAccountValue, Vec::new());
        let eq_with_extra_tot = run_case(
            DeltaSeedMode::EquityOnly,
            vec![VaSensitivity::Delta(DeltaSeedMode::TotalAccountValue)],
        );

        assert!(
            (eq_with_extra_tot.delta_basis - standalone_tot.delta_basis).abs() > 1_000.0,
            "multi-asset fixture must have distinct EquityOnly ({}) vs TotalAV ({}) bases",
            eq_with_extra_tot.delta_basis,
            standalone_tot.delta_basis
        );
        let extra = eq_with_extra_tot
            .extra_sensitivities
            .get(&VaSensitivity::Delta(DeltaSeedMode::TotalAccountValue))
            .expect("extra Delta(TotalAccountValue) present");
        assert!(
            (extra.basis - standalone_tot.delta_basis).abs() < 1e-6,
            "extra Delta basis ({}) must equal TotalAccountValue basis ({}), not 0 or EquityOnly",
            extra.basis,
            standalone_tot.delta_basis
        );
        assert!(
            (extra.mean - standalone_tot.delta_mean).abs() < 1e-9,
            "extra Delta mean ({}) must match standalone TotalAV Delta ({})",
            extra.mean,
            standalone_tot.delta_mean
        );
        assert!(
            (extra.cte70 - standalone_tot.delta_cte70).abs() < 1e-9,
            "extra Delta cte70 ({}) must match standalone TotalAV Delta ({})",
            extra.cte70,
            standalone_tot.delta_cte70
        );
    }

    /// Neither `BumpFullEngine` nor `SimplifiedKernelProxy` may silently omit VA
    /// Greeks without recording a `Severity::Error` `ReserveCalculationFailed`:
    /// - `BumpFullEngine` on a refused/mixed VA block records `ReserveCalculationFailed`.
    /// - `SimplifiedKernelProxy` when `pack_va_policies_for_basis` aborts (e.g. flat
    ///   company expenses unsupported by the kernel) records `ReserveCalculationFailed`.
    #[test]
    fn alm_va_full_engine_policies_emit_error_on_refused_or_unpackable_blocks() {
        use crate::diagnostics::{DiagnosticCategory, Severity};
        use actuarial_math::ad::FullEngineGreeksPolicy;
        use actuarial_math::gpu::{DeltaSeedMode, VaGreeksConfig};
        use actuarial_math::scenario::config::Measure;

        // 1. `BumpFullEngine` on a refused block (missing ContractState::DeferredAnnuity):
        //    must emit `ReserveCalculationFailed` instead of returning silently.
        {
            let mut fx = multi_asset_va_fixture(1, 130_000.0);
            fx.blocks[0].policies[0].contract = ContractState::None;
            fx.orch = fx
                .orch
                .with_va_greeks(VaGreeksConfig {
                    enabled: true,
                    delta_mode: Some(DeltaSeedMode::EquityOnly),
                    full_engine_policy: FullEngineGreeksPolicy::BumpFullEngine,
                    ..Default::default()
                })
                .unwrap();
            let mut stoch = test_rn_stochastic_config(0.70);
            stoch.num_scenarios = 8;
            stoch.scenario_template.measure = Measure::RiskNeutral;
            let assump = FlexibleAssumptions::new(&fx.mort, 0.03).with_lapse(&fx.lapse);
            let cfg = InnerLoopConfig {
                frequency: InnerLoopFrequency::Monthly,
                valuations: vec![InnerLoopValuation {
                    basis_name: "statutory".into(),
                    assumptions: assump.clone(),
                    reserve_fn: Arc::new(|_| 0.0),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                stochastic: Some(stoch),
            };
            let (assumps, inner) = (
                HashMap::from([(fx.pkey.clone(), assump)]),
                HashMap::from([(fx.pkey.clone(), cfg)]),
            );
            let res = fx.orch.run_with_diagnostics(
                &mut fx.blocks,
                &fx.config,
                &fx.asset_models,
                &fx.strategies,
                &assumps,
                Some(&inner),
                None,
                &crate::diagnostics::DiagnosticCollector::new(),
            );
            assert!(
                res.diagnostics.iter().any(|d| {
                    d.severity == Severity::Error
                        && d.category == DiagnosticCategory::ReserveCalculationFailed
                        && d.message.contains("VA Greeks FullEngine bump refused")
                }),
                "BumpFullEngine must emit ReserveCalculationFailed on refused block, got: {:?}",
                res.diagnostics
            );
        }

        // 2. `SimplifiedKernelProxy` when `pack_va_policies_for_basis` aborts (e.g.
        //    10-year surrender-charge schedule unsupported by the 8-year VA kernel):
        //    must emit `ReserveCalculationFailed` instead of silently skipping the basis.
        {
            let mut fx = multi_asset_va_fixture(1, 130_000.0);
            let alloc = HashMap::from([
                (AssetClass::Equity, 0.60),
                (AssetClass::Balanced, 0.20),
                (AssetClass::FixedIncome, 0.20),
            ]);
            let opt = |class, expense_annual, gross_return_annual| SeparateAccountOption {
                class,
                expense_annual,
                gross_return_annual,
            };
            let tpl = VaProductTemplate {
                product_code: fx.pkey.clone(),
                me_rate: 0.0125,
                admin_rate: 0.0015,
                surrender_charge: vec![0.07; 10], // > 8-year kernel limit -> VaPackOutcome::Aborted
                free_withdrawal_pct: 0.10,
                gmdb: Some(GmdbSpec::rop(0.0035)),
                glwb: None,
                gmab: None,
                gmmb: Some(GmmbSpec {
                    fee_rate: 0.0050,
                    fee_frequency: FeeFrequency::Monthly,
                    fee_basis: FeeBasis::BenefitBase,
                    growth: BenefitBaseGrowth::ReturnOfPremium,
                    default_term_years: 5,
                }),
                gmib: None,
                rebalancing: Default::default(),
                options: vec![
                    opt(AssetClass::Equity, 0.0040, 0.06),
                    opt(AssetClass::Balanced, 0.0030, 0.045),
                    opt(AssetClass::FixedIncome, 0.0020, 0.03),
                ],
                default_allocation: alloc,
            };
            let va = DeferredAnnuityBlockProduct::new(
                fx.pkey.clone(),
                60,
                DeferredAnnuityTemplate::Variable(Box::new(tpl)),
                HashMap::new(),
            );
            fx.orch = AlmOrchestrator::with_parallel_config(
                HashMap::from([(fx.pkey.clone(), Arc::new(BlockProduct::DeferredAnnuity(va)))]),
                AlmParallelConfig::sequential(),
            )
            .with_va_greeks(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                full_engine_policy: FullEngineGreeksPolicy::SimplifiedKernelProxy,
                ..Default::default()
            })
            .unwrap();
            let mut stoch = test_rn_stochastic_config(0.70);
            stoch.num_scenarios = 8;
            stoch.scenario_template.measure = Measure::RiskNeutral;
            let assump = FlexibleAssumptions::new(&fx.mort, 0.03).with_lapse(&fx.lapse);
            let cfg = InnerLoopConfig {
                frequency: InnerLoopFrequency::Monthly,
                valuations: vec![InnerLoopValuation {
                    basis_name: "statutory".into(),
                    assumptions: assump.clone(),
                    reserve_fn: Arc::new(|_| 0.0),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                stochastic: Some(stoch),
            };
            let (assumps, inner) = (
                HashMap::from([(fx.pkey.clone(), assump)]),
                HashMap::from([(fx.pkey.clone(), cfg)]),
            );
            let res = fx.orch.run_with_diagnostics(
                &mut fx.blocks,
                &fx.config,
                &fx.asset_models,
                &fx.strategies,
                &assumps,
                Some(&inner),
                None,
                &crate::diagnostics::DiagnosticCollector::new(),
            );
            assert!(
                res.diagnostics.iter().any(|d| {
                    d.severity == Severity::Error
                        && d.category == DiagnosticCategory::ReserveCalculationFailed
                        && d.message.contains("SimplifiedKernelProxy could not pack")
                }),
                "SimplifiedKernelProxy must emit ReserveCalculationFailed when packing aborts, got: {:?}",
                res.diagnostics
            );
        }
    }

    #[test]
    fn va_krd_reinvestment_publishes_pv_and_emits_discount_only_warning() {
        use crate::alm::VaGreeksConfig;
        use crate::diagnostics::{DiagnosticCategory, Severity};
        use actuarial_math::gpu::DeltaSeedMode;
        use actuarial_math::scenario::Measure;
        // REQ-501 & REQ-504: VA `krd_profile` publishes `krd_pv_base` + coverage onto
        // `AssetPortfolio.liability_key_rate`, drives KRD reinvestment, and emits a
        // one-time-per-block `KrdReinvestmentDiscountOnlyVa` warning.
        let curve = crate::alm::YieldCurve::new(vec![
            (3, 0.036),
            (12, 0.034),
            (24, 0.035),
            (60, 0.038),
            (120, 0.042),
            (360, 0.047),
        ]);
        let mut fx = multi_asset_va_fixture(1, 130_000.0);
        let expected_policies = fx.blocks[0].policies.len();
        fx.config.projection_months = 3;
        fx.config.economic_scenario.months = (0..=3)
            .map(|m| {
                let mut md = fx.config.economic_scenario.months[0].clone();
                md.month = m;
                md.yield_curve = Some(curve.clone());
                md
            })
            .collect();
        // Seed generous coupon-generating bond + cash so reinvest() fires on months 1..=3.
        let mut port = AssetPortfolio::new(250_000.0);
        port.bonds.push(crate::alm::BondHolding {
            holding_id: "va-seed".into(),
            par_value: 2_000_000.0,
            coupon_rate: 0.06,
            remaining_months: 60,
            purchase_yield: 0.06,
            rating: "1".into(),
            asset_class: "Corporate".into(),
            purchase_spread: 0.01,
            purchase_month: 0,
            default_charge: 0.0,
            expense_charge: 0.0,
            reset_interval_months: None,
            pik_fraction: 0.0,
            pik_rate_trigger: None,
        });
        fx.blocks[0].asset_portfolio = port;
        let krd_cfg = crate::alm::KrdImmunizationConfig {
            candidates: [12, 60, 120, 360]
                .into_iter()
                .map(|tenor_months| crate::alm::KrdCandidate {
                    tenor_months,
                    class: None,
                    min_weight: None,
                    max_weight: None,
                })
                .collect(),
            key_rate: None,
            yield_weight: 0.0,
            regularization: 1e-10,
            tenor_weights: std::collections::BTreeMap::new(),
            max_rating_weights: std::collections::BTreeMap::new(),
            max_class_weights: std::collections::BTreeMap::new(),
            max_single_class_weight: None,
            min_liquid_weight: None,
            max_illiquid_weight: None,
            min_net_yield: None,
            max_krd_age_months: Some(12),
            allow_partial_coverage: false,
        };
        let strat = crate::alm::ReinvestmentStrategy {
            cash_target: crate::alm::CashTargetMethod::Fixed(0.0),
            allocation: crate::alm::ReinvestmentStrategy::standard().allocation,
            purchase_rating: "1".into(),
            purchase_asset_class: "Corporate".into(),
            minimum_cash: 0.0,
        };
        fx.asset_models.insert(
            "block_va_0".to_string(),
            Box::new(
                crate::alm::BondPortfolioAssetModel::new()
                    .with_strategy(strat)
                    .with_dynamic(crate::alm::DynamicStrategyConfig {
                        rules: Vec::new(),
                        duration_targeting: None,
                        krd_immunization: Some(krd_cfg),
                    }),
            ),
        );
        fx.orch = fx
            .orch
            .with_va_greeks(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                compute_krd: true,
                full_engine_policy:
                    actuarial_math::ad::FullEngineGreeksPolicy::SimplifiedKernelProxy,
                ..Default::default()
            })
            .unwrap();
        let mut stoch = test_rn_stochastic_config(0.70);
        stoch.num_scenarios = 16;
        stoch.scenario_template.measure = Measure::RiskNeutral;
        let assump = FlexibleAssumptions::new(&fx.mort, 0.03).with_lapse(&fx.lapse);
        let cfg = InnerLoopConfig {
            frequency: InnerLoopFrequency::Monthly,
            valuations: vec![InnerLoopValuation {
                basis_name: "statutory".into(),
                assumptions: assump.clone(),
                reserve_fn: Arc::new(|_| 0.0),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            stochastic: Some(stoch),
        };
        let (assumps, inner) = (
            HashMap::from([(fx.pkey.clone(), assump)]),
            HashMap::from([(fx.pkey.clone(), cfg)]),
        );
        let res = fx.orch.run_with_diagnostics(
            &mut fx.blocks,
            &fx.config,
            &fx.asset_models,
            &fx.strategies,
            &assumps,
            Some(&inner),
            None,
            &crate::diagnostics::DiagnosticCollector::new(),
        );
        let bg = &res.block_results["block_va_0"][0]
            .va_greeks
            .as_ref()
            .unwrap()["statutory"];
        assert!(bg.krd_pv_base > 0.0, "expected positive VA krd_pv_base");
        assert_eq!(bg.krd_covered_policies, expected_policies);

        let blk_sum = res
            .krd_optimization
            .get("block_va_0")
            .expect("VA block krd_optimization summary");
        assert!(blk_sum.optimized_months >= 2, "summary={blk_sum:?}");
        assert_eq!(blk_sum.sources_used, vec!["va_discount_only"]);

        let va_disc_warns = res
            .diagnostics
            .iter()
            .filter(|d| {
                d.category == DiagnosticCategory::KrdReinvestmentDiscountOnlyVa
                    && d.severity == Severity::Warning
            })
            .count();
        assert_eq!(
            va_disc_warns, 1,
            "must emit exactly one VaDiscountOnly warning per block"
        );
    }

    /// `spec/va-dynamic-hedging` REQ-601: single VA contract subjected to a
    /// 1-month equity shock (`±5%`) and a 1-month parallel rate shock (`±50 bps`)
    /// verifies hedge P&L offsets first-order reserve change in BOTH sign and magnitude.
    #[test]
    fn va_dynamic_hedging_sign_and_size_one_month_equity_and_rate_shocks() {
        use crate::alm::VaGreeksConfig;
        use actuarial_math::gpu::{DeltaSeedMode, RateRhoMode};
        use actuarial_math::hedging::{DynamicHedgeConfig, HedgeGreekTarget, RebalanceFrequency};
        use actuarial_math::scenario::{AssetClass, Measure};
        use flexible_engine::VulReturnAssumption;

        let make_single_policy_run = |eq_shock: f64,
                                      rate_shock: f64,
                                      target_delta_ratio: f64,
                                      target_rho_ratio: f64,
                                      rho_mode: RateRhoMode| {
            let mut fx = test_va_fixture(1, 130_000.0);
            // Single 100%-Equity VA policy with exact monthly return `eq_shock` in month 1.
            fx.blocks[0].policies[0].vul_returns = Some(VulReturnAssumption::Scenario {
                allocations: HashMap::from([(AssetClass::Equity, 1.0)]),
                return_series: HashMap::from([(AssetClass::Equity, vec![eq_shock; 15])]),
            });
            if let ContractState::DeferredAnnuity { ref mut state } =
                fx.blocks[0].policies[0].contract
            {
                state.account_value = 100_000.0;
            }
            fx.blocks[0].asset_portfolio = AssetPortfolio::new(1_000_000.0);
            fx.config.projection_months = 1;

            let base_r = 0.04_f64;
            let base_curve = crate::alm::YieldCurve::new(vec![
                (3, base_r),
                (12, base_r),
                (60, base_r),
                (120, base_r),
                (360, base_r),
            ]);
            let r1 = base_r + rate_shock;
            let curve1 = crate::alm::YieldCurve::new(vec![
                (3, r1),
                (12, r1),
                (60, r1),
                (120, r1),
                (360, r1),
            ]);
            let mut m0 = fx.config.economic_scenario.months[0].clone();
            m0.month = 0;
            m0.risk_free_rate = base_r;
            m0.yield_curve = Some(base_curve);
            m0.equity_return = None;
            let mut m1 = m0.clone();
            m1.month = 1;
            m1.risk_free_rate = r1;
            m1.yield_curve = Some(curve1);
            m1.equity_return = Some(eq_shock);
            fx.config.economic_scenario.months = vec![m0, m1];

            let hedge_cfg = DynamicHedgeConfig {
                enabled: true,
                greek_target: Some(HedgeGreekTarget::Cte70),
                error_factor_e: Some(0.05),
                target_basis: "ag43_cte70".to_string(),
                target_delta_ratio,
                target_rho_ratio,
                rebalance_frequency: RebalanceFrequency::Monthly,
                futures_transaction_cost_bps: 0.0,
                futures_roll_cost_bps: 0.0,
                swap_transaction_cost_bps: 0.0,
                swap_roll_cost_bps: 0.0,
                include_inception_cost: false,
                ..Default::default()
            };
            fx.orch = fx
                .orch
                .with_va_common_random_numbers(true)
                .with_va_greeks(VaGreeksConfig {
                    enabled: true,
                    delta_mode: Some(DeltaSeedMode::EquityOnly),
                    rate_rho_mode: rho_mode,
                    full_engine_policy:
                        actuarial_math::ad::FullEngineGreeksPolicy::SimplifiedKernelProxy,
                    ..Default::default()
                })
                .unwrap()
                .with_dynamic_hedging(hedge_cfg)
                .unwrap();

            let mut stoch = test_rn_stochastic_config(0.70);
            stoch.num_scenarios = 256;
            stoch.scenario_template.measure = Measure::RiskNeutral;
            let assump = FlexibleAssumptions::new(&fx.mort, 0.03).with_lapse(&fx.lapse);
            let cfg = InnerLoopConfig {
                frequency: InnerLoopFrequency::Monthly,
                valuations: vec![InnerLoopValuation {
                    basis_name: "ag43_cte70".into(),
                    assumptions: assump.clone(),
                    reserve_fn: Arc::new(|_| 0.0),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                stochastic: Some(stoch),
            };
            let (assumps, inner) = (
                HashMap::from([(fx.pkey.clone(), assump)]),
                HashMap::from([(fx.pkey.clone(), cfg)]),
            );
            fx.orch.run_with_diagnostics(
                &mut fx.blocks,
                &fx.config,
                &fx.asset_models,
                &fx.strategies,
                &assumps,
                Some(&inner),
                None,
                &crate::diagnostics::DiagnosticCollector::new(),
            )
        };

        // 1a. Equity shocks (-5% crash vs +5% rally): compare delta_L(down) - delta_L(up)
        // against hedge_pnl(down) - hedge_pnl(up) so 1-month theta cancels out, isolating
        // pure first-order Delta accuracy!
        let eq_down = make_single_policy_run(-0.05, 0.0, 1.0, 0.0, RateRhoMode::DiscountOnly);
        let eq_up = make_single_policy_run(0.05, 0.0, 1.0, 0.0, RateRhoMode::DiscountOnly);
        let a0_eq = eq_down.block_results["block_va"][0]
            .hedge_attribution
            .as_deref()
            .expect("month-0 hedge attribution");
        let a1_down = eq_down.block_results["block_va"][1]
            .hedge_attribution
            .as_deref()
            .expect("month-1 down attribution");
        let a1_up = eq_up.block_results["block_va"][1]
            .hedge_attribution
            .as_deref()
            .expect("month-1 up attribution");
        assert!(
            a0_eq.equity_futures_notional < 0.0,
            "VA guarantee must establish short equity future, got {}",
            a0_eq.equity_futures_notional
        );
        assert!(
            a1_down.equity_futures_pnl > 0.0 && a1_up.equity_futures_pnl < 0.0,
            "short future must gain on -5% drop ({}) and lose on +5% rally ({})",
            a1_down.equity_futures_pnl,
            a1_up.equity_futures_pnl
        );
        let d_liab_sym = a1_down.reserve_change - a1_up.reserve_change;
        let d_hedge_sym = a1_down.equity_futures_pnl - a1_up.equity_futures_pnl;
        assert!(
            d_liab_sym > 0.0 && d_hedge_sym > 0.0,
            "symmetric equity shock: d_liab={d_liab_sym:.2}, d_hedge={d_hedge_sym:.2}"
        );
        let eq_ratio = d_hedge_sym / d_liab_sym;
        assert!(
            (0.80..=1.20).contains(&eq_ratio),
            "equity hedge P&L must match first-order reserve change (ratio={eq_ratio:.4}, \
             d_hedge={d_hedge_sym:.2}, d_liab={d_liab_sym:.2})"
        );

        // 1b. Parallel rate shocks (-50 bps vs +50 bps): verify Receive-Fixed swap
        // gains on rate drop, loses on rate rise, and has positive first-order offset.
        let rf_m = actuarial_math::hedging::monthly_financing_rate(0.04);
        let r_down =
            make_single_policy_run(rf_m, -0.005, 0.0, 1.0, RateRhoMode::RiskNeutralGbmDrift);
        let r_up = make_single_policy_run(rf_m, 0.005, 0.0, 1.0, RateRhoMode::RiskNeutralGbmDrift);
        let a0_r = r_down.block_results["block_va"][0]
            .hedge_attribution
            .as_deref()
            .expect("month-0 rate attribution");
        let a1_r_down = r_down.block_results["block_va"][1]
            .hedge_attribution
            .as_deref()
            .expect("month-1 rate down attribution");
        let a1_r_up = r_up.block_results["block_va"][1]
            .hedge_attribution
            .as_deref()
            .expect("month-1 rate up attribution");
        assert!(
            a0_r.swap_notional > 0.0,
            "VA guarantee must establish Receive-Fixed swap, got {}",
            a0_r.swap_notional
        );
        assert!(
            a1_r_down.swap_mtm_change > 0.0 && a1_r_up.swap_mtm_change < 0.0,
            "Receive-Fixed swap must gain on -50bp drop ({}) and lose on +50bp rise ({})",
            a1_r_down.swap_mtm_change,
            a1_r_up.swap_mtm_change
        );
        let d_liab_r_sym = a1_r_down.reserve_change - a1_r_up.reserve_change;
        let d_swap_sym = a1_r_down.swap_mtm_change - a1_r_up.swap_mtm_change;
        assert!(
            d_liab_r_sym > 0.0 && d_swap_sym > 0.0,
            "symmetric parallel rate shock: d_liab={d_liab_r_sym:.2}, d_swap={d_swap_sym:.2}"
        );
        let rate_ratio = d_swap_sym / d_liab_r_sym;
        assert!(
            (0.80..=1.20).contains(&rate_ratio),
            "swap MTM must match first-order rate reserve change (ratio={rate_ratio:.4}, \
             d_swap={d_swap_sym:.2}, d_liab={d_liab_r_sym:.2})"
        );
    }

    /// `spec/va-dynamic-hedging` REQ-602, REQ-603, REQ-302, REQ-304:
    /// - Disabled hedging is 0-ULP bit-identical to unconfigured.
    /// - Null-ratio hedging (`target_delta_ratio = 0, target_rho_ratio = 0`)
    ///   produces identical assets, reserves, and zero hedge ledger entries.
    /// - Stale/missing VA Greeks on carried months halt rebalancing with counted
    ///   `HedgeFallback` warnings, and non-VA blocks emit `non_va_block_skipped`.
    #[test]
    fn va_dynamic_hedging_null_case_bit_identity_and_fallbacks() {
        use crate::alm::VaGreeksConfig;
        use crate::diagnostics::{DiagnosticCategory, Severity};
        use actuarial_math::gpu::DeltaSeedMode;
        use actuarial_math::hedging::{DynamicHedgeConfig, HedgeGreekTarget, RebalanceFrequency};
        use actuarial_math::scenario::Measure;

        let run_va = |hedge_cfg: Option<DynamicHedgeConfig>, freq: InnerLoopFrequency| {
            let mut fx = multi_asset_va_fixture(1, 130_000.0);
            fx.blocks[0].policies.truncate(1);
            fx.config.projection_months = 3;
            let curve = crate::alm::YieldCurve::new(vec![(3, 0.035), (120, 0.042)]);
            fx.config.economic_scenario.months = (0..=3)
                .map(|m| {
                    let mut md = fx.config.economic_scenario.months[0].clone();
                    md.month = m;
                    md.risk_free_rate = 0.035;
                    md.yield_curve = Some(curve.clone());
                    md.equity_return = if m == 0 { None } else { Some(-0.02) };
                    md
                })
                .collect();
            fx.orch = fx
                .orch
                .with_va_common_random_numbers(true)
                .with_va_greeks(VaGreeksConfig {
                    enabled: true,
                    delta_mode: Some(DeltaSeedMode::EquityOnly),
                    full_engine_policy:
                        actuarial_math::ad::FullEngineGreeksPolicy::SimplifiedKernelProxy,
                    ..Default::default()
                })
                .unwrap();
            if let Some(hc) = hedge_cfg {
                fx.orch = fx.orch.with_dynamic_hedging(hc).unwrap();
            }
            let mut stoch = test_rn_stochastic_config(0.70);
            stoch.num_scenarios = 16;
            stoch.scenario_template.measure = Measure::RiskNeutral;
            let assump = FlexibleAssumptions::new(&fx.mort, 0.03).with_lapse(&fx.lapse);
            let cfg = InnerLoopConfig {
                frequency: freq,
                valuations: vec![InnerLoopValuation {
                    basis_name: "ag43_cte70".into(),
                    assumptions: assump.clone(),
                    reserve_fn: Arc::new(|_| 0.0),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                stochastic: Some(stoch),
            };
            let (assumps, inner) = (
                HashMap::from([(fx.pkey.clone(), assump)]),
                HashMap::from([(fx.pkey.clone(), cfg)]),
            );
            fx.orch.run_with_diagnostics(
                &mut fx.blocks,
                &fx.config,
                &fx.asset_models,
                &fx.strategies,
                &assumps,
                Some(&inner),
                None,
                &crate::diagnostics::DiagnosticCollector::new(),
            )
        };

        let unconf = run_va(None, InnerLoopFrequency::Monthly);
        let disabled = run_va(
            Some(DynamicHedgeConfig::default()),
            InnerLoopFrequency::Monthly,
        );
        let null_res = run_va(
            Some(DynamicHedgeConfig {
                enabled: true,
                greek_target: Some(HedgeGreekTarget::Cte70),
                error_factor_e: Some(0.05),
                target_delta_ratio: 0.0,
                target_rho_ratio: 0.0,
                ..Default::default()
            }),
            InnerLoopFrequency::Monthly,
        );

        let u_ms = &unconf.block_results["block_va_0"];
        let d_ms = &disabled.block_results["block_va_0"];
        let n_ms = &null_res.block_results["block_va_0"];
        assert!(unconf.hedge_summary.is_empty() && disabled.hedge_summary.is_empty());
        for ((u, d), n) in u_ms.iter().zip(d_ms.iter()).zip(n_ms.iter()) {
            assert!(u.hedge_attribution.is_none() && d.hedge_attribution.is_none());
            assert_eq!(
                u.ending_asset_portfolio.cash.to_bits(),
                d.ending_asset_portfolio.cash.to_bits()
            );
            assert_eq!(
                u.ending_asset_portfolio.market_value.to_bits(),
                d.ending_asset_portfolio.market_value.to_bits()
            );
            assert_eq!(
                u.total_reserves["ag43_cte70"].to_bits(),
                d.total_reserves["ag43_cte70"].to_bits()
            );
            // Null-ratio case matches unconfigured cash/MV/reserves with zero notionals & costs.
            assert_eq!(
                u.ending_asset_portfolio.cash.to_bits(),
                n.ending_asset_portfolio.cash.to_bits()
            );
            assert_eq!(
                u.ending_asset_portfolio.market_value.to_bits(),
                n.ending_asset_portfolio.market_value.to_bits()
            );
            let na = n.hedge_attribution.as_deref().unwrap();
            assert_eq!(na.equity_futures_notional, 0.0);
            assert_eq!(na.swap_notional, 0.0);
            assert_eq!(na.hedge_net_pnl, 0.0);
            assert_eq!(na.hedge_realized_cash_pnl, 0.0);
            assert_eq!(na.transaction_costs + na.roll_costs, 0.0);
            assert!(
                crate::alm::transaction_generator::block_level_period_cash_flows(
                    n,
                    NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                    "block_va_0",
                )
                .is_none()
            );
        }

        // Monthly rebalance against Quarterly inner loop: months 1 & 2 have no fresh
        // VA Greeks -> halt rebalance, hold prior notional, count 2 HedgeFallback warnings.
        let stale = run_va(
            Some(DynamicHedgeConfig {
                enabled: true,
                greek_target: Some(HedgeGreekTarget::Cte70),
                error_factor_e: Some(0.05),
                rebalance_frequency: RebalanceFrequency::Monthly,
                ..Default::default()
            }),
            InnerLoopFrequency::quarterly(3),
        );
        let summary = stale
            .hedge_summary
            .get("block_va_0")
            .expect("hedge summary populated");
        assert_eq!(summary.skipped_rebalance_months, 2);
        assert_eq!(summary.max_greeks_age_months, 2);
        assert_eq!(summary.fallback_reasons.get("missing_greeks"), Some(&2));
        let fallback_warns = stale
            .diagnostics
            .iter()
            .filter(|d| {
                d.category == DiagnosticCategory::HedgeFallback && d.severity == Severity::Warning
            })
            .count();
        assert_eq!(fallback_warns, 2);
        let m0_fut = stale.block_results["block_va_0"][0]
            .hedge_attribution
            .as_deref()
            .unwrap()
            .equity_futures_notional;
        let m1_attr = stale.block_results["block_va_0"][1]
            .hedge_attribution
            .as_deref()
            .unwrap();
        assert!(!m1_attr.rebalanced && m1_attr.equity_futures_notional == m0_fut);

        // Quarterly rebalance against Monthly inner loop: months 1 & 2 hold without
        // fallback warnings, month 3 rebalances on schedule.
        let qtr = run_va(
            Some(DynamicHedgeConfig {
                enabled: true,
                greek_target: Some(HedgeGreekTarget::Cte70),
                error_factor_e: Some(0.05),
                rebalance_frequency: RebalanceFrequency::Quarterly,
                ..Default::default()
            }),
            InnerLoopFrequency::Monthly,
        );
        let q_sum = qtr
            .hedge_summary
            .get("block_va_0")
            .expect("quarterly summary");
        assert_eq!(q_sum.skipped_rebalance_months, 0);
        assert_eq!(q_sum.rebalanced_months, 2); // month 0 + month 3
        let q_ms = &qtr.block_results["block_va_0"];
        assert!(!q_ms[1].hedge_attribution.as_deref().unwrap().rebalanced);
        assert!(!q_ms[2].hedge_attribution.as_deref().unwrap().rebalanced);
        assert!(q_ms[3].hedge_attribution.as_deref().unwrap().rebalanced);

        // Non-VA block (no VA policies) emits `non_va_block_skipped` warning and skips hedging.
        let mut non_va = multi_asset_va_fixture(1, 130_000.0);
        non_va.blocks[0].policies.clear();
        non_va.config.projection_months = 1;
        non_va.orch = non_va
            .orch
            .with_va_greeks(VaGreeksConfig {
                enabled: true,
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                full_engine_policy:
                    actuarial_math::ad::FullEngineGreeksPolicy::SimplifiedKernelProxy,
                ..Default::default()
            })
            .unwrap()
            .with_dynamic_hedging(DynamicHedgeConfig {
                enabled: true,
                greek_target: Some(HedgeGreekTarget::Cte70),
                error_factor_e: Some(0.05),
                ..Default::default()
            })
            .unwrap();
        let non_va_res = non_va.orch.run_with_diagnostics(
            &mut non_va.blocks,
            &non_va.config,
            &non_va.asset_models,
            &non_va.strategies,
            &HashMap::new(),
            None,
            None,
            &crate::diagnostics::DiagnosticCollector::new(),
        );
        assert!(non_va_res.hedge_summary.is_empty());
        assert!(
            non_va_res.block_results["block_va_0"]
                .iter()
                .all(|m| m.hedge_attribution.is_none())
        );
        assert!(non_va_res.diagnostics.iter().any(|d| {
            d.category == DiagnosticCategory::HedgeFallback
                && d.severity == Severity::Warning
                && d.message.contains("non_va_block_skipped")
        }));
    }

    #[test]
    fn va_pack_defers_held_flat_lapse_warning_until_horizon_exceeds_table() {
        use super::VaPackOutcome;
        use crate::alm::reserve_backstops::GpuRoutingRefusal;
        use crate::diagnostics::{DiagnosticCategory, DiagnosticCollector, Severity};
        use actuarial_math::common::rate_table::RateTableBuilder;
        use actuarial_math::policy_month::conventions::{annual_lapse, monthly_decrement};

        let fx = multi_asset_va_fixture(1, 120_000.0);
        let issue_age = fx
            .orch
            .products
            .get(&fx.pkey)
            .and_then(|p| p.as_deferred_annuity())
            .unwrap()
            .spec()
            .issue_age;
        let expected_monthly = monthly_decrement(0.04);
        fn make_cfg<'a>(
            pkey: &str,
            mort: &'a MortalityAssumptionSet,
            lapse: &'a LapseTable,
            projection_months: u32,
        ) -> HashMap<String, InnerLoopConfig<'a>> {
            let mut stoch = test_rn_stochastic_config(0.70);
            stoch.num_scenarios = 4;
            stoch.scenario_template.num_scenarios = 4;
            stoch.scenario_template.projection_months = projection_months;
            stoch.seed = 7;
            HashMap::from([(
                pkey.to_string(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "ag43".into(),
                        assumptions: FlexibleAssumptions::new(mort, 0.03).with_lapse(lapse),
                        reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
                        premium_per_payment: None,
                        floor_at_zero: true,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    }],
                    frequency: InnerLoopFrequency::Monthly,
                    stochastic: Some(stoch),
                },
            )])
        }
        let run_pack = |lapse: &LapseTable, months: u32, pols: &[(usize, &PolicyStateEntry)]| {
            let cfg = make_cfg(&fx.pkey, &fx.mort, lapse, months);
            let coll = DiagnosticCollector::new();
            let res = match fx.orch.pack_va_policies_for_basis(
                pols,
                "ag43",
                "block_va_0",
                12,
                &cfg,
                &coll,
                true,
                None,
            ) {
                VaPackOutcome::Packed(b) => Ok(b.lapse_table),
                VaPackOutcome::Aborted(r) => Err(r),
                VaPackOutcome::Empty => panic!("unexpected empty VA pack"),
            };
            (res, coll.snapshot())
        };
        let tail_cf_count = |diags: &[crate::diagnostics::Diagnostic]| {
            diags
                .iter()
                .filter(|d| {
                    d.category == DiagnosticCategory::LapseTableTailCarryForward
                        && d.severity == Severity::Info
                })
                .count()
        };
        let assert_aborted_missing =
            |res: Result<Vec<f64>, GpuRoutingRefusal>, diags: &[crate::diagnostics::Diagnostic]| {
                assert_eq!(
                    res,
                    Err(GpuRoutingRefusal::IneligibleMechanic(
                        "missing_table_lookup"
                    ))
                );
                assert!(diags.iter().any(|d| {
                    d.category == DiagnosticCategory::AssumptionsMissing
                        && d.severity == Severity::Warning
                }));
                assert_eq!(tail_cf_count(diags), 0);
            };
        let dense = |name: &str, age_lo: u32, age_hi: u32, py_lo: u32, py_hi: u32| {
            let rt = RateTableBuilder::new(name)
                .add_dimension("issue_age", age_lo, age_hi)
                .add_dimension("policy_year", py_lo, py_hi)
                .build_with_fill(40.0)
                .unwrap();
            (rt.clone(), LapseTable::from_rate_table(&rt, name).unwrap())
        };

        let pol = &fx.blocks[0].policies[0];
        let mut pol_long = pol.clone();
        if let ContractState::DeferredAnnuity { ref mut state } = pol_long.contract {
            state.maturity_month = Some(420);
        }
        let mut pol_m13 = pol_long.clone();
        pol_m13.state.policy_month = 13;
        pol_m13.state.attained_age_months = issue_age * 12 + 12;

        // 1. Simple 30-year table: short horizon silent; long horizon holds flat + Info diag.
        let simple = LapseTable::new_simple(
            vec![0.04; 30],
            LapseMetadata::new(
                "va_lapse_30yr".into(),
                "T".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            30,
        )
        .unwrap();
        let (tbl, d) = run_pack(&simple, 120, &[(0, pol)]);
        assert!((tbl.unwrap()[0] - expected_monthly).abs() < 1e-12);
        assert!(!simple.held_flat_notice_raised() && tail_cf_count(&d) == 0);
        let (tbl, d) = run_pack(&simple, 420, &[(0, &pol_long)]);
        let tbl = tbl.unwrap();
        assert!(tbl[30] > 0.0 && tbl[30] == tbl[29]);
        assert!(simple.held_flat_notice_raised() && tail_cf_count(&d) == 1);

        // 2. Dense RateTable covering issue_age (F1): short silent; long matches CPU annual_lapse.
        let (dense_rt, dense_lapse) = dense(
            "va_dense_30yr",
            issue_age.saturating_sub(5),
            issue_age + 5,
            1,
            30,
        );
        let (tbl, d) = run_pack(&dense_lapse, 120, &[(0, pol)]);
        let tbl = tbl.unwrap();
        assert!((tbl[0] - expected_monthly).abs() < 1e-12);
        assert!((tbl[29] - expected_monthly).abs() < 1e-12);
        assert!(!dense_lapse.held_flat_notice_raised() && tail_cf_count(&d) == 0);
        let (tbl, d) = run_pack(&dense_lapse, 420, &[(0, &pol_long)]);
        let tbl = tbl.unwrap();
        let cpu_yr31 = monthly_decrement(annual_lapse(Some(&dense_lapse), issue_age, 31));
        assert!(tbl[29] > 0.0 && (tbl[29] - expected_monthly).abs() < 1e-12);
        assert!(tbl[30] > 0.0 && (tbl[30] - cpu_yr31).abs() < 1e-12);
        assert!(dense_lapse.held_flat_notice_raised() && tail_cf_count(&d) == 1);

        // 3. Uncovered issue age (F2) & 4. invalid terminal rate -1.0/1000 (F3) -> refuse block.
        let (_, uncovered) = dense("va_dense_uncovered", 150, 270, 1, 30);
        let (out, d) = run_pack(&uncovered, 420, &[(0, &pol_long)]);
        assert_aborted_missing(out, &d);

        let mut invalid_rt = dense_rt;
        invalid_rt.set(&[issue_age, 30], -1.0).unwrap();
        let invalid = LapseTable::from_rate_table(&invalid_rt, "va_dense_invalid").unwrap();
        let (out, d) = run_pack(&invalid, 420, &[(0, &pol_long)]);
        assert_aborted_missing(out, &d);

        // 5. Missing inactive year 1 on month-13 policy (F4): packs alone; mixed block refuses.
        let (_, yr2) = dense(
            "va_dense_yr2_30",
            issue_age.saturating_sub(5),
            issue_age + 5,
            2,
            30,
        );
        let (tbl, d) = run_pack(&yr2, 408, &[(0, &pol_m13)]);
        let tbl = tbl.unwrap();
        assert!((tbl[29] - expected_monthly).abs() < 1e-12);
        assert!((tbl[30] - expected_monthly).abs() < 1e-12);
        assert!(
            !d.iter()
                .any(|x| x.category == DiagnosticCategory::AssumptionsMissing)
        );
        assert_eq!(tail_cf_count(&d), 1);

        let (out, d) = run_pack(&yr2, 408, &[(0, &pol_m13), (1, &pol_long)]);
        assert_aborted_missing(out, &d);
    }
}
