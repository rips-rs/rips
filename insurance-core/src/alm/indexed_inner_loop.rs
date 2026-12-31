//! ALM inner-loop stochastic reserve dispatch for RILA (`KernelId::Rila`) and
//! IUL (`KernelId::Iul`) blocks.
//!
//! Standard procedure (codified in `AGENTS.md`, `actuarial-math/AGENTS.md`, and
//! `insurance-core/AGENTS.md`): every `KernelId` registered in
//! [`actuarial_math::gpu::KernelRegistry`] is wired end-to-end into
//! [`AlmOrchestrator::compute_block_reserves_impl`], gated by its wildcard-free
//! product allow-list, preserving all-or-nothing block CTE and truthful
//! `model_tier` tagging, and emitting structured `Diagnostic` warnings whenever
//! a block falls back to `FullEngine` (zero silent degradation).

use std::collections::{HashMap, HashSet};

use actuarial_math::decrement::LapseLookupParams;
use actuarial_math::fixed::ProjectionAssumptions;
use actuarial_math::gpu::{
    AggregateReservePaths, GpuInnerLoopConfig, IUL_FLAG_CHARGE_PRO_RATA,
    IUL_FLAG_CREDIT_BEFORE_COI, IUL_FLAG_DB_INCREASING, IUL_FLAG_ELIGIBLE_AVG_MONTHLY,
    IUL_FLAG_MATURES_AT_HORIZON, IulPolicyF64, RilaPackInputs, RilaPolicyF64,
    aggregate_reserve_from_ncf, pack_rila_policy, run_iul_ncf_cpu_f64, run_rila_ncf_cpu_f64,
    vm20_sr_discount_table_from_refs,
};
use actuarial_math::gpvad::{
    AccumulationMode, AggregateCashFlows, AggregateReserveProvenance, CteAggregationGrouping,
    DiscountPathSource, ReserveModelTier, StartingAssets, aggregate_cte,
};
use actuarial_math::interest::DiscountSource;
use actuarial_math::mortality::get_effective_mortality_rate;
use actuarial_math::policy_month::conventions::monthly_rate as annual_decrement_to_monthly;
use actuarial_math::policy_month::deferred_annuity::{CreditingTerms, DeferredAnnuityFamily};
use actuarial_math::policy_month::{PolicyClock, PolicyMonthState, PremiumTerms, step_month};
use actuarial_math::scenario::VulReturnAssumption;
use actuarial_math::scenario::asset_class::AssetClass;
use actuarial_math::scenario::generator::GeneratedScenario;
use chrono::NaiveDate;
use flexible_engine::charges::{ChargeBasis, ChargeFrequency};
use flexible_engine::fund_bucket::{BucketVariant, ChargeDeductionStrategy, EligibleValueMethod};
use flexible_engine::inner_loop::InnerLoopAccumulator;
use flexible_engine::types::{CycleStep, DeathBenefitOption, ProjectionBasis};
use flexible_engine::{InnerLoopConfig, InnerLoopValuation};

use super::inner_loop::{
    ReserveComputeContext, build_gpu_coi_discount_rate_monthly,
    extract_gpu_expense_charges_for_basis, generate_inner_scenarios, gpu_recipe_unsupported_reason,
    recipe_premium_mode_for_entry, resolve_derive_discount_from_econ, resolve_gpu_premium_schedule,
};
use super::stochastic_dispatch::{
    BlockEligibility, FamilyClassification, StagedDispatchCommit, StochasticDispatchOutcome,
    collect_block_eligibility, collect_subgroup_basis_names, dispatch_local_gpu_or_cpu_mirror,
    record_alm_warning, record_kernel_refusal_with_gap,
};
use super::va_inner_loop::{
    build_va_carry_seeds, evaluate_full_engine_commissions, evaluate_va_full_engine_expenses,
    partition_by_cte_grouping, stochastic_provenance_key,
};
use super::{AlmOrchestrator, ContractState, PolicyStateEntry};
use crate::diagnostics::{
    Diagnostic, DiagnosticCategory, DiagnosticCollector, DiagnosticContext, Severity,
};

/// Probe whether `reserve_fn` matches the standard net-PV formula
/// `acc.pv_benefits - acc.pv_premiums` modeled by the indexed GPU/IR kernels (F6)
/// and AD Key-Rate Duration.
pub(super) fn reserve_fn_is_standard_net_pv(
    reserve_fn: &dyn Fn(&InnerLoopAccumulator) -> f64,
) -> bool {
    let probes = [
        InnerLoopAccumulator {
            pv_benefits: 1_000.0,
            pv_premiums: 300.0,
            pv_charges: 120.0,
            pv_expenses: 75.0,
            final_account_value: 500.0,
            final_surrender_value: 450.0,
            months_projected: 36,
        },
        InnerLoopAccumulator {
            pv_benefits: 2_400.0,
            pv_premiums: 150.0,
            pv_charges: 85.0,
            pv_expenses: 220.0,
            final_account_value: 950.0,
            final_surrender_value: 875.0,
            months_projected: 60,
        },
    ];
    probes.iter().all(|p| {
        let got = reserve_fn(p);
        let expected = p.pv_benefits - p.pv_premiums;
        got.is_finite() && (got - expected).abs() <= 1e-9 * expected.abs().max(1.0)
    })
}

/// Gate `InnerLoopValuation` assumptions/closures that `KernelId::Rila` and
/// `KernelId::Iul` do not model, routing the block to `FullEngine` instead of
/// silently ignoring them (F6). Returns a typed [`KernelRefusalReason`] checked
/// against the exhaustive fallback capability table.
fn indexed_assumptions_unsupported_reason(
    valuation: &InnerLoopValuation<'_>,
) -> Option<super::reserve_backstops::KernelRefusalReason> {
    use super::reserve_backstops::KernelRefusalReason;
    if valuation.assumptions.expenses.is_some() {
        return Some(KernelRefusalReason::CompanyExpenses);
    }
    if !valuation.assumptions.commissions.is_empty() {
        return Some(KernelRefusalReason::Commissions);
    }
    if valuation.assumptions.discount_source.is_some()
        || valuation.assumptions.discount_curves_per_step.is_some()
        || valuation.assumptions.discount_derive.is_some()
    {
        return Some(KernelRefusalReason::SpotOrPerStepDiscountCurves);
    }
    if valuation.assumptions.mortality.improvement.is_some() {
        return Some(KernelRefusalReason::GenerationalMortalityImprovement);
    }
    if !reserve_fn_is_standard_net_pv(valuation.reserve_fn.as_ref()) {
        return Some(KernelRefusalReason::CustomReserveFn);
    }
    None
}

/// Record a structured `ProjectionTruncated` warning when an indexed kernel or
/// FullEngine inner projection ends at `projection_months` with surviving
/// obligations / account value (F4).
#[expect(clippy::too_many_arguments)]
fn record_indexed_horizon_truncation_diagnostic(
    collector: &DiagnosticCollector,
    kernel_label: &str,
    tag: &str,
    block_id: &str,
    basis_name: &str,
    alm_month: u32,
    horizon_months: u32,
    truncated_count: usize,
    max_needed_months: u32,
) {
    if truncated_count == 0 {
        return;
    }
    tracing::warn!(
        block = %block_id,
        basis = %basis_name,
        month = alm_month,
        kernel = kernel_label,
        truncated_policies = truncated_count,
        horizon_months,
        max_needed_months,
        "indexed inner projection horizon truncates post-horizon obligations ({tag})"
    );
    collector.record(Diagnostic {
        severity: Severity::Warning,
        category: DiagnosticCategory::ProjectionTruncated,
        context: DiagnosticContext::alm(block_id, alm_month),
        message: format!(
            "{kernel_label} block '{block_id}' basis '{basis_name}': {truncated_count} policy(ies) \
             truncated at projection_months={horizon_months} (max_needed={max_needed_months}m) \
             with surviving obligations ({tag})"
        ),
    });
}

/// Bitmask of attained-age years (`0..120`) covered by `[min_age_month..=max_age_month]`.
/// Merging policy coverage via bitwise OR lets RILA/IUL dispatch build and
/// validate mortality tables once per distinct `(product_key, issue_age)` cell
/// instead of once per policy, while remaining exact even across disjoint
/// age ranges.
#[inline]
fn attained_age_year_mask(min_age_month: u32, max_age_month: u32) -> u128 {
    if min_age_month > 1439 {
        return 0;
    }
    let lo_age = min_age_month / 12;
    let hi_age = max_age_month.min(1439) / 12;
    if lo_age > hi_age {
        return 0;
    }
    let width = hi_age - lo_age + 1;
    ((1_u128 << width) - 1) << lo_age
}

/// Bitmask of 1-indexed policy years (`1..=60`, stored at bit `year - 1`)
/// covered by `[start_policy_year..=end_policy_year]`.
#[inline]
fn policy_year_mask(start_policy_year: u32, end_policy_year: u32) -> u64 {
    let lo_yr = start_policy_year.max(1);
    let hi_yr = end_policy_year.min(60);
    if lo_yr > hi_yr {
        return 0;
    }
    let width = hi_yr - lo_yr + 1;
    ((1_u64 << width) - 1) << (lo_yr - 1)
}

/// 1440-month attained-age mortality table (monthly decrement rates) in `f64`,
/// matching the indexing convention of `rila_inner_loop.wgsl` and
/// `iul_inner_loop.wgsl` (`age_idx = min(age0 + m, 1439)`).
///
/// Looks up `(issue_age, policy_year)` once per attained-age year (`0..120`)
/// and fills all 12 months of that year (preserving select-period mortality
/// for homogeneous issue-age cells; mixed issue ages on a select table fail
/// the cell homogeneity check and route to `FullEngine`), rejects generational
/// mortality improvement, and validates coverage for every attained-age year
/// whose bit is set in `active_age_mask` instead of defaulting missing rates
/// to `0.0` (F6).
fn build_indexed_mortality_table_f64(
    valuation: &InnerLoopValuation<'_>,
    issue_age: u32,
    active_age_mask: u128,
) -> Result<Vec<f64>, &'static str> {
    let mort = &valuation.assumptions.mortality;
    if mort.improvement.is_some() {
        return Err("generational mortality improvement requires FullEngine");
    }
    let uw = valuation.assumptions.underwriting;
    let mut table = vec![0.0_f64; 1440];
    for attained_age in 0..120_u32 {
        let qx_opt = if attained_age >= issue_age {
            let policy_year = attained_age - issue_age + 1;
            get_effective_mortality_rate(mort, uw, issue_age, policy_year, None)
        } else {
            get_effective_mortality_rate(mort, uw, attained_age, 1, None)
        };
        if let Some(annual_qx) = qx_opt {
            let monthly = annual_decrement_to_monthly(annual_qx);
            let start = (attained_age * 12) as usize;
            table[start..start + 12].fill(monthly);
        } else if (active_age_mask & (1_u128 << attained_age)) != 0 {
            return Err("mortality lookup missing within active horizon");
        }
    }
    Ok(table)
}

/// 720-month policy-duration lapse table (monthly decrement rates) in `f64`,
/// matching `rila_inner_loop.wgsl` and `iul_inner_loop.wgsl`
/// (`dur_idx = min(cur_month - 1, lapse_len - 1)`).
///
/// Looks up `(issue_age, policy_year)` once per policy year (`1..=60`) and
/// fills all 12 months of that year, returning `Err` if a configured lapse
/// table is missing any active policy year in `active_policy_year_mask` (F6).
fn build_indexed_lapse_table_f64(
    valuation: &InnerLoopValuation<'_>,
    issue_age: u32,
    active_policy_year_mask: u64,
) -> Result<(Vec<f64>, Option<u32>), &'static str> {
    let Some(lapse) = valuation.assumptions.lapse else {
        return Ok((Vec::new(), None));
    };
    let mut table = vec![0.0_f64; 720];
    let mut first_held_yr: Option<u32> = None;
    for policy_year in 1..=60_u32 {
        let params = LapseLookupParams {
            issue_age,
            policy_year,
        };
        let active = (active_policy_year_mask & (1_u64 << (policy_year - 1))) != 0;
        // Years past the table's end hold its last tabulated rate flat
        // (`LapseTable::holds_flat_at`); defer announcement to caller so
        // structured diagnostics emit only for years this run reaches.
        let annual_w = match lapse.checked_base_rate_unannounced(&params) {
            Some(rate) => {
                if active && lapse.holds_flat_at(policy_year) && first_held_yr.is_none() {
                    first_held_yr = Some(policy_year);
                }
                rate
            }
            None if active => {
                return Err("lapse lookup missing within active horizon");
            }
            None => 0.0,
        };
        if annual_w != 0.0 {
            let monthly = annual_decrement_to_monthly(annual_w);
            let start = ((policy_year - 1) * 12) as usize;
            table[start..start + 12].fill(monthly);
        }
    }
    Ok((table, first_held_yr))
}

/// 1440-month attained-age COI table (monthly per-$1 NAAR rates) in `f64`,
/// matching `iul_inner_loop.wgsl` (`coi_rate = coi_table[min(age_idx, coi_len - 1)]`).
fn build_indexed_coi_table_f64(
    ul: &flexible_engine::UniversalLifeProduct,
    valuation: &InnerLoopValuation<'_>,
    fallback_mort: &[f64],
) -> Vec<f64> {
    let coi_table_for_basis = match valuation.assumptions.projection_basis {
        ProjectionBasis::Current => valuation.assumptions.coi_table,
        ProjectionBasis::Guaranteed => valuation
            .assumptions
            .guaranteed_coi_table
            .or(valuation.assumptions.coi_table),
    };
    let Some(coi_rate_table) = coi_table_for_basis else {
        return Vec::new();
    };
    let mut table = vec![0.0_f64; 1440];
    for attained_age in 0..120_u32 {
        let policy_year = attained_age.saturating_sub(ul.issue_age) + 1;
        let start = (attained_age * 12) as usize;
        let monthly_rate = coi_rate_table
            .get(&[ul.issue_age, policy_year])
            .or_else(|| coi_rate_table.get(&[attained_age, 1]))
            .map(|annual_per_1000| ul.coi_rate_convention.to_monthly(annual_per_1000) / 1000.0)
            .unwrap_or(fallback_mort[start]);
        table[start..start + 12].fill(monthly_rate);
    }
    table
}

fn tables_match(a: &[f64], b: &[f64]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(&x, &y)| (x - y).abs() <= 1e-12)
}

/// Extract month-major `[m * num_scenarios + s]` equity returns and optional
/// dynamic MVR (risk-free short/10y rate) from generated inner scenarios.
fn extract_equity_and_mvr_month_major(
    scenarios: &[GeneratedScenario],
    max_months: usize,
) -> Result<(Vec<f64>, Vec<f64>), &'static str> {
    let s_count = scenarios.len();
    let mut eq = vec![0.0_f64; max_months * s_count];
    let mut mvr = vec![0.0_f64; max_months * s_count];
    for (s, scen) in scenarios.iter().enumerate() {
        for m in 0..max_months {
            let Some(sm) = scen.months.get(m) else {
                break;
            };
            let Some(r_eq) = sm
                .asset_class_returns
                .as_ref()
                .and_then(|v| {
                    v.iter()
                        .find(|(c, _)| *c == AssetClass::Equity)
                        .map(|&(_, r)| r)
                })
                .or(sm.equity_return)
            else {
                return Err("inner scenarios lack Equity return series");
            };
            eq[m * s_count + s] = r_eq;
            mvr[m * s_count + s] = sm.risk_free_rate;
        }
    }
    Ok((eq, mvr))
}

/// Resolve the active [`DiscountSource`] for an indexed `FullEngine` valuation
/// firing at `alm_month` (#496 / H3), honoring per-step spot curves, Mode-3
/// yield-derived curves, static spot/forward curves, and flat scalar rates in
/// the exact precedence order used by `inner_loop.rs`.
fn resolve_indexed_discount_source(
    valuation: &InnerLoopValuation<'_>,
    alm_month: u32,
    econ: &super::types::MonthlyEconomicData,
    credit_spreads: Option<&super::GradedCreditSpreads>,
) -> Result<DiscountSource, String> {
    if let Some(map) = &valuation.assumptions.discount_curves_per_step {
        map.get(&alm_month)
            .map(|curve| DiscountSource::Curve(curve.clone()))
            .ok_or_else(|| {
                format!("curves_per_step: no spot curve for valuation month {alm_month}")
            })
    } else if let Some(params) = &valuation.assumptions.discount_derive {
        resolve_derive_discount_from_econ(params, econ, credit_spreads, alm_month)
    } else if let Some(ds) = &valuation.assumptions.discount_source {
        Ok(ds.clone())
    } else {
        Ok(DiscountSource::Flat(valuation.assumptions.discount_rate))
    }
}

/// Precompute monthly discount factors `df[m]` for `m in 0..horizon`.
///
/// For `DiscountSource::Flat(r)` this uses the exact multiplicative recurrence
/// `df *= 1 / (1 + ((1 + r)^(1/12) - 1))` to preserve bit-equivalence with the
/// prior flat-rate path; for spot/forward curves it calls
/// [`DiscountSource::discount_factor_at_offset`].
fn discount_factors_for_horizon(source: &DiscountSource, horizon: usize) -> Vec<f64> {
    let mut dfs = Vec::with_capacity(horizon);
    match source {
        DiscountSource::Flat(r) => {
            let monthly_disc = actuarial_math::interest::monthly_equivalent(*r);
            let v_step = 1.0 / (1.0 + monthly_disc);
            let mut df = 1.0_f64;
            for _ in 0..horizon {
                dfs.push(df);
                df *= v_step;
            }
        }
        DiscountSource::Curve(_) | DiscountSource::ForwardSeries { .. } => {
            for m in 0..horizon {
                dfs.push(source.discount_factor_at_offset(m));
            }
        }
    }
    dfs
}

fn discount_source_provenance_label(source: &DiscountSource) -> &'static str {
    match source {
        DiscountSource::Flat(_) => "valuation_discount_rate",
        DiscountSource::Curve(_) => "valuation_discount_curve",
        DiscountSource::ForwardSeries { .. } => "valuation_discount_forward_series",
    }
}

fn discount_sources_match(a: &DiscountSource, b: &DiscountSource) -> bool {
    match (a, b) {
        (DiscountSource::Flat(ra), DiscountSource::Flat(rb)) => (ra - rb).abs() <= 1e-12,
        (DiscountSource::Curve(ca), DiscountSource::Curve(cb)) => {
            ca.nodes().len() == cb.nodes().len()
                && ca
                    .nodes()
                    .iter()
                    .zip(cb.nodes())
                    .all(|((ta, ra), (tb, rb))| ta == tb && (ra - rb).abs() <= 1e-12)
        }
        (
            DiscountSource::ForwardSeries {
                cumulative_factors: fa,
                terminal_monthly_df: ta,
            },
            DiscountSource::ForwardSeries {
                cumulative_factors: fb,
                terminal_monthly_df: tb,
            },
        ) => {
            (ta - tb).abs() <= 1e-12
                && fa.len() == fb.len()
                && fa
                    .iter()
                    .zip(fb.iter())
                    .all(|(x, y)| (x - y).abs() <= 1e-12)
        }
        _ => false,
    }
}

/// Aggregate block-level monthly net cash flows into a stochastic reserve for
/// RILA / IUL, honoring `gpvad_source` (VM-20 GPVAD) when configured and
/// `discount_source` (spot/per-step/derived curves or flat scalar rate) otherwise.
#[expect(clippy::too_many_arguments)]
fn aggregate_indexed_reserve(
    orchestrator: &AlmOrchestrator,
    agg_ncf: &AggregateCashFlows,
    scenarios: &[GeneratedScenario],
    valuation: &InnerLoopValuation<'_>,
    discount_source: Option<&DiscountSource>,
    cte_level: f64,
    av_total: f64,
    csv_total: f64,
    max_months: usize,
    used_gpu: bool,
    model_tier: ReserveModelTier,
) -> (f64, AggregateReserveProvenance) {
    let s_count = scenarios.len();
    let accumulation_mode = if used_gpu {
        AccumulationMode::GpuWorkgroupF32Neumaier
    } else {
        AccumulationMode::ExactCpuF64
    };
    if orchestrator.gpvad_source(valuation, true).is_some()
        && let Some(gpvad_cfg) = orchestrator.gpvad.as_ref()
    {
        let scen_refs: Vec<&GeneratedScenario> = scenarios.iter().collect();
        let disc_table = vm20_sr_discount_table_from_refs(&scen_refs, max_months as u32);
        let fallback_disc = valuation.assumptions.discount_rate;
        let monthly_earned = actuarial_math::interest::monthly_equivalent(fallback_disc) as f32;
        let paths = AggregateReservePaths {
            num_scenarios: s_count as u32,
            max_months: max_months as u32,
            credited_rates: vec![monthly_earned; max_months * s_count],
            earned_rates: vec![monthly_earned; max_months * s_count],
            discount_rates_annual: disc_table,
            discount_source: DiscountPathSource::Vm20Treasury105,
        };
        let gpu_cfg = GpuInnerLoopConfig {
            num_scenarios: s_count as u32,
            max_months: max_months as u32,
            discount_rate: fallback_disc,
            cte_level,
            starting_assets: StartingAssets {
                amount: av_total.max(0.0),
                basis: gpvad_cfg.starting_asset_basis,
            },
            cash_surrender_value: csv_total.max(0.0),
            ..Default::default()
        };
        let res = aggregate_reserve_from_ncf(agg_ncf, &paths, &gpu_cfg);
        let mut prov = gpu_cfg.provenance(paths.discount_source, 1, accumulation_mode);
        prov.model_tier = model_tier;
        (res.stochastic_reserve.max(0.0), prov)
    } else {
        let owned_flat;
        let effective_source = match discount_source {
            Some(ds) => ds,
            None => {
                owned_flat = DiscountSource::Flat(valuation.assumptions.discount_rate);
                &owned_flat
            }
        };
        let dfs = discount_factors_for_horizon(effective_source, max_months);
        let mut scenario_pvs = Vec::with_capacity(s_count);
        for s in 0..s_count {
            let mut pv = 0.0_f64;
            for (m, &df) in dfs.iter().enumerate() {
                pv += -agg_ncf.get(m, s) * df;
            }
            if valuation.floor_at_zero {
                pv = pv.max(0.0);
            }
            scenario_pvs.push(pv);
        }
        let raw_cte = aggregate_cte(&scenario_pvs, cte_level).cte;
        let reserve = if valuation.floor_at_zero {
            raw_cte.max(0.0)
        } else {
            raw_cte
        };
        let prov = AggregateReserveProvenance {
            regulatory_basis: "cte_pv_ncf".to_string(),
            starting_asset_basis: "none".to_string(),
            starting_assets: 0.0,
            discount_path_source: discount_source_provenance_label(effective_source).to_string(),
            cash_flow_timing: "end_of_month".to_string(),
            cte_level,
            num_scenarios: s_count as u32,
            allocation_basis: "account_value".to_string(),
            num_tiles: 1,
            accumulation_mode,
            post_cte_adjustment: 0.0,
            earned_rate_source: None,
            model_tier,
        };
        (reserve, prov)
    }
}

/// Check whether a `UniversalLifeProduct`'s structured charges can be faithfully
/// represented by `IulPolicyF64`'s constant monthly / per-premium charge scalars.
fn iul_charge_unsupported_reason(
    ul: &flexible_engine::UniversalLifeProduct,
    basis: ProjectionBasis,
) -> Option<&'static str> {
    if ul.charges.is_empty() {
        return None;
    }
    for charge in &ul.charges {
        let has_sched = match basis {
            ProjectionBasis::Current => charge.schedule.as_ref().is_some_and(|s| s.len() > 1),
            ProjectionBasis::Guaranteed => charge
                .guaranteed_schedule
                .as_ref()
                .or(charge.schedule.as_ref())
                .is_some_and(|s| s.len() > 1),
        };
        if has_sched {
            return Some("duration-varying IUL charge schedule requires FullEngine");
        }
        if matches!(charge.frequency, ChargeFrequency::Annual) {
            return Some("annual-frequency IUL structured charge requires FullEngine");
        }
        if matches!(charge.frequency, ChargeFrequency::PerPremium)
            && !matches!(charge.basis, ChargeBasis::PercentOfPremium)
        {
            return Some("per-premium non-PercentOfPremium IUL charge requires FullEngine");
        }
    }
    None
}

/// Enforce homogeneity of a shared lookup table across product cells within a
/// single indexed GPU/IR kernel batch (F12).
fn ensure_homogeneous_table(
    slot: &mut Option<Vec<f64>>,
    candidate: Vec<f64>,
    label: &'static str,
) -> Result<(), &'static str> {
    if let Some(existing) = slot.as_ref() {
        if !tables_match(existing, &candidate) {
            return Err(label);
        }
    } else {
        *slot = Some(candidate);
    }
    Ok(())
}

/// Compute aggregate inforce-weighted `(account_value, surrender_value)` totals
/// across a batch of firing policies (F12).
fn compute_batch_av_and_csv(batch_entries: &[(usize, &PolicyStateEntry, usize)]) -> (f64, f64) {
    let av_total: f64 = batch_entries
        .iter()
        .map(|&(_, e, _)| e.state.account_value * e.state.inforce)
        .sum();
    let csv_total: f64 = batch_entries
        .iter()
        .map(|&(_, e, _)| e.state.surrender_value * e.state.inforce)
        .sum();
    (av_total, csv_total)
}

type IndexedScenarioTriple<'a> = (&'a [GeneratedScenario], &'a [f64], &'a [f64]);

/// Per-firing scenario cache hoisted outside the per-basis loop so multi-basis
/// RILA and IUL runs sharing the same inner stochastic generator reuse both
/// [`GeneratedScenario`] paths and month-major `(equity, mvr)` arrays without
/// regenerating per basis (F12).
#[derive(Default)]
struct IndexedScenarioCache {
    scenarios: HashMap<String, Vec<GeneratedScenario>>,
    extracted: HashMap<(String, usize), (Vec<f64>, Vec<f64>)>,
    generation_calls: usize,
}

impl IndexedScenarioCache {
    fn key(stoch: &flexible_engine::StochasticInnerConfig) -> String {
        format!(
            "{}|{}|{}|{:?}",
            stoch.num_scenarios,
            stoch.seed,
            stoch.scenario_template.projection_months,
            stoch.scenario_template
        )
    }

    fn get_or_generate(
        &mut self,
        stoch: &flexible_engine::StochasticInnerConfig,
        factors: [f64; 3],
        alm_month: u32,
    ) -> Option<&[GeneratedScenario]> {
        let key = Self::key(stoch);
        if !self.scenarios.contains_key(&key) {
            self.generation_calls += 1;
            let generated = generate_inner_scenarios(stoch, factors, alm_month)?;
            self.scenarios.insert(key.clone(), generated);
        }
        self.scenarios.get(&key).map(Vec::as_slice)
    }

    fn get_or_extract_equity_and_mvr(
        &mut self,
        stoch: &flexible_engine::StochasticInnerConfig,
        factors: [f64; 3],
        alm_month: u32,
        max_months: usize,
    ) -> Result<IndexedScenarioTriple<'_>, &'static str> {
        let key = Self::key(stoch);
        if !self.scenarios.contains_key(&key) {
            self.generation_calls += 1;
            let generated = generate_inner_scenarios(stoch, factors, alm_month)
                .ok_or("inner scenario generation failed")?;
            self.scenarios.insert(key.clone(), generated);
        }
        let ext_key = (key.clone(), max_months);
        if !self.extracted.contains_key(&ext_key) {
            let scens = self.scenarios.get(&key).expect("populated above");
            let pair = extract_equity_and_mvr_month_major(scens, max_months)?;
            self.extracted.insert(ext_key.clone(), pair);
        }
        let scens = self
            .scenarios
            .get(&key)
            .expect("populated above")
            .as_slice();
        let (eq, mvr) = self.extracted.get(&ext_key).expect("populated above");
        Ok((scens, eq.as_slice(), mvr.as_slice()))
    }
}

/// Check whether a `PolicyState` carries open mid-term index segments or a bucket
/// deficit that `IulGpuPolicy` (which packs opening AV into `holding_av`) cannot
/// represent without silent state loss.
fn iul_state_unsupported_reason(state: &flexible_engine::PolicyState) -> Option<&'static str> {
    if state.bucket_deficit > 0.0 {
        return Some("IUL bucket_deficit > 0 requires FullEngine");
    }
    if let Some(buckets) = state.buckets.as_ref() {
        for b in buckets.buckets() {
            match b {
                BucketVariant::IndexSegment(seg) if !seg.settled && seg.current_value > 0.0 => {
                    return Some("mid-term open IUL index segments require FullEngine");
                }
                BucketVariant::NewMoneyRate(nm) if !nm.rolled && nm.value > 0.0 => {
                    return Some("open NewMoneyRate cohorts require FullEngine");
                }
                _ => {}
            }
        }
    }
    None
}

impl AlmOrchestrator {
    /// Dispatch stochastic inner-loop reserves for RILA (`DeferredAnnuity` with
    /// `Crediting::IndexLinked`) blocks via `KernelId::Rila`.
    ///
    /// Opt-in (F2): runs only when `selected_tier == SimplifiedKernel` and a
    /// `reserve_dispatcher` is attached (otherwise RILA routes cleanly through
    /// [`Self::compute_rila_full_engine_stochastic_reserves`] with
    /// `ReserveModelTier::FullEngine`, F1). Enforces the configured
    /// [`CteAggregationGrouping`] (F3), assumption/feature fidelity gates (F6),
    /// and horizon-truncation diagnostics (F4).
    #[expect(clippy::too_many_arguments)]
    pub(super) fn dispatch_rila_stochastic_reserves<'a>(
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
        use super::reserve_backstops::KernelRefusalReason as R;
        use super::stochastic_dispatch::{StochasticDispatchOutcome as Out, classify_execution};
        let outcome = StochasticDispatchOutcome::default();
        if selected_tier != ReserveModelTier::SimplifiedKernel || self.reserve_dispatcher.is_none()
        {
            return outcome;
        }

        // 1. Collect firing in-force RILA policies via the shared eligibility gate.
        let mut spec_cache: HashMap<&str, &actuarial_math::annuity::DeferredAnnuitySpec> =
            HashMap::new();
        let eligible = match collect_block_eligibility(
            policies,
            alm_month,
            inner_loop_configs,
            already_dispatched,
            self.cte_aggregation_grouping,
            "RILA",
            "KernelId::Rila",
            "mixed RILA and non-RILA stochastic policies in the same block",
            block_id,
            collector,
            |e, _| {
                let is_rila = self
                    .products
                    .get(&e.product_key)
                    .and_then(|p| p.as_deferred_annuity())
                    .is_some_and(|a| a.template.as_rila().is_some());
                if !is_rila {
                    return FamilyClassification::Other;
                }
                if !matches!(e.contract, ContractState::DeferredAnnuity { .. }) {
                    return FamilyClassification::Member(Err(
                        "RILA policy missing ContractState::DeferredAnnuity",
                    ));
                }
                let spec = spec_cache.entry(e.product_key.as_str()).or_insert_with(|| {
                    self.products[&e.product_key]
                        .as_deferred_annuity()
                        .expect("verified RILA")
                        .spec()
                });
                if let Some(reason) = spec.rila_gpu_kernel_unsupported_reason() {
                    return FamilyClassification::Member(Err(reason));
                }
                FamilyClassification::Member(Ok(()))
            },
        ) {
            BlockEligibility::Empty => return outcome,
            BlockEligibility::Refused(r) => return StochasticDispatchOutcome::refused(r),
            BlockEligibility::Eligible(v) => v,
        };

        let Some(factors) = reserve_ctx.econ.factor_values else {
            record_alm_warning(
                collector,
                DiagnosticCategory::KernelFallback,
                block_id,
                alm_month,
                format!(
                    "routing RILA block '{block_id}' to FullEngine instead of KernelId::Rila: \
                     no economic factor_values available"
                ),
            );
            return StochasticDispatchOutcome::refused_mech("missing_factor_values");
        };

        let prefer_gpu = selected_tier == ReserveModelTier::SimplifiedKernel
            && self
                .reserve_dispatcher
                .as_ref()
                .is_some_and(|d| d.has_local_gpu());
        let executor = self.dispatcher_name();

        // 2. Stage per-subgroup/per-basis outputs so commitment is strictly all-or-nothing.
        let mut staged = StagedDispatchCommit::default();
        let mut scenario_cache = IndexedScenarioCache::default();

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
                struct RilaCellCoverage<'v, 'a> {
                    issue_age: u32,
                    valuation: &'v InnerLoopValuation<'a>,
                    active_ages: u128,
                    active_policy_years: u64,
                }
                struct RilaFiringEntry<'e, 'v, 'a> {
                    pol_idx: usize,
                    entry: &'e PolicyStateEntry,
                    basis_idx: usize,
                    valuation: &'v InnerLoopValuation<'a>,
                    spec: &'v actuarial_math::annuity::DeferredAnnuitySpec,
                    da_state:
                        &'e actuarial_math::policy_month::deferred_annuity::DeferredAnnuityState,
                    horizon: u32,
                }
                let mut firing: Vec<RilaFiringEntry<'_, '_, 'a>> =
                    Vec::with_capacity(eligible.len());
                let mut cell_index: HashMap<(&str, u32), usize> = HashMap::new();
                let mut cells: Vec<RilaCellCoverage<'_, 'a>> = Vec::new();
                let mut stoch_ref = None;
                let mut target_val_ref = None;

                // Pass 1: validate batch assumptions/params and accumulate exact
                // active age/duration coverage bitmasks per distinct (product_key, issue_age) cell.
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
                    if let Some(reason) = indexed_assumptions_unsupported_reason(valuation) {
                        record_kernel_refusal_with_gap(
                            collector,
                            super::reserve_backstops::StochasticKernelFamily::Rila,
                            reason,
                            block_id,
                            alm_month,
                            basis_name,
                            format!(
                                "routing RILA block '{block_id}' basis '{basis_name}' to \
                                 FullEngine instead of KernelId::Rila ({})",
                                reason.message()
                            ),
                        );
                        return StochasticDispatchOutcome::refused_mech(reason.key());
                    }
                    let stoch = cfg.stochastic.as_ref().expect("verified stochastic");
                    if let (Some(prev_stoch), Some(prev_val)) = (stoch_ref, target_val_ref) {
                        if let Some(reason) = super::inner_loop::stochastic_batch_params_mismatch(
                            prev_stoch, prev_val, stoch, valuation, false,
                        ) {
                            record_alm_warning(
                                collector,
                                DiagnosticCategory::KernelFallback,
                                block_id,
                                alm_month,
                                format!(
                                    "routing RILA block '{block_id}' basis '{basis_name}' to \
                                     FullEngine: {reason}"
                                ),
                            );
                            super::reserve_backstops::record_fallback_gap_if_any(
                                collector,
                                super::reserve_backstops::StochasticKernelFamily::Rila,
                                super::reserve_backstops::KernelRefusalReason::HeterogeneousStochasticSettings,
                                block_id,
                                alm_month,
                                basis_name,
                            );
                            return Out::refused_r(R::HeterogeneousStochasticSettings);
                        }
                    } else {
                        stoch_ref = Some(stoch);
                        target_val_ref = Some(valuation);
                    }

                    let ContractState::DeferredAnnuity {
                        state: ref da_state,
                    } = entry.contract
                    else {
                        continue;
                    };
                    let pkey = entry.product_key.as_str();
                    let spec = spec_cache[pkey];
                    let horizon = stoch.scenario_template.projection_months;
                    let min_age_m = entry.state.attained_age_months;
                    let max_age_m = min_age_m.saturating_add(horizon.saturating_sub(1));
                    let start_yr = entry.state.policy_month.saturating_sub(1) / 12 + 1;
                    let end_yr = entry
                        .state
                        .policy_month
                        .saturating_add(horizon.saturating_sub(1))
                        .saturating_sub(1)
                        / 12
                        + 1;
                    let age_mask = attained_age_year_mask(min_age_m, max_age_m);
                    let yr_mask = policy_year_mask(start_yr, end_yr);
                    let cell_slot =
                        *cell_index.entry((pkey, spec.issue_age)).or_insert_with(|| {
                            let idx = cells.len();
                            cells.push(RilaCellCoverage {
                                issue_age: spec.issue_age,
                                valuation,
                                active_ages: 0,
                                active_policy_years: 0,
                            });
                            idx
                        });
                    cells[cell_slot].active_ages |= age_mask;
                    cells[cell_slot].active_policy_years |= yr_mask;
                    firing.push(RilaFiringEntry {
                        pol_idx,
                        entry,
                        basis_idx,
                        valuation,
                        spec,
                        da_state,
                        horizon,
                    });
                }

                if firing.is_empty() {
                    continue;
                }

                // Cell table pass: build and homogeneity-check mortality/lapse
                // tables once per distinct (product_key, issue_age) cell.
                let mut mort_ref: Option<Vec<f64>> = None;
                let mut lapse_ref: Option<Vec<f64>> = None;
                for cell in &cells {
                    let m_tbl = match build_indexed_mortality_table_f64(
                        cell.valuation,
                        cell.issue_age,
                        cell.active_ages,
                    ) {
                        Ok(t) => t,
                        Err(reason) => {
                            record_alm_warning(
                                collector,
                                DiagnosticCategory::AssumptionsMissing,
                                block_id,
                                alm_month,
                                format!(
                                    "routing RILA block '{block_id}' basis '{basis_name}' to \
                                     FullEngine: {reason}"
                                ),
                            );
                            return Out::refused_r(R::MissingTableLookup);
                        }
                    };
                    let (l_tbl, held_lapse_yr) = match build_indexed_lapse_table_f64(
                        cell.valuation,
                        cell.issue_age,
                        cell.active_policy_years,
                    ) {
                        Ok(t) => t,
                        Err(reason) => {
                            record_alm_warning(
                                collector,
                                DiagnosticCategory::AssumptionsMissing,
                                block_id,
                                alm_month,
                                format!(
                                    "routing RILA block '{block_id}' basis '{basis_name}' to \
                                     FullEngine: {reason}"
                                ),
                            );
                            return Out::refused_r(R::MissingTableLookup);
                        }
                    };
                    if let (Some(held_yr), Some(lapse)) =
                        (held_lapse_yr, cell.valuation.assumptions.lapse)
                    {
                        self.record_lapse_tail_carry_forward(
                            collector,
                            block_id,
                            alm_month,
                            basis_name,
                            lapse,
                            Some(cell.issue_age),
                            held_yr,
                        );
                    }
                    if let Err(tbl_kind) = ensure_homogeneous_table(
                        &mut mort_ref,
                        m_tbl,
                        "heterogeneous mortality tables across product cells",
                    )
                    .and_then(|()| {
                        ensure_homogeneous_table(
                            &mut lapse_ref,
                            l_tbl,
                            "heterogeneous lapse tables across product cells",
                        )
                    }) {
                        record_alm_warning(
                            collector,
                            DiagnosticCategory::KernelFallback,
                            block_id,
                            alm_month,
                            format!(
                                "routing RILA block '{block_id}' basis '{basis_name}' to \
                                 FullEngine: {tbl_kind}"
                            ),
                        );
                        return Out::refused_r(R::HeterogeneousCellTable);
                    }
                }

                // Pass 2: pack policies for the validated batch.
                let mut batch_entries: Vec<(usize, &PolicyStateEntry, usize)> =
                    Vec::with_capacity(firing.len());
                let mut rila_policies: Vec<RilaPolicyF64> = Vec::with_capacity(firing.len());
                let mut max_months = 0_usize;
                let mut truncated_count = 0_usize;
                let mut max_needed_months = 0_u32;

                for RilaFiringEntry {
                    pol_idx,
                    entry,
                    basis_idx,
                    valuation,
                    spec,
                    da_state,
                    horizon,
                } in firing
                {
                    let needed_to_omega =
                        (120 * 12_u32).saturating_sub(entry.state.attained_age_months);
                    if horizon < needed_to_omega {
                        truncated_count += 1;
                        max_needed_months = max_needed_months.max(needed_to_omega);
                    }

                    let clock = PolicyClock {
                        policy_month: entry.state.policy_month,
                        attained_age_months: entry.state.attained_age_months,
                        issue_year: entry.state.issue_year,
                    };
                    let packed = match pack_rila_policy(&RilaPackInputs {
                        spec,
                        state: da_state,
                        clock,
                        weight: entry.state.inforce,
                        single_premium: entry.overrides.annual_premium,
                        withdrawal_utilization: valuation.assumptions.withdrawal_utilization,
                        remaining_months: horizon,
                    }) {
                        Ok(p) => p,
                        Err(err) => {
                            record_alm_warning(
                                collector,
                                DiagnosticCategory::KernelFallback,
                                block_id,
                                alm_month,
                                format!(
                                    "routing RILA block '{block_id}' to FullEngine: pack failed ({err})"
                                ),
                            );
                            return Out::refused_r(R::UnsupportedProductMechanic);
                        }
                    };
                    max_months = max_months.max(horizon as usize);
                    rila_policies.push(packed);
                    batch_entries.push((pol_idx, entry, basis_idx));
                }

                if batch_entries.is_empty() {
                    continue;
                }
                let stoch = stoch_ref.expect("non-empty batch");
                let valuation = target_val_ref.expect("non-empty batch");
                let mort_f64 = mort_ref.unwrap_or_else(|| vec![0.0_f64; 1440]);
                let lapse_f64 = lapse_ref.unwrap_or_default();

                record_indexed_horizon_truncation_diagnostic(
                    collector,
                    "KernelId::Rila",
                    "rila_horizon_truncated",
                    block_id,
                    basis_name,
                    alm_month,
                    stoch.scenario_template.projection_months,
                    truncated_count,
                    max_needed_months,
                );

                let (scenarios, eq_f64, mvr_f64) = match scenario_cache
                    .get_or_extract_equity_and_mvr(stoch, factors, alm_month, max_months)
                {
                    Ok(triple) => triple,
                    Err(reason) => {
                        record_alm_warning(
                            collector,
                            DiagnosticCategory::KernelFallback,
                            block_id,
                            alm_month,
                            format!("routing RILA block '{block_id}' to FullEngine: {reason}"),
                        );
                        return StochasticDispatchOutcome::refused_mech(reason);
                    }
                };

                let num_scenarios = scenarios.len();
                let t0 = std::time::Instant::now();
                #[cfg(feature = "gpu")]
                let gpu_fn = Some(|| {
                    let gpu_pols: Vec<_> = rila_policies.iter().map(|p| p.to_gpu()).collect();
                    let eq_f32: Vec<f32> = eq_f64.iter().map(|&v| v as f32).collect();
                    let mvr_f32: Vec<f32> = mvr_f64.iter().map(|&v| v as f32).collect();
                    let mort_f32: Vec<f32> = mort_f64.iter().map(|&v| v as f32).collect();
                    let lapse_f32: Vec<f32> = lapse_f64.iter().map(|&v| v as f32).collect();
                    actuarial_math::gpu::run_rila_gpu_inner_loop_ncf(
                        &gpu_pols,
                        &eq_f32,
                        &mvr_f32,
                        &mort_f32,
                        &lapse_f32,
                        num_scenarios as u32,
                        max_months as u32,
                    )
                });
                #[cfg(not(feature = "gpu"))]
                let gpu_fn: Option<fn() -> Result<AggregateCashFlows, String>> = None;
                let (agg_ncf, used_gpu) = dispatch_local_gpu_or_cpu_mirror(
                    prefer_gpu,
                    "KernelId::Rila",
                    block_id,
                    alm_month,
                    collector,
                    gpu_fn,
                    || {
                        run_rila_ncf_cpu_f64(
                            &rila_policies,
                            eq_f64,
                            Some(mvr_f64),
                            &mort_f64,
                            &lapse_f64,
                            num_scenarios,
                            max_months,
                        )
                    },
                );
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;

                let (av_total, csv_total) = compute_batch_av_and_csv(&batch_entries);
                let (total_reserve, prov) = aggregate_indexed_reserve(
                    self,
                    &agg_ncf,
                    scenarios,
                    valuation,
                    None,
                    stoch.cte_level,
                    av_total,
                    csv_total,
                    max_months,
                    used_gpu,
                    ReserveModelTier::SimplifiedKernel,
                );
                let fallback_disc = valuation.assumptions.discount_rate;
                let (seeds, ids) = build_va_carry_seeds(
                    &batch_entries,
                    basis_name,
                    total_reserve,
                    av_total,
                    fallback_disc,
                );
                let bucket =
                    classify_execution(prefer_gpu, used_gpu, cfg!(feature = "gpu"), executor);
                staged.push_basis(
                    basis_name.clone(),
                    stochastic_provenance_key(
                        block_id,
                        alm_month,
                        subgroup_key,
                        basis_name,
                        None,
                        "rila",
                    ),
                    total_reserve,
                    prov,
                    seeds,
                    ids,
                );
                staged.push_basis_routing(basis_name.clone(), bucket);

                tracing::info!(
                    block = %block_id,
                    month = alm_month,
                    basis = %basis_name,
                    policies = batch_entries.len(),
                    scenarios = num_scenarios,
                    cte_level = stoch.cte_level,
                    total_reserve,
                    used_gpu,
                    elapsed_ms,
                    "RILA stochastic reserves computed via KernelId::Rila"
                );
            }
        }

        // Every committed RILA basis executed `KernelId::Rila` (GPU or IR CPU
        // mirror), so tag `ReserveModelTier::SimplifiedKernel` uniformly (A9).
        staged.commit(self, pre_reserves, true, collector, block_id, alm_month)
    }

    /// FullEngine stochastic reserve path for RILA (`DeferredAnnuity` with
    /// `Crediting::IndexLinked`) blocks (F1, F2, F3, F4, F6).
    ///
    /// Runs whenever firing RILA policies were not dispatched by
    /// `KernelId::Rila` — either because `selected_tier == FullEngine`, no
    /// `reserve_dispatcher` is attached, or `KernelId::Rila` refused the block
    /// (e.g. expenses, select/improvement mortality, custom `reserve_fn`, mixed
    /// block). Steps `DeferredAnnuityFamily` directly via `step_month`, includes
    /// company expenses, honors `CteAggregationGrouping`, emits horizon-truncation
    /// diagnostics, and leaves `outcome.gpu_bases` empty so `ReserveMovement`
    /// is truthfully tagged `ReserveModelTier::FullEngine`.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn compute_rila_full_engine_stochastic_reserves<'a>(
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

        // 1. Collect firing in-force RILA policies not yet dispatched.
        //    Inspect ALL firing stochastic policies first so mixed-family
        //    detection under `CteAggregationGrouping::Block` is order-invariant (F3).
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
            let is_rila = self
                .products
                .get(&e.product_key)
                .and_then(|p| p.as_deferred_annuity())
                .is_some_and(|a| a.template.as_rila().is_some());
            if !is_rila {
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
                    "block '{}' mixes RILA and non-RILA stochastic policies under \
                     cte_aggregation_grouping=block; FullEngine sums cross-engine family CTEs \
                     separately (set cte_aggregation_grouping=product_family to make this election explicit)",
                    block_id
                ),
            });
        }

        let Some(factors) = reserve_ctx.econ.factor_values else {
            collector.record(Diagnostic {
                severity: Severity::Error,
                category: DiagnosticCategory::ReserveCalculationFailed,
                context: DiagnosticContext::alm(block_id, alm_month)
                    .with_affected_policies(eligible.iter().map(|&(_, e)| e.policy_id.as_str())),
                message: format!(
                    "FullEngine RILA reserve calculation failed for block '{}': \
                     no economic factor_values available",
                    block_id
                ),
            });
            for &(_, e) in &eligible {
                outcome.failed_ids.insert(e.policy_id.clone());
            }
            return outcome;
        };

        let mut spec_cache: HashMap<&str, &actuarial_math::annuity::DeferredAnnuitySpec> =
            HashMap::new();
        let mut scenario_cache = IndexedScenarioCache::default();

        let groups = partition_by_cte_grouping(eligible, self.cte_aggregation_grouping);
        let multi_subgroup = groups.len() > 1;
        for subgroup in groups {
            let subgroup_key = multi_subgroup
                .then(|| subgroup.first().map(|&(_, e)| e.product_key.as_str()))
                .flatten();
            let basis_names = collect_subgroup_basis_names(&subgroup, inner_loop_configs);
            struct RilaFullEngineCohort<'e, 'c, 'a> {
                stoch: &'c flexible_engine::StochasticInnerConfig,
                valuation: &'c InnerLoopValuation<'a>,
                use_custom_reserve_fn: bool,
                discount_source: Option<DiscountSource>,
                max_months: usize,
                entries: Vec<(usize, &'e PolicyStateEntry, usize)>,
            }
            let gpvad_enabled = self.gpvad.as_ref().is_some_and(|g| g.enabled);
            let mut basis_cohorts: Vec<(&String, Option<usize>, RilaFullEngineCohort<'_, '_, '_>)> =
                Vec::new();
            for basis_name in &basis_names {
                let mut cohorts: Vec<RilaFullEngineCohort<'_, '_, '_>> = Vec::new();
                let mut mismatch_reason: Option<&'static str> = None;
                let mut discount_resolution_failed = false;

                for &(pol_idx, entry) in &subgroup {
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
                    let stoch = cfg.stochastic.as_ref().expect("verified stochastic");
                    let pkey = entry.product_key.as_str();
                    spec_cache.entry(pkey).or_insert_with(|| {
                        self.products[pkey]
                            .as_deferred_annuity()
                            .expect("verified RILA")
                            .spec()
                    });
                    let use_custom = !gpvad_enabled
                        && !reserve_fn_is_standard_net_pv(valuation.reserve_fn.as_ref());
                    let resolved_disc = if use_custom
                        || self.gpvad_source(valuation, true).is_none()
                    {
                        match resolve_indexed_discount_source(
                            valuation,
                            alm_month,
                            reserve_ctx.econ,
                            self.credit_spreads.as_ref(),
                        ) {
                            Ok(ds) => Some(ds),
                            Err(reason) => {
                                let msg = format!(
                                    "FullEngine RILA discount curve resolution failed for block \
                                         '{block_id}' basis '{basis_name}' policy '{}': {reason}",
                                    entry.policy_id
                                );
                                collector.record(Diagnostic {
                                    severity: Severity::Error,
                                    category: DiagnosticCategory::ReserveCalculationFailed,
                                    context: DiagnosticContext::alm(block_id, alm_month)
                                        .with_affected_policies(
                                            subgroup
                                                .iter()
                                                .filter(|&&(_, e)| {
                                                    inner_loop_configs
                                                        .get(&e.product_key)
                                                        .is_some_and(|c| {
                                                            c.valuations.iter().any(|v| {
                                                                v.basis_name == *basis_name
                                                            })
                                                        })
                                                })
                                                .map(|&(_, e)| e.policy_id.as_str()),
                                        ),
                                    message: msg,
                                });
                                discount_resolution_failed = true;
                                break;
                            }
                        }
                    } else {
                        None
                    };
                    let pol_months = stoch.scenario_template.projection_months as usize;
                    let compat_mismatch =
                        |c: &RilaFullEngineCohort<'_, '_, '_>| -> Option<&'static str> {
                            if let Some(r) = super::inner_loop::stochastic_batch_params_mismatch(
                                c.stoch,
                                c.valuation,
                                stoch,
                                valuation,
                                false,
                            ) {
                                return Some(r);
                            }
                            if c.use_custom_reserve_fn != use_custom {
                                return Some(
                                    "mismatched custom vs standard reserve_fn across products in block",
                                );
                            }
                            match (&c.discount_source, &resolved_disc) {
                                (Some(da), Some(db)) if !discount_sources_match(da, db) => {
                                    return Some(
                                        "mismatched discount curve across products in block",
                                    );
                                }
                                (Some(_), None) | (None, Some(_)) => {
                                    return Some(
                                        "mismatched discount path mode across products in block",
                                    );
                                }
                                _ => {}
                            }
                            None
                        };

                    if let Some(cohort) = cohorts.iter_mut().find(|c| compat_mismatch(c).is_none())
                    {
                        cohort.max_months = cohort.max_months.max(pol_months);
                        cohort.entries.push((pol_idx, entry, basis_idx));
                    } else {
                        if let Some(first) = cohorts.first()
                            && mismatch_reason.is_none()
                        {
                            mismatch_reason = compat_mismatch(first);
                        }
                        cohorts.push(RilaFullEngineCohort {
                            stoch,
                            valuation,
                            use_custom_reserve_fn: use_custom,
                            discount_source: resolved_disc,
                            max_months: pol_months,
                            entries: vec![(pol_idx, entry, basis_idx)],
                        });
                    }
                }
                if discount_resolution_failed {
                    for &(_, entry) in &subgroup {
                        if inner_loop_configs.get(&entry.product_key).is_some_and(|c| {
                            c.valuations.iter().any(|v| v.basis_name == *basis_name)
                        }) {
                            outcome.failed_ids.insert(entry.policy_id.clone());
                        }
                    }
                    continue;
                }
                if cohorts.is_empty() {
                    continue;
                }
                if cohorts.len() > 1 {
                    let reason = mismatch_reason.unwrap_or("incompatible stochastic settings");
                    collector.record(Diagnostic {
                        severity: Severity::Warning,
                        category: DiagnosticCategory::KernelFallback,
                        context: DiagnosticContext::alm(block_id, alm_month),
                        message: format!(
                            "FullEngine RILA block '{block_id}' basis '{basis_name}' has heterogeneous \
                             stochastic settings ({reason}); partitioning into {} homogeneous cohorts \
                             and summing cohort CTEs (rila_full_engine_heterogeneous_cohorts)",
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
                let batch_entries = cohort.entries;
                let max_months = cohort.max_months;
                if batch_entries.is_empty() || max_months == 0 {
                    continue;
                }
                let stoch = cohort.stoch;
                let valuation = cohort.valuation;
                let use_custom_reserve_fn = cohort.use_custom_reserve_fn;
                let basis_discount_source = cohort.discount_source;
                let (scenarios, eq_f64, mvr_f64) = match scenario_cache
                    .get_or_extract_equity_and_mvr(stoch, factors, alm_month, max_months)
                {
                    Ok(triple) => triple,
                    Err(reason) => {
                        let msg = format!(
                            "FullEngine RILA scenario preparation failed for block '{block_id}' \
                             basis '{basis_name}': {reason}"
                        );
                        tracing::warn!(
                            block = %block_id,
                            month = alm_month,
                            basis = %basis_name,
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

                let num_scenarios = scenarios.len();
                let mut agg_ncf = AggregateCashFlows::new(max_months, num_scenarios);
                let mut failed_reason: Option<String> = None;
                let mut truncated_policies: HashSet<&str> = HashSet::new();
                let mut max_needed_months = 0_u32;

                let custom_discount_label = basis_discount_source
                    .as_ref()
                    .map_or("valuation_discount_rate", discount_source_provenance_label);
                let pol_dfs = if use_custom_reserve_fn {
                    basis_discount_source
                        .as_ref()
                        .map(|ds| discount_factors_for_horizon(ds, max_months))
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let mut custom_scenario_reserves = if use_custom_reserve_fn {
                    vec![0.0_f64; num_scenarios]
                } else {
                    Vec::new()
                };

                for &(_, entry, basis_idx) in &batch_entries {
                    let ContractState::DeferredAnnuity {
                        state: ref da_state,
                    } = entry.contract
                    else {
                        continue;
                    };
                    let cfg = &inner_loop_configs[&entry.product_key];
                    let pol_val = &cfg.valuations[basis_idx];
                    let pol_stoch = cfg.stochastic.as_ref().expect("verified stochastic");
                    let horizon =
                        (pol_stoch.scenario_template.projection_months as usize).min(max_months);
                    let spec = &spec_cache[entry.product_key.as_str()];
                    let proj_assump = ProjectionAssumptions {
                        mortality: pol_val.assumptions.mortality,
                        underwriting: pol_val.assumptions.underwriting,
                        lapse: pol_val.assumptions.lapse,
                        discount_rate: pol_val.assumptions.discount_rate,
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

                    for s in 0..num_scenarios {
                        // `DeferredAnnuityFamily` indexes `return_series` by
                        // `policy_month - 1`; pad `entry.state.policy_month - 1`
                        // leading zeros so inner step `m` reads `eq_f64[m, s]`
                        // identically at t=0 and mid-term firings.
                        let pm_offset = entry.state.policy_month.saturating_sub(1) as usize;
                        let mut eq_series = Vec::with_capacity(pm_offset + horizon);
                        eq_series.resize(pm_offset, 0.0_f64);
                        for m in 0..horizon {
                            eq_series.push(eq_f64[m * num_scenarios + s]);
                        }
                        let vul_scen = VulReturnAssumption::Scenario {
                            allocations: HashMap::from([(AssetClass::Equity, 1.0)]),
                            return_series: HashMap::from([(AssetClass::Equity, eq_series)]),
                        };
                        let mut st = PolicyMonthState {
                            inforce: entry.state.inforce,
                            clock: init_clock,
                            rates: Default::default(),
                            contract: da_state.clone(),
                        };
                        let mut acc = InnerLoopAccumulator {
                            pv_benefits: 0.0,
                            pv_premiums: 0.0,
                            pv_charges: 0.0,
                            pv_expenses: 0.0,
                            final_account_value: st.contract.account_value,
                            final_surrender_value: 0.0,
                            months_projected: 0,
                        };

                        for m in 0..horizon {
                            let cur_pm = st.clock.policy_month;
                            let family = DeferredAnnuityFamily::new(
                                spec,
                                CreditingTerms::IndexLinked {
                                    scenario_equity: Some(&vul_scen),
                                    current_mvr: Some(mvr_f64[m * num_scenarios + s]),
                                },
                                pol_val.assumptions.withdrawal_utilization,
                            );
                            let step_opt = match step_month(
                                &family,
                                &mut st,
                                &proj_assump,
                                prem_terms,
                                &0.0,
                            ) {
                                Ok(opt) => opt,
                                Err(e) => {
                                    failed_reason = Some(format!(
                                        "FullEngine RILA step_month failed for policy '{}' at month {cur_pm}: {e}",
                                        entry.policy_id
                                    ));
                                    break;
                                }
                            };
                            let Some(step) = step_opt else {
                                break;
                            };
                            let deaths = step.bom_inforce * step.mortality_rate;
                            let lapses = (step.bom_inforce - deaths) * step.lapse_rate;
                            let mat_count = if step.maturity_benefit > 0.0 {
                                step.eom_inforce
                            } else {
                                0.0
                            };
                            let company_exp = evaluate_va_full_engine_expenses(
                                pol_val,
                                cur_pm,
                                (m + 1) as u32,
                                step.bom_inforce,
                                step.contract.bom_account_value,
                                step.premium,
                                deaths,
                                lapses,
                                mat_count,
                                step.death_benefit,
                            );
                            let company_comm = match evaluate_full_engine_commissions(
                                pol_val,
                                cur_pm,
                                step.bom_inforce,
                                step.premium,
                                entry.overrides.annual_premium,
                            ) {
                                Ok(c) => c,
                                Err(e) => {
                                    failed_reason = Some(format!(
                                        "FullEngine RILA commission evaluation failed for policy '{}' at month {cur_pm}: {e}",
                                        entry.policy_id
                                    ));
                                    break;
                                }
                            };
                            let inflow = step.premium + step.contract.withdrawal_surrender_charge;
                            let outflow = step.contract.withdrawal
                                + step.death_claims
                                + step.surrender_benefits
                                + step.maturity_benefit
                                + company_exp
                                + company_comm;
                            let ncf = inflow - outflow;
                            agg_ncf.add(m, s, ncf);

                            if use_custom_reserve_fn {
                                let df = pol_dfs[m];
                                acc.pv_premiums += inflow * df;
                                acc.pv_benefits += (outflow - company_exp - company_comm) * df;
                                acc.pv_expenses += (company_exp + company_comm) * df;
                                acc.final_account_value = step.contract.eom_account_value;
                                acc.final_surrender_value = step.surrender_benefits;
                                acc.months_projected = (m + 1) as u32;
                            }
                        }
                        if failed_reason.is_some() {
                            break;
                        }
                        if st.inforce > 1e-6 && st.contract.account_value > 0.0 {
                            truncated_policies.insert(entry.policy_id.as_str());
                            let needed =
                                (120 * 12_u32).saturating_sub(entry.state.attained_age_months);
                            max_needed_months = max_needed_months.max(needed);
                        }
                        if use_custom_reserve_fn {
                            let mut r = (pol_val.reserve_fn)(&acc);
                            if pol_val.floor_at_zero {
                                r = r.max(0.0);
                            }
                            custom_scenario_reserves[s] += r;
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

                record_indexed_horizon_truncation_diagnostic(
                    collector,
                    "FullEngine::Rila",
                    "rila_horizon_truncated",
                    block_id,
                    basis_name,
                    alm_month,
                    stoch.scenario_template.projection_months,
                    truncated_policies.len(),
                    max_needed_months,
                );

                let (av_total, csv_total) = compute_batch_av_and_csv(&batch_entries);
                let (total_reserve, prov) = if use_custom_reserve_fn {
                    let raw = aggregate_cte(&custom_scenario_reserves, stoch.cte_level).cte;
                    let r = if valuation.floor_at_zero {
                        raw.max(0.0)
                    } else {
                        raw
                    };
                    let p = AggregateReserveProvenance {
                        regulatory_basis: "custom_reserve_fn".to_string(),
                        starting_asset_basis: "none".to_string(),
                        starting_assets: 0.0,
                        discount_path_source: custom_discount_label.to_string(),
                        cash_flow_timing: "end_of_month".to_string(),
                        cte_level: stoch.cte_level,
                        num_scenarios: num_scenarios as u32,
                        allocation_basis: "account_value".to_string(),
                        num_tiles: 1,
                        accumulation_mode: AccumulationMode::ExactCpuF64,
                        post_cte_adjustment: 0.0,
                        earned_rate_source: None,
                        model_tier: ReserveModelTier::FullEngine,
                    };
                    (r, p)
                } else {
                    aggregate_indexed_reserve(
                        self,
                        &agg_ncf,
                        scenarios,
                        valuation,
                        basis_discount_source.as_ref(),
                        stoch.cte_level,
                        av_total,
                        csv_total,
                        max_months,
                        false,
                        ReserveModelTier::FullEngine,
                    )
                };
                let fallback_disc = valuation.assumptions.discount_rate;
                let (seeds, ids) = build_va_carry_seeds(
                    &batch_entries,
                    basis_name,
                    total_reserve,
                    av_total,
                    fallback_disc,
                );
                *pre_reserves.entry(basis_name.clone()).or_insert(0.0) += total_reserve;
                let pk = stochastic_provenance_key(
                    block_id,
                    alm_month,
                    subgroup_key,
                    basis_name,
                    cohort_idx,
                    "rila",
                );
                self.record_provenance_entries([(pk, prov)], collector, block_id, alm_month);
                outcome.carry_seeds.extend(seeds);
                outcome.dispatched_ids.extend(ids);

                tracing::info!(
                    block = %block_id,
                    month = alm_month,
                    basis = %basis_name,
                    policies = batch_entries.len(),
                    scenarios = num_scenarios,
                    cte_level = stoch.cte_level,
                    total_reserve,
                    model_tier = "full_engine",
                    "RILA stochastic reserves computed (FullEngine)"
                );
            }
        }

        outcome
    }

    /// Dispatch stochastic inner-loop reserves for Indexed Universal Life
    /// (`UniversalLifeProduct` with `[indexed_crediting]`) blocks via
    /// `KernelId::Iul`.
    ///
    /// Runs only when `selected_tier == SimplifiedKernel` and a
    /// `reserve_dispatcher` is attached (otherwise IUL routes through
    /// `FullEngine` natively). Enforces the wildcard-free allow-list
    /// (`iul_gpu_kernel_unsupported_reason`), all-or-nothing block CTE,
    /// flat-charge & no-open-segment fidelity checks, and homogeneous cell
    /// tables — emitting structured `Diagnostic` warnings whenever a block
    /// routes back to `FullEngine`.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn dispatch_iul_stochastic_reserves<'a>(
        &self,
        policies: &[PolicyStateEntry],
        alm_month: u32,
        valuation_date: NaiveDate,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        block_id: &str,
        selected_tier: ReserveModelTier,
        reserve_ctx: &ReserveComputeContext<'_>,
        already_dispatched: &HashSet<String>,
        collector: &DiagnosticCollector,
        pre_reserves: &mut HashMap<String, f64>,
    ) -> StochasticDispatchOutcome {
        use super::reserve_backstops::KernelRefusalReason as R;
        use super::stochastic_dispatch::{StochasticDispatchOutcome as Out, classify_execution};
        let outcome = StochasticDispatchOutcome::default();
        if selected_tier != ReserveModelTier::SimplifiedKernel || self.reserve_dispatcher.is_none()
        {
            return outcome;
        }
        let Some(factors) = reserve_ctx.econ.factor_values else {
            return outcome;
        };

        // 1. Collect firing in-force IUL policies via the shared eligibility gate.
        let mut gate_by_product: HashMap<&str, Option<&'static str>> = HashMap::new();
        let eligible = match collect_block_eligibility(
            policies,
            alm_month,
            inner_loop_configs,
            already_dispatched,
            self.cte_aggregation_grouping,
            "IUL",
            "KernelId::Iul",
            "mixed IUL and non-IUL stochastic policies in the same block",
            block_id,
            collector,
            |e, cfg| {
                let Some(ul) = self
                    .products
                    .get(&e.product_key)
                    .and_then(|p| p.as_universal_life())
                    .filter(|u| u.indexed_crediting.is_some())
                else {
                    return FamilyClassification::Other;
                };
                let kernel_reason = *gate_by_product
                    .entry(e.product_key.as_str())
                    .or_insert_with(|| ul.iul_gpu_kernel_unsupported_reason());
                if let Some(reason) = kernel_reason {
                    return FamilyClassification::Member(Err(reason));
                }
                if let Some(reason) = gpu_recipe_unsupported_reason(ul, &e.state, cfg) {
                    return FamilyClassification::Member(Err(reason));
                }
                if let Some(reason) = iul_state_unsupported_reason(&e.state) {
                    return FamilyClassification::Member(Err(reason));
                }
                FamilyClassification::Member(Ok(()))
            },
        ) {
            BlockEligibility::Empty => return outcome,
            BlockEligibility::Refused(r) => return StochasticDispatchOutcome::refused(r),
            BlockEligibility::Eligible(v) => v,
        };
        let executor = self.dispatcher_name();

        // 2. Stage per-subgroup/per-basis outputs for strictly all-or-nothing commit (F3).
        let mut staged = StagedDispatchCommit::default();
        let mut scenario_cache = IndexedScenarioCache::default();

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
                struct IulCellCoverage<'p, 'v, 'a> {
                    ul: &'p flexible_engine::UniversalLifeProduct,
                    valuation: &'v InnerLoopValuation<'a>,
                    active_ages: u128,
                    active_policy_years: u64,
                }
                struct IulFiringEntry<'e, 'v, 'p, 'a> {
                    pol_idx: usize,
                    entry: &'e PolicyStateEntry,
                    basis_idx: usize,
                    valuation: &'v InnerLoopValuation<'a>,
                    ul: &'p flexible_engine::UniversalLifeProduct,
                    remaining_to_maturity: u32,
                    horizon: u32,
                    pol_rem: u32,
                }
                let mut firing: Vec<IulFiringEntry<'_, '_, '_, 'a>> =
                    Vec::with_capacity(eligible.len());
                let mut cell_index: HashMap<(&str, u32), usize> = HashMap::new();
                let mut cells: Vec<IulCellCoverage<'_, '_, 'a>> = Vec::new();
                let mut stoch_ref = None;
                let mut target_val_ref = None;

                // Pass 1: validate batch assumptions/params and accumulate exact
                // active age/duration coverage bitmasks per distinct (product_key, issue_age) cell.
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
                    let ul = self.products[&entry.product_key]
                        .as_universal_life()
                        .expect("verified IUL");
                    if let Some(reason) = indexed_assumptions_unsupported_reason(valuation) {
                        record_kernel_refusal_with_gap(
                            collector,
                            super::reserve_backstops::StochasticKernelFamily::Iul,
                            reason,
                            block_id,
                            alm_month,
                            basis_name,
                            format!(
                                "routing IUL block '{block_id}' basis '{basis_name}' to FullEngine: {}",
                                reason.message()
                            ),
                        );
                        return StochasticDispatchOutcome::refused_mech(reason.key());
                    }
                    if valuation.recipe.is_some() {
                        record_alm_warning(
                            collector,
                            DiagnosticCategory::KernelFallback,
                            block_id,
                            alm_month,
                            format!(
                                "routing IUL block '{block_id}' basis '{basis_name}' to FullEngine: \
                                 recipe floor stack requires FullEngine"
                            ),
                        );
                        return StochasticDispatchOutcome::refused_mech(R::RecipeFloorStack.key());
                    }
                    if let Some(reason) =
                        iul_charge_unsupported_reason(ul, valuation.assumptions.projection_basis)
                    {
                        record_alm_warning(
                            collector,
                            DiagnosticCategory::KernelFallback,
                            block_id,
                            alm_month,
                            format!(
                                "routing IUL block '{block_id}' basis '{basis_name}' to FullEngine: {reason}"
                            ),
                        );
                        return StochasticDispatchOutcome::refused_mech(reason);
                    }

                    let stoch = cfg.stochastic.as_ref().expect("verified stochastic");
                    if let (Some(prev_stoch), Some(prev_val)) = (stoch_ref, target_val_ref) {
                        if let Some(reason) = super::inner_loop::stochastic_batch_params_mismatch(
                            prev_stoch, prev_val, stoch, valuation, false,
                        ) {
                            record_alm_warning(
                                collector,
                                DiagnosticCategory::KernelFallback,
                                block_id,
                                alm_month,
                                format!(
                                    "routing IUL block '{block_id}' basis '{basis_name}' to FullEngine: {reason}"
                                ),
                            );
                            return Out::refused_r(R::HeterogeneousStochasticSettings);
                        }
                    } else {
                        stoch_ref = Some(stoch);
                        target_val_ref = Some(valuation);
                    }

                    let remaining_to_maturity =
                        (ul.maturity_age * 12).saturating_sub(entry.state.attained_age_months);
                    let horizon = stoch.scenario_template.projection_months;
                    let pol_rem = remaining_to_maturity.min(horizon);
                    let min_age_m = entry.state.attained_age_months;
                    let max_age_m = min_age_m.saturating_add(pol_rem.saturating_sub(1));
                    let start_yr = entry.state.policy_month.saturating_sub(1) / 12 + 1;
                    let end_yr = entry
                        .state
                        .policy_month
                        .saturating_add(pol_rem.saturating_sub(1))
                        .saturating_sub(1)
                        / 12
                        + 1;
                    let age_mask = attained_age_year_mask(min_age_m, max_age_m);
                    let yr_mask = policy_year_mask(start_yr, end_yr);
                    let pkey = entry.product_key.as_str();
                    let cell_slot = *cell_index.entry((pkey, ul.issue_age)).or_insert_with(|| {
                        let idx = cells.len();
                        cells.push(IulCellCoverage {
                            ul,
                            valuation,
                            active_ages: 0,
                            active_policy_years: 0,
                        });
                        idx
                    });
                    cells[cell_slot].active_ages |= age_mask;
                    cells[cell_slot].active_policy_years |= yr_mask;
                    firing.push(IulFiringEntry {
                        pol_idx,
                        entry,
                        basis_idx,
                        valuation,
                        ul,
                        remaining_to_maturity,
                        horizon,
                        pol_rem,
                    });
                }

                if firing.is_empty() {
                    continue;
                }

                // Cell table pass: build and homogeneity-check mortality/lapse/COI
                // tables once per distinct (product_key, issue_age) cell.
                let mut mort_ref: Option<Vec<f64>> = None;
                let mut lapse_ref: Option<Vec<f64>> = None;
                let mut coi_ref: Option<Vec<f64>> = None;
                for cell in &cells {
                    let m_tbl = match build_indexed_mortality_table_f64(
                        cell.valuation,
                        cell.ul.issue_age,
                        cell.active_ages,
                    ) {
                        Ok(t) => t,
                        Err(reason) => {
                            record_alm_warning(
                                collector,
                                DiagnosticCategory::AssumptionsMissing,
                                block_id,
                                alm_month,
                                format!(
                                    "routing IUL block '{block_id}' basis '{basis_name}' to FullEngine: {reason}"
                                ),
                            );
                            return Out::refused_r(R::MissingTableLookup);
                        }
                    };
                    let (l_tbl, held_lapse_yr) = match build_indexed_lapse_table_f64(
                        cell.valuation,
                        cell.ul.issue_age,
                        cell.active_policy_years,
                    ) {
                        Ok(t) => t,
                        Err(reason) => {
                            record_alm_warning(
                                collector,
                                DiagnosticCategory::AssumptionsMissing,
                                block_id,
                                alm_month,
                                format!(
                                    "routing IUL block '{block_id}' basis '{basis_name}' to FullEngine: {reason}"
                                ),
                            );
                            return Out::refused_r(R::MissingTableLookup);
                        }
                    };
                    if let (Some(held_yr), Some(lapse)) =
                        (held_lapse_yr, cell.valuation.assumptions.lapse)
                    {
                        self.record_lapse_tail_carry_forward(
                            collector,
                            block_id,
                            alm_month,
                            basis_name,
                            lapse,
                            Some(cell.ul.issue_age),
                            held_yr,
                        );
                    }
                    let c_tbl = build_indexed_coi_table_f64(cell.ul, cell.valuation, &m_tbl);
                    if let Err(tbl_kind) = ensure_homogeneous_table(
                        &mut mort_ref,
                        m_tbl,
                        "heterogeneous mortality tables across product cells",
                    )
                    .and_then(|()| {
                        ensure_homogeneous_table(
                            &mut lapse_ref,
                            l_tbl,
                            "heterogeneous lapse tables across product cells",
                        )
                    })
                    .and_then(|()| {
                        ensure_homogeneous_table(
                            &mut coi_ref,
                            c_tbl,
                            "heterogeneous COI tables across product cells",
                        )
                    }) {
                        record_alm_warning(
                            collector,
                            DiagnosticCategory::KernelFallback,
                            block_id,
                            alm_month,
                            format!(
                                "routing IUL block '{block_id}' basis '{basis_name}' to FullEngine: {tbl_kind}"
                            ),
                        );
                        return Out::refused_r(R::HeterogeneousCellTable);
                    }
                }

                // Pass 2: pack policies for the validated batch.
                let mut batch_entries: Vec<(usize, &PolicyStateEntry, usize)> =
                    Vec::with_capacity(firing.len());
                let mut iul_policies: Vec<IulPolicyF64> = Vec::with_capacity(firing.len());
                let mut max_months = 0_usize;
                let mut truncated_count = 0_usize;
                let mut max_needed_months = 0_u32;

                for IulFiringEntry {
                    pol_idx,
                    entry,
                    basis_idx,
                    valuation,
                    ul,
                    remaining_to_maturity,
                    horizon,
                    pol_rem,
                } in firing
                {
                    if horizon < remaining_to_maturity {
                        truncated_count += 1;
                        max_needed_months = max_needed_months.max(remaining_to_maturity);
                    }

                    let ic = ul.indexed_crediting.as_ref().expect("verified indexed");
                    let is_guaranteed =
                        valuation.assumptions.projection_basis == ProjectionBasis::Guaranteed;
                    let (s0_cfg, s0_alloc) = &ic.strategies[0];
                    let (s1_term, s1_cap, s1_par, s1_floor, s1_alloc) =
                        if let Some((cfg1, alloc1)) = ic.strategies.get(1) {
                            (
                                cfg1.term_months,
                                if is_guaranteed { cfg1.floor } else { cfg1.cap },
                                if is_guaranteed { 0.0 } else { cfg1.par_rate },
                                cfg1.floor,
                                *alloc1,
                            )
                        } else {
                            (0, 0.0, 0.0, 0.0, 0.0)
                        };

                    let mut flags = 0_u32;
                    if matches!(ul.db_option, DeathBenefitOption::IncreasingB) {
                        flags |= IUL_FLAG_DB_INCREASING;
                    }
                    if matches!(ic.charge_strategy, ChargeDeductionStrategy::ProRata) {
                        flags |= IUL_FLAG_CHARGE_PRO_RATA;
                    }
                    if matches!(
                        s0_cfg.eligible_value_method,
                        EligibleValueMethod::AverageMonthly
                    ) {
                        flags |= IUL_FLAG_ELIGIBLE_AVG_MONTHLY;
                    }
                    // Detect accumulation cycle (CreditInterest before DeductCOI).
                    let credit_pos = ul
                        .cycle_steps
                        .iter()
                        .position(|s| *s == CycleStep::CreditInterest);
                    let coi_pos = ul
                        .cycle_steps
                        .iter()
                        .position(|s| *s == CycleStep::DeductCOI);
                    if let (Some(c_i), Some(coi_i)) = (credit_pos, coi_pos)
                        && c_i < coi_i
                    {
                        flags |= IUL_FLAG_CREDIT_BEFORE_COI;
                    }
                    // F4: Only emit contractual maturity endowment when the
                    // policy actually reaches `ul.maturity_age` within `horizon`.
                    if remaining_to_maturity <= horizon {
                        flags |= IUL_FLAG_MATURES_AT_HORIZON;
                    }

                    let exp = extract_gpu_expense_charges_for_basis(
                        Some(ul),
                        entry.state.policy_month,
                        valuation.assumptions.projection_basis,
                    );
                    let recipe_mode =
                        recipe_premium_mode_for_entry(entry, inner_loop_configs, basis_name);
                    let (modal_premium, prem_interval) =
                        resolve_gpu_premium_schedule(entry, ul.premium_mode, recipe_mode);

                    let mut sc = [0.0_f64; 8];
                    for (i, &r) in ul.surrender_schedule.charges.iter().take(8).enumerate() {
                        sc[i] = r;
                    }
                    // Verify surrender schedule doesn't extend beyond 8 years with non-zero charges.
                    if ul
                        .surrender_schedule
                        .charges
                        .iter()
                        .skip(8)
                        .any(|&r| r > 0.0)
                    {
                        record_alm_warning(
                            collector,
                            DiagnosticCategory::KernelFallback,
                            block_id,
                            alm_month,
                            format!(
                                "routing IUL block '{block_id}' basis '{basis_name}' to FullEngine: \
                                 surrender charge schedule exceeds 8-year KernelId::Iul slots"
                            ),
                        );
                        return Out::refused_mech("surrender_schedule_exceeds_8_years");
                    }

                    let attained_age = (entry.state.attained_age_months / 12) as usize;
                    let corridor_factor = ul
                        .corridor_factors
                        .get(attained_age)
                        .copied()
                        .unwrap_or_else(|| ul.corridor_factors.last().copied().unwrap_or(1.0));

                    max_months = max_months.max(pol_rem as usize);

                    let holding_rate_m = if is_guaranteed {
                        ul.guaranteed_rate_monthly
                    } else {
                        actuarial_math::interest::monthly_equivalent(ic.holding_rate_annual)
                    };

                    let pol = IulPolicyF64 {
                        holding_av: entry.state.account_value,
                        face_amount: entry.overrides.face_amount,
                        premium_monthly: modal_premium,
                        weight: entry.state.inforce,
                        holding_rate_monthly: holding_rate_m,
                        guaranteed_rate_monthly: ul.guaranteed_rate_monthly,
                        expense_av_monthly: exp.percent_of_av_monthly,
                        expense_per_policy_monthly: exp.per_policy_monthly,
                        expense_per_unit_monthly: exp.per_unit_monthly,
                        premium_load_pct: exp.premium_load_pct,
                        corridor_factor,
                        coi_discount_rate_monthly: build_gpu_coi_discount_rate_monthly(Some(ul)),
                        strat0_cap: if is_guaranteed {
                            s0_cfg.floor
                        } else {
                            s0_cfg.cap
                        },
                        strat0_par: if is_guaranteed { 0.0 } else { s0_cfg.par_rate },
                        strat0_floor: s0_cfg.floor,
                        strat0_alloc: *s0_alloc,
                        strat1_cap: s1_cap,
                        strat1_par: s1_par,
                        strat1_floor: s1_floor,
                        strat1_alloc: s1_alloc,
                        sc,
                        attained_age_months: entry.state.attained_age_months,
                        remaining_months: pol_rem,
                        policy_month: entry.state.policy_month.max(1),
                        premium_interval_months: prem_interval.max(1),
                        strat0_term_months: s0_cfg.term_months,
                        strat1_term_months: s1_term,
                        buy_in_delay_months: ic.buy_in_delay_months,
                        flags,
                    };
                    if let Err(err) = pol.validate() {
                        record_alm_warning(
                            collector,
                            DiagnosticCategory::KernelFallback,
                            block_id,
                            alm_month,
                            format!(
                                "routing IUL block '{block_id}' to FullEngine: policy validation failed ({err})"
                            ),
                        );
                        return Out::refused_r(R::UnsupportedProductMechanic);
                    }
                    iul_policies.push(pol);
                    batch_entries.push((pol_idx, entry, basis_idx));
                }

                if batch_entries.is_empty() || max_months == 0 {
                    continue;
                }
                let stoch = stoch_ref.expect("non-empty batch");
                let valuation = target_val_ref.expect("non-empty batch");
                let mort_f64 = mort_ref.unwrap_or_else(|| vec![0.0_f64; 1440]);
                let lapse_f64 = lapse_ref.unwrap_or_default();
                let coi_f64 = coi_ref.unwrap_or_default();

                record_indexed_horizon_truncation_diagnostic(
                    collector,
                    "KernelId::Iul",
                    "iul_horizon_truncated",
                    block_id,
                    basis_name,
                    alm_month,
                    stoch.scenario_template.projection_months,
                    truncated_count,
                    max_needed_months,
                );

                let is_guaranteed =
                    valuation.assumptions.projection_basis == ProjectionBasis::Guaranteed;
                let zero_eq_buf: Vec<f64>;
                let (scenarios, eq_f64): (&[GeneratedScenario], &[f64]) = if is_guaranteed {
                    let Some(scens) = scenario_cache.get_or_generate(stoch, factors, alm_month)
                    else {
                        record_alm_warning(
                            collector,
                            DiagnosticCategory::KernelFallback,
                            block_id,
                            alm_month,
                            format!(
                                "routing IUL block '{block_id}' to FullEngine: inner scenario generation failed"
                            ),
                        );
                        return Out::refused_mech("inner_scenario_generation_failed");
                    };
                    zero_eq_buf = vec![0.0_f64; max_months * scens.len()];
                    (scens, zero_eq_buf.as_slice())
                } else {
                    match scenario_cache
                        .get_or_extract_equity_and_mvr(stoch, factors, alm_month, max_months)
                    {
                        Ok((scens, eq, _)) => (scens, eq),
                        Err(reason) => {
                            record_alm_warning(
                                collector,
                                DiagnosticCategory::KernelFallback,
                                block_id,
                                alm_month,
                                format!("routing IUL block '{block_id}' to FullEngine: {reason}"),
                            );
                            return StochasticDispatchOutcome::refused_mech(reason);
                        }
                    }
                };
                let num_scenarios = scenarios.len();

                let prefer_gpu = self
                    .reserve_dispatcher
                    .as_ref()
                    .is_some_and(|d| d.has_local_gpu());
                let t0 = std::time::Instant::now();
                #[cfg(feature = "gpu")]
                let gpu_fn = Some(|| {
                    let gpu_pols: Vec<_> = iul_policies.iter().map(|p| p.to_gpu()).collect();
                    let eq_f32: Vec<f32> = eq_f64.iter().map(|&v| v as f32).collect();
                    let mort_f32: Vec<f32> = mort_f64.iter().map(|&v| v as f32).collect();
                    let lapse_f32: Vec<f32> = lapse_f64.iter().map(|&v| v as f32).collect();
                    let coi_f32: Vec<f32> = coi_f64.iter().map(|&v| v as f32).collect();
                    actuarial_math::gpu::run_iul_gpu_inner_loop_ncf(
                        &gpu_pols,
                        &eq_f32,
                        &mort_f32,
                        &lapse_f32,
                        &coi_f32,
                        num_scenarios as u32,
                        max_months as u32,
                    )
                });
                #[cfg(not(feature = "gpu"))]
                let gpu_fn: Option<fn() -> Result<AggregateCashFlows, String>> = None;
                let (agg_ncf, used_gpu) = dispatch_local_gpu_or_cpu_mirror(
                    prefer_gpu,
                    "KernelId::Iul",
                    block_id,
                    alm_month,
                    collector,
                    gpu_fn,
                    || {
                        run_iul_ncf_cpu_f64(
                            &iul_policies,
                            eq_f64,
                            &mort_f64,
                            &lapse_f64,
                            &coi_f64,
                            num_scenarios,
                            max_months,
                        )
                    },
                );
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;

                let (av_total, csv_total) = compute_batch_av_and_csv(&batch_entries);
                let (total_reserve, prov) = aggregate_indexed_reserve(
                    self,
                    &agg_ncf,
                    scenarios,
                    valuation,
                    None,
                    stoch.cte_level,
                    av_total,
                    csv_total,
                    max_months,
                    used_gpu,
                    ReserveModelTier::SimplifiedKernel,
                );
                let _ = valuation_date; // calendar adjustment matches carry seed (t=0 exact)
                let fallback_disc = valuation.assumptions.discount_rate;
                let (seeds, ids) = build_va_carry_seeds(
                    &batch_entries,
                    basis_name,
                    total_reserve,
                    av_total,
                    fallback_disc,
                );
                let bucket =
                    classify_execution(prefer_gpu, used_gpu, cfg!(feature = "gpu"), executor);
                staged.push_basis(
                    basis_name.clone(),
                    stochastic_provenance_key(
                        block_id,
                        alm_month,
                        subgroup_key,
                        basis_name,
                        None,
                        "iul",
                    ),
                    total_reserve,
                    prov,
                    seeds,
                    ids,
                );
                staged.push_basis_routing(basis_name.clone(), bucket);

                tracing::info!(
                    block = %block_id,
                    month = alm_month,
                    basis = %basis_name,
                    policies = batch_entries.len(),
                    scenarios = num_scenarios,
                    cte_level = stoch.cte_level,
                    total_reserve,
                    used_gpu,
                    elapsed_ms,
                    "IUL stochastic reserves computed via KernelId::Iul"
                );
            }
        }

        // Every committed IUL basis executed `KernelId::Iul` (GPU or IR CPU mirror),
        // matching `UlStandard`'s `ReserveModelTier::SimplifiedKernel` provenance.
        staged.commit(self, pre_reserves, true, collector, block_id, alm_month)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::sync::Arc;

    use super::IndexedScenarioCache;
    use crate::alm::inner_loop::ReserveComputeContext;
    use crate::diagnostics::{DiagnosticCategory, DiagnosticCollector};

    use actuarial_math::annuity::{
        Ag54Params, DeferredAnnuityTemplate, RilaCrediting, RilaStrategy, RilaTemplate,
    };
    use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
    use actuarial_math::gpvad::{AccumulationMode, ReserveModelTier};
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };
    use actuarial_math::policy_month::deferred_annuity::{CreditState, DeferredAnnuityState};
    use actuarial_math::scenario::asset_class::AssetClass;
    use actuarial_math::scenario::config::ScenarioConfig;
    use actuarial_math::scenario::equity_classes::{
        AssetClassReturnModel, AssetClassSpec, MultiAssetClassConfig,
    };
    use chrono::NaiveDate;
    use flexible_engine::charges::{
        Charge, ChargeBasis, ChargeFrequency, ExpenseCharges, SurrenderChargeSchedule,
    };
    use flexible_engine::fund_bucket::{
        ChargeDeductionStrategy, EligibleValueMethod, IndexSegmentConfig,
    };
    use flexible_engine::product::IndexedCrediting;
    use flexible_engine::types::{CycleStep, ProjectionBasis};
    use flexible_engine::{
        FlexibleAssumptions, InnerLoopConfig, InnerLoopFrequency, InnerLoopValuation,
        PolicyOverrides, PolicyState, StochasticInnerConfig, UniversalLifeProduct,
    };

    use super::super::asset_model::SimpleAssetModel;
    use super::super::block_product::{BlockProduct, DeferredAnnuityBlockProduct};
    use super::super::credited_rate::{CreditedRateStrategy, PriorMonthEarned};
    use super::super::reserve_dispatch::LocalDispatcher;
    use super::super::types::{
        AlmRunConfig, AssetPortfolio, BlockState, ContractState, EconomicScenario,
        MonthlyEconomicData, PolicyStateEntry,
    };
    use super::super::{AlmOrchestrator, AlmParallelConfig, AssetModel};

    fn flat_mortality(annual_qx: f64) -> MortalityAssumptionSet {
        let table = MortalityTable::new(vec![annual_qx; 105 * 102], 20, 124, 102, 0);
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &table,
            &[],
        ))
    }

    fn flat_lapse(annual_w: f64) -> LapseTable {
        LapseTable::new_simple(
            vec![annual_w; 60],
            LapseMetadata::new(
                "Test_Lapse".into(),
                "Unit Test".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            60,
        )
        .unwrap()
    }

    fn test_stochastic_config(
        num_scenarios: u32,
        months: u32,
        cte_level: f64,
    ) -> StochasticInnerConfig {
        let mut template = ScenarioConfig::goes_style_prescribed();
        template.num_scenarios = num_scenarios;
        template.projection_months = months;
        template.equity = None;
        template.asset_classes = Some(MultiAssetClassConfig {
            classes: vec![AssetClassSpec {
                class: AssetClass::Equity,
                model: AssetClassReturnModel::Gbm {
                    mu: 0.04,
                    sigma: 0.20,
                },
                correlation_with_factors: [-0.2, 0.0, 0.0],
                initial_value: 1.0,
            }],
            class_correlations: vec![vec![1.0]],
        });
        StochasticInnerConfig {
            scenario_template: template,
            num_scenarios,
            cte_level,
            seed: 4242,
        }
    }

    fn test_outer_econ(months: u32) -> EconomicScenario {
        EconomicScenario {
            months: (0..=months)
                .map(|m| MonthlyEconomicData {
                    month: m,
                    risk_free_rate: 0.04,
                    credit_spread: 0.005,
                    yield_curve: None,
                    factor_values: Some([0.0, 0.0, 0.0]),
                    derived: Vec::new(),
                    equity_return: None,
                })
                .collect(),
        }
    }

    fn make_block_state(block_id: &str, policies: Vec<PolicyStateEntry>) -> BlockState {
        BlockState {
            block_id: block_id.to_string(),
            asset_portfolio: AssetPortfolio::new(0.0),
            policies,
            credited_rates: BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        }
    }

    fn build_rila_block_and_product(
        n_policies: usize,
        ag54: Option<Ag54Params>,
        strategy: RilaStrategy,
        term_years: u32,
    ) -> (String, BlockProduct, BlockState) {
        let pkey = "RILA_TEST".to_string();
        let nonforfeiture_rate = if ag54.is_some() { None } else { Some(0.02) };
        let tpl = RilaTemplate {
            product_code: pkey.clone(),
            surrender_charge: vec![0.08, 0.07, 0.06, 0.05, 0.04, 0.03],
            free_withdrawal_pct: 0.10,
            crediting: RilaCrediting {
                strategy,
                term_years,
                rop_death: true,
                rop_max_age: 80,
                ag54,
                index_returns: vec![0.06],
                monthly_index_returns: vec![],
            },
            nonforfeiture_rate,
        };
        let da_prod = DeferredAnnuityBlockProduct::new(
            pkey.clone(),
            55,
            DeferredAnnuityTemplate::Rila(Box::new(tpl)),
            HashMap::new(),
        );
        let spec = da_prod.spec();
        let mut policies = Vec::with_capacity(n_policies);
        for i in 0..n_policies {
            let prem = 100_000.0 + (i as f64) * 5_000.0;
            let state = PolicyState {
                policy_month: 1,
                attained_age_months: 55 * 12,
                account_value: 0.0,
                inforce: 1.0,
                issue_year: Some(2026),
                ..Default::default()
            };
            let da_state = DeferredAnnuityState {
                credit: CreditState::new_business(spec),
                ..Default::default()
            };
            policies.push(PolicyStateEntry {
                policy_id: format!("RILA_{i:04}"),
                product_id: pkey.clone(),
                product_key: pkey.clone(),
                issue_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                state,
                overrides: PolicyOverrides {
                    face_amount: prem,
                    annual_premium: prem,
                    premium_mode: Some(1),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: ContractState::DeferredAnnuity { state: da_state },
            });
        }
        let block = make_block_state("RILA_BLK", policies);
        (pkey, BlockProduct::DeferredAnnuity(da_prod), block)
    }

    fn build_iul_block_and_product(
        n_policies: usize,
        charge_strategy: ChargeDeductionStrategy,
        accum_cycle: bool,
        with_duration_schedule: bool,
    ) -> (String, UniversalLifeProduct, BlockState) {
        let pkey = "IUL_TEST".to_string();
        let mut ul = UniversalLifeProduct::new(&pkey, 40, 250_000.0, 6_000.0)
            .with_corridor_factor(1.50)
            .with_guaranteed_rate(0.0)
            .with_maturity_age(43)
            .with_premium_mode(1)
            .with_expense_charges(ExpenseCharges {
                per_policy_monthly: 10.0,
                premium_load_percent: 0.05,
                per_unit_monthly: 0.20,
            })
            .with_surrender_schedule(SurrenderChargeSchedule::percentage(vec![
                0.10, 0.09, 0.08, 0.07,
            ]));
        if with_duration_schedule {
            ul = ul.with_charges(vec![Charge {
                name: "graded_prem_load".into(),
                amount: 0.06,
                guaranteed_amount: 0.08,
                frequency: ChargeFrequency::PerPremium,
                basis: ChargeBasis::PercentOfPremium,
                schedule: Some(vec![0.10, 0.08, 0.06]),
                guaranteed_schedule: Some(vec![0.12, 0.10, 0.08]),
            }]);
        }
        ul.indexed_crediting = Some(IndexedCrediting {
            holding_rate_annual: 0.025,
            buy_in_delay_months: 1,
            charge_strategy,
            strategies: vec![
                (
                    IndexSegmentConfig {
                        term_months: 12,
                        cap: 0.085,
                        par_rate: 1.0,
                        floor: 0.0,
                        index_id: "SP500".into(),
                        buy_in_delay_months: 1,
                        eligible_value_method: EligibleValueMethod::DepositAmount,
                    },
                    0.60,
                ),
                (
                    IndexSegmentConfig {
                        term_months: 24,
                        cap: 1e9,
                        par_rate: 0.75,
                        floor: 0.0,
                        index_id: "SP500".into(),
                        buy_in_delay_months: 1,
                        eligible_value_method: EligibleValueMethod::DepositAmount,
                    },
                    0.40,
                ),
            ],
            index_map: HashMap::from([("SP500".into(), "equity".into())]),
        });
        if accum_cycle {
            ul.cycle_steps = vec![
                CycleStep::ApplyPremium,
                CycleStep::DeductExpenseCharges,
                CycleStep::CreditInterest,
                CycleStep::CalculateDeathBenefit,
                CycleStep::CalculateNAAR,
                CycleStep::DeductCOI,
                CycleStep::ApplyMortality,
                CycleStep::ApplyLapse,
                CycleStep::CalculateSurrenderValue,
                CycleStep::RecordEndOfPeriod,
            ];
        }
        let mut policies = Vec::with_capacity(n_policies);
        for i in 0..n_policies {
            let state = PolicyState::from_ul_product(&ul, 0.0);
            policies.push(PolicyStateEntry {
                policy_id: format!("IUL_{i:04}"),
                product_id: pkey.clone(),
                product_key: pkey.clone(),
                issue_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                state,
                overrides: PolicyOverrides {
                    face_amount: 250_000.0,
                    annual_premium: 6_000.0,
                    premium_mode: Some(1),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: ContractState::None,
            });
        }
        let block = make_block_state("IUL_BLK", policies);
        (pkey, ul, block)
    }

    fn simple_models(block_id: &str) -> HashMap<String, Box<dyn AssetModel>> {
        HashMap::from([(block_id.to_string(), Box::new(SimpleAssetModel) as _)])
    }

    fn simple_strats(block_id: &str) -> HashMap<String, Box<dyn CreditedRateStrategy>> {
        HashMap::from([(block_id.to_string(), Box::new(PriorMonthEarned) as _)])
    }

    #[test]
    fn alm_rila_stochastic_dispatch_computes_t0_and_midterm_reserves_with_carry() {
        let (pkey, prod, block) = build_rila_block_and_product(
            4,
            Some(Ag54Params::default()),
            RilaStrategy::BufferCap {
                cap: Some(0.14),
                buffer: 0.10,
            },
            2,
        );
        let mort = flat_mortality(0.01);
        let lapse = flat_lapse(0.04);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04)
            .with_lapse(&lapse)
            .with_discount_rate(0.04)
            .with_max_months(36);
        let products = HashMap::from([(pkey.clone(), Arc::new(prod))]);
        let il = HashMap::from([(
            pkey.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "rila_cte70".to_string(),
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
                stochastic: Some(test_stochastic_config(16, 36, 0.70)),
            },
        )]);

        let cfg = AlmRunConfig {
            projection_months: 12,
            seed_credited_rate: 0.04,
            economic_scenario: test_outer_econ(12),
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        };
        let assump_map = HashMap::from([(pkey, assumptions)]);
        let models = simple_models("RILA_BLK");
        let strats = simple_strats("RILA_BLK");

        // 1. Default (no dispatcher): RILA runs FullEngine (F1/F2) and emits
        //    ProjectionTruncated when surviving AV is truncated at horizon (F4).
        let full_orch = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        );
        let mut full_blocks = vec![block.clone()];
        let full_res = full_orch.run(
            &mut full_blocks,
            &cfg,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );
        assert!(
            full_res.diagnostics.iter().any(|d| {
                d.category == crate::diagnostics::DiagnosticCategory::ProjectionTruncated
                    && d.message.contains("rila_horizon_truncated")
            }),
            "expected rila_horizon_truncated warning on FullEngine, got: {:?}",
            full_res.diagnostics
        );
        let non_trunc_warnings: Vec<_> = full_res
            .diagnostics
            .iter()
            .filter(|d| {
                d.severity == crate::diagnostics::Severity::Warning
                    && d.category != crate::diagnostics::DiagnosticCategory::ProjectionTruncated
            })
            .collect();
        assert!(
            non_trunc_warnings.is_empty(),
            "unexpected FullEngine RILA warnings: {non_trunc_warnings:?}"
        );

        let full_months = &full_res.block_results["RILA_BLK"];
        let f_m0 = full_months[0].total_reserves["rila_cte70"];
        let f_m6 = full_months[6].total_reserves["rila_cte70"];
        let f_m12 = full_months[12].total_reserves["rila_cte70"];
        assert!(
            f_m0.is_finite(),
            "t=0 FullEngine RILA reserve must be finite"
        );
        assert!(
            f_m6.is_finite() && f_m6 != 0.0,
            "mid-year carried FullEngine RILA reserve missing"
        );
        assert!(
            f_m12.is_finite() && f_m12 > 0.0,
            "m=12 mid-term AG 54 FullEngine RILA reserve should be > 0, got {f_m12}"
        );
        assert_eq!(
            full_months[0].reserve_movements["rila_cte70"].model_tier,
            ReserveModelTier::FullEngine
        );
        assert_eq!(
            full_months[12].reserve_movements["rila_cte70"].model_tier,
            ReserveModelTier::FullEngine
        );

        // 2. Opt-in (LocalDispatcher with CPU mirror): runs KernelId::Rila,
        //    tags SimplifiedKernel, and matches FullEngine to < 1e-9 (F1/F2/F11).
        let mut cpu_disp = LocalDispatcher::with_worker_id("test-rila-cpu");
        cpu_disp.use_gpu = false;
        let kernel_orch =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                .with_reserve_dispatcher(Arc::new(cpu_disp));
        let mut kernel_blocks = vec![block];
        let kernel_res = kernel_orch.run(
            &mut kernel_blocks,
            &cfg,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );
        let kernel_months = &kernel_res.block_results["RILA_BLK"];
        for m in [0usize, 6usize, 12usize] {
            let fv = full_months[m].total_reserves["rila_cte70"];
            let kv = kernel_months[m].total_reserves["rila_cte70"];
            let rel = (kv - fv).abs() / fv.abs().max(1.0);
            assert!(
                rel < 1e-9,
                "RILA m={m}: KernelId::Rila ({kv:.6}) vs FullEngine ({fv:.6}), rel={rel:.3e}"
            );
        }
        assert_eq!(
            kernel_months[0].reserve_movements["rila_cte70"].model_tier,
            ReserveModelTier::SimplifiedKernel
        );
        assert_eq!(
            kernel_months[12].reserve_movements["rila_cte70"].model_tier,
            ReserveModelTier::SimplifiedKernel
        );
    }

    #[test]
    fn alm_rila_mixed_block_emits_diagnostic_and_refuses_split_cte() {
        let (rila_key, rila_prod, mut block) = build_rila_block_and_product(
            2,
            None,
            RilaStrategy::BufferStep {
                step_rate: 0.08,
                buffer: 0.10,
            },
            1,
        );
        let ul_key = "PLAIN_UL".to_string();
        let ul_prod = UniversalLifeProduct::new(&ul_key, 45, 200_000.0, 4_000.0);
        let ul_entry = PolicyStateEntry {
            policy_id: "UL_MIX_0".into(),
            product_id: ul_key.clone(),
            product_key: ul_key.clone(),
            issue_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            state: PolicyState::from_ul_product(&ul_prod, 10_000.0),
            overrides: PolicyOverrides {
                face_amount: 200_000.0,
                annual_premium: 4_000.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract: ContractState::None,
        };
        block.policies.push(ul_entry);

        let mort = flat_mortality(0.01);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04)
            .with_discount_rate(0.04)
            .with_max_months(24);
        let mut products = HashMap::new();
        products.insert(rila_key.clone(), Arc::new(rila_prod));
        products.insert(
            ul_key.clone(),
            Arc::new(BlockProduct::UniversalLife(ul_prod)),
        );

        let stoch = test_stochastic_config(8, 24, 0.70);
        let mk_cfg = || InnerLoopConfig {
            valuations: vec![InnerLoopValuation {
                basis_name: "cte70".to_string(),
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
            stochastic: Some(stoch.clone()),
        };
        let mut il = HashMap::new();
        il.insert(rila_key.clone(), mk_cfg());
        il.insert(ul_key.clone(), mk_cfg());

        let cfg = AlmRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.04,
            economic_scenario: test_outer_econ(1),
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        };
        let assump_map = HashMap::from([(rila_key, assumptions.clone()), (ul_key, assumptions)]);
        let models = simple_models("RILA_BLK");
        let strats = simple_strats("RILA_BLK");

        // 1. Block grouping WITH dispatcher: UL must NOT silently dispatch before
        //    RILA checks mixed families (F3), both kernels refuse, and FullEngine
        //    still computes valid reserves for BOTH UL and RILA (F1).
        let mut disp = LocalDispatcher::with_worker_id("test-mixed");
        disp.use_gpu = false;
        let disp_orch = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_reserve_dispatcher(Arc::new(disp));
        let mut blocks_disp = vec![block.clone()];
        let res_disp = disp_orch.run(
            &mut blocks_disp,
            &cfg,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );
        assert!(
            res_disp
                .diagnostics
                .iter()
                .any(|d| d.message.contains("mixed RILA and non-RILA")),
            "expected RILA mixed-block refusal even when dispatcher attached, got: {:?}",
            res_disp.diagnostics
        );
        assert!(
            !res_disp
                .diagnostics
                .iter()
                .any(|d| d.message.contains("Product key not found")),
            "rejected RILA must fall back to FullEngine rather than logging Product key not found: {:?}",
            res_disp.diagnostics
        );
        let disp_total = res_disp.block_results["RILA_BLK"][0].total_reserves["cte70"];

        // 2. Block grouping WITHOUT dispatcher: exact same FullEngine reserve (F3).
        let nodisp_orch = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        );
        let mut blocks_nodisp = vec![block.clone()];
        let res_nodisp = nodisp_orch.run(
            &mut blocks_nodisp,
            &cfg,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );
        let nodisp_total = res_nodisp.block_results["RILA_BLK"][0].total_reserves["cte70"];
        assert!(
            (disp_total - nodisp_total).abs() <= 1e-9 * nodisp_total.abs().max(1.0),
            "Block grouping must give identical reserve with ({disp_total}) vs without ({nodisp_total}) dispatcher"
        );

        // 3. Explicit ProductFamily grouping: both kernels dispatch independently
        //    with NO mixed-block refusal warning and match FullEngine (F3).
        let mut disp2 = LocalDispatcher::with_worker_id("test-family");
        disp2.use_gpu = false;
        let fam_orch = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_cte_aggregation_grouping(actuarial_math::gpvad::CteAggregationGrouping::ProductFamily)
        .with_reserve_dispatcher(Arc::new(disp2));
        let mut blocks_fam = vec![block];
        let res_fam = fam_orch.run(
            &mut blocks_fam,
            &cfg,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );
        assert!(
            !res_fam
                .diagnostics
                .iter()
                .any(|d| d.message.contains("mixed RILA") || d.message.contains("mixes RILA")),
            "ProductFamily grouping must not emit mixed-block warning, got: {:?}",
            res_fam.diagnostics
        );
        assert!(res_fam.block_results["RILA_BLK"][0].total_reserves["cte70"].is_finite());
    }

    #[test]
    fn alm_rila_rejected_custom_reserve_fn_falls_back_to_full_engine_with_nonzero_reserve() {
        // F1 + F6: Custom `reserve_fn` is gated out of `KernelId::Rila` and must
        // route cleanly to `FullEngine` (never dropping RILA to 0 reserve).
        let (pkey, prod, block) = build_rila_block_and_product(
            2,
            None,
            RilaStrategy::BufferCap {
                cap: Some(0.12),
                buffer: 0.10,
            },
            1,
        );
        let mort = flat_mortality(0.01);
        let lapse = flat_lapse(0.04);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04)
            .with_lapse(&lapse)
            .with_discount_rate(0.04)
            .with_max_months(24);
        let products = HashMap::from([(pkey.clone(), Arc::new(prod))]);
        let il = HashMap::from([(
            pkey.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "rila_custom".to_string(),
                    assumptions: assumptions.clone(),
                    reserve_fn: Arc::new(|acc| acc.final_account_value),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Annual,
                stochastic: Some(test_stochastic_config(8, 24, 0.70)),
            },
        )]);
        let cfg = AlmRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.04,
            economic_scenario: test_outer_econ(1),
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        };
        let assump_map = HashMap::from([(pkey, assumptions)]);
        let models = simple_models("RILA_BLK");
        let strats = simple_strats("RILA_BLK");
        let mut disp = LocalDispatcher::with_worker_id("test-rila-custom");
        disp.use_gpu = false;
        let orch = AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
            .with_reserve_dispatcher(Arc::new(disp));
        let mut blocks = vec![block];
        let res = orch.run(
            &mut blocks,
            &cfg,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.message.contains("custom reserve_fn")),
            "expected custom reserve_fn fallback diagnostic, got: {:?}",
            res.diagnostics
        );
        let r0 = res.block_results["RILA_BLK"][0].total_reserves["rila_custom"];
        assert!(
            r0.is_finite() && r0 > 0.0,
            "FullEngine RILA fallback must produce positive custom reserve, got {r0}"
        );
        assert_eq!(
            res.block_results["RILA_BLK"][0].reserve_movements["rila_custom"].model_tier,
            ReserveModelTier::FullEngine
        );
    }

    #[test]
    fn alm_iul_truncated_horizon_does_not_endow_and_emits_truncation_diagnostic() {
        // F4: When `projection_months < remaining_to_maturity`, KernelId::Iul
        // must NOT prematurely endow AV at horizon end and must emit
        // `ProjectionTruncated` (`iul_horizon_truncated`), matching FullEngine.
        let mort = flat_mortality(0.004);
        let lapse = flat_lapse(0.03);
        let (pkey, mut ul, block) =
            build_iul_block_and_product(2, ChargeDeductionStrategy::ProRata, true, false);
        ul.maturity_age = 100; // 720m to maturity >> 36m horizon
        let assumptions = FlexibleAssumptions::new(&mort, 0.025)
            .with_lapse(&lapse)
            .with_discount_rate(0.04)
            .with_max_months(36);
        let products = HashMap::from([(pkey.clone(), Arc::new(BlockProduct::UniversalLife(ul)))]);
        let il = HashMap::from([(
            pkey.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "iul_cte70".to_string(),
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
                stochastic: Some(test_stochastic_config(8, 36, 0.70)),
            },
        )]);
        let cfg = AlmRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.025,
            economic_scenario: test_outer_econ(1),
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        };
        let assump_map = HashMap::from([(pkey, assumptions)]);
        let models = simple_models("IUL_BLK");
        let strats = simple_strats("IUL_BLK");

        let full_orch = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        );
        let mut full_blocks = vec![block.clone()];
        let full_res = full_orch.run(
            &mut full_blocks,
            &cfg,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );
        let full_v = full_res.block_results["IUL_BLK"][0].total_reserves["iul_cte70"];

        let mut disp = LocalDispatcher::with_worker_id("test-iul-trunc");
        disp.use_gpu = false;
        let kern_orch =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                .with_reserve_dispatcher(Arc::new(disp));
        let mut kern_blocks = vec![block];
        let kern_res = kern_orch.run(
            &mut kern_blocks,
            &cfg,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );
        let kern_v = kern_res.block_results["IUL_BLK"][0].total_reserves["iul_cte70"];
        assert!(
            kern_res.diagnostics.iter().any(|d| {
                d.category == crate::diagnostics::DiagnosticCategory::ProjectionTruncated
                    && d.message.contains("iul_horizon_truncated")
            }),
            "expected iul_horizon_truncated warning, got: {:?}",
            kern_res.diagnostics
        );
        let rel = (kern_v - full_v).abs() / full_v.abs().max(1.0);
        assert!(
            rel < 1e-9,
            "truncated IUL kernel ({kern_v:.4}) must match FullEngine ({full_v:.4}) without premature endowment, rel={rel:.3e}"
        );
        // E4 / E16: Verify IUL kernel wrote accumulation provenance.
        let iul_prov = kern_orch
            .stochastic_reserve_provenance()
            .expect("provenance lock");
        let p = &iul_prov["IUL_BLK_m0_iul_cte70_iul"];
        assert_eq!(p.accumulation_mode, AccumulationMode::ExactCpuF64);
        assert_eq!(p.model_tier, ReserveModelTier::SimplifiedKernel);
    }

    #[test]
    fn alm_rila_gpvad_guard_alignment_provenance_and_duration_exclusion_diagnostic() {
        // F7 + F8 + E16 (E4) + E13/E14:
        // 1. GPVAD enabled with `outer_firing: false` must NOT trigger GPVAD on
        //    indexed dispatch (matching FullEngine's `gpvad_source`).
        // 2. GPVAD enabled with `outer_firing: true` DOES trigger GPVAD and
        //    records `AggregateReserveProvenance` with `ExactCpuF64` + truthful tier.
        // 3. Enabling `stochastic_duration` on a RILA block emits an explicit
        //    `EffectiveDurationSkipped` (`non_ul_duration_excluded`) warning.
        use super::super::reinvestment::StochasticDurationConfig;
        use crate::alm::GpvadReserveConfig;

        let (pkey, prod, block) = build_rila_block_and_product(
            2,
            None,
            RilaStrategy::BufferCap {
                cap: Some(0.14),
                buffer: 0.10,
            },
            1,
        );
        let mort = flat_mortality(0.01);
        let lapse = flat_lapse(0.04);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04)
            .with_lapse(&lapse)
            .with_discount_rate(0.04)
            .with_max_months(24);
        let products = HashMap::from([(pkey.clone(), Arc::new(prod))]);
        let il = HashMap::from([(
            pkey.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "best_estimate".to_string(),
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
                stochastic: Some(test_stochastic_config(8, 24, 0.70)),
            },
        )]);
        let cfg = AlmRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.04,
            economic_scenario: test_outer_econ(1),
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        };
        let assump_map = HashMap::from([(pkey, assumptions)]);
        let models = simple_models("RILA_BLK");
        let strats = simple_strats("RILA_BLK");

        // 1. GPVAD enabled, outer_firing = false -> stays on cte_pv_ncf (F7).
        let mut orch_no_outer = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("test-rila-f7")))
        .with_stochastic_duration(StochasticDurationConfig {
            tolerance_years: 0.25,
            min_scenarios: 2,
            max_scenarios: 8,
            from_month: 0,
            effective: None,
            key_rate: None,
        });
        orch_no_outer.set_gpvad_config(Some(GpvadReserveConfig {
            enabled: true,
            outer_firing: false,
            ..Default::default()
        }));
        let mut blocks1 = vec![block.clone()];
        let res1 = orch_no_outer.run(
            &mut blocks1,
            &cfg,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );
        {
            let prov = orch_no_outer
                .stochastic_reserve_provenance()
                .expect("provenance lock");
            let p = &prov["RILA_BLK_m0_best_estimate_rila"];
            assert_eq!(
                p.regulatory_basis, "cte_pv_ncf",
                "outer_firing=false must NOT invoke GPVAD on indexed dispatch (F7)"
            );
            assert_eq!(p.accumulation_mode, AccumulationMode::ExactCpuF64);
            assert_eq!(p.model_tier, ReserveModelTier::SimplifiedKernel);
        }
        assert!(
            res1.diagnostics.iter().any(|d| {
                d.category == crate::diagnostics::DiagnosticCategory::EffectiveDurationSkipped
                    && d.message.contains("non_ul_duration_excluded")
            }),
            "expected F8 non-UL duration exclusion warning for RILA block, got: {:?}",
            res1.diagnostics
        );

        // 2. GPVAD enabled, outer_firing = true -> invokes GPVAD and writes provenance (F7).
        let mut orch_outer =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id(
                    "test-rila-f7-on",
                )));
        orch_outer.set_gpvad_config(Some(GpvadReserveConfig {
            enabled: true,
            outer_firing: true,
            ..Default::default()
        }));
        let mut blocks2 = vec![block];
        let _res2 = orch_outer.run(
            &mut blocks2,
            &cfg,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );
        {
            let prov = orch_outer
                .stochastic_reserve_provenance()
                .expect("provenance lock");
            let p = &prov["RILA_BLK_m0_best_estimate_rila"];
            assert_ne!(
                p.regulatory_basis, "cte_pv_ncf",
                "outer_firing=true must invoke GPVAD on indexed dispatch (F7)"
            );
            assert_eq!(p.accumulation_mode, AccumulationMode::ExactCpuF64);
            assert_eq!(p.model_tier, ReserveModelTier::SimplifiedKernel);
        }
    }

    #[test]
    fn stochastic_batch_params_mismatch_catches_floor_and_template_drift() {
        // F5: Verify `stochastic_batch_params_mismatch` rejects differing
        // `floor_at_zero` and differing `scenario_template` model parameters.
        let mort = flat_mortality(0.01);
        let assump = FlexibleAssumptions::new(&mort, 0.04).with_discount_rate(0.04);
        let mk_val = |floor: bool| InnerLoopValuation {
            basis_name: "b".into(),
            assumptions: assump.clone(),
            reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: floor,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        };
        let s1 = test_stochastic_config(8, 24, 0.70);
        let mut s2 = s1.clone();
        if let Some(ref mut ac) = s2.scenario_template.asset_classes {
            ac.classes[0].model = AssetClassReturnModel::Gbm {
                mu: 0.09,
                sigma: 0.25,
            };
        }
        let v_false = mk_val(false);
        let v_true = mk_val(true);
        assert!(
            super::super::inner_loop::stochastic_batch_params_mismatch(
                &s1, &v_false, &s1, &v_true, false
            )
            .is_some_and(|r| r.contains("floor_at_zero"))
        );
        assert!(
            super::super::inner_loop::stochastic_batch_params_mismatch(
                &s1, &v_false, &s2, &v_false, false
            )
            .is_some_and(|r| r.contains("scenario_template"))
        );
    }

    #[test]
    fn alm_iul_simplified_kernel_matches_full_engine_across_cycles_and_bases() {
        let mort = flat_mortality(0.004);
        let lapse = flat_lapse(0.03);

        for (label, charge_strategy, accum_cycle, proj_basis) in [
            (
                "ProRata_Accum_Current",
                ChargeDeductionStrategy::ProRata,
                true,
                ProjectionBasis::Current,
            ),
            (
                "FixedFirst_Std_Current",
                ChargeDeductionStrategy::FixedFirst,
                false,
                ProjectionBasis::Current,
            ),
            (
                "ProRata_Accum_Guaranteed",
                ChargeDeductionStrategy::ProRata,
                true,
                ProjectionBasis::Guaranteed,
            ),
        ] {
            let (pkey, ul, block) =
                build_iul_block_and_product(4, charge_strategy, accum_cycle, false);
            let mut assumptions = FlexibleAssumptions::new(&mort, 0.025)
                .with_lapse(&lapse)
                .with_discount_rate(0.04)
                .with_max_months(36);
            assumptions.projection_basis = proj_basis;

            let products =
                HashMap::from([(pkey.clone(), Arc::new(BlockProduct::UniversalLife(ul)))]);
            let il = HashMap::from([(
                pkey.clone(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "iul_cte70".to_string(),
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
                    stochastic: Some(test_stochastic_config(16, 36, 0.70)),
                },
            )]);

            let cfg = AlmRunConfig {
                projection_months: 1,
                seed_credited_rate: 0.025,
                economic_scenario: test_outer_econ(1),
                projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            };
            let assump_map = HashMap::from([(pkey, assumptions)]);
            let models = simple_models("IUL_BLK");
            let strats = simple_strats("IUL_BLK");

            // 1. Reference: FullEngine (no reserve_dispatcher).
            let full_orch = AlmOrchestrator::with_parallel_config(
                products.clone(),
                AlmParallelConfig::sequential(),
            );
            let mut full_blocks = vec![block.clone()];
            let full_res = full_orch.run(
                &mut full_blocks,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );
            let full_val = full_res.block_results["IUL_BLK"][0].total_reserves["iul_cte70"];

            // 2. KernelId::Iul path (reserve_dispatcher attached).
            let kernel_orch =
                AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                    .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("test-iul")));
            let mut kernel_blocks = vec![block];
            let kernel_res = kernel_orch.run(
                &mut kernel_blocks,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );
            let kernel_val = kernel_res.block_results["IUL_BLK"][0].total_reserves["iul_cte70"];

            let warnings: Vec<_> = kernel_res
                .diagnostics
                .iter()
                .filter(|d| {
                    d.severity == crate::diagnostics::Severity::Warning
                        && matches!(
                            d.category,
                            crate::diagnostics::DiagnosticCategory::KernelFallback
                                | crate::diagnostics::DiagnosticCategory::ReserveCalculationFailed
                        )
                })
                .collect();
            assert!(
                warnings.is_empty(),
                "{label}: unexpected fallback warnings: {warnings:?}"
            );

            let rel = (kernel_val - full_val).abs() / full_val.abs().max(1.0);
            assert!(
                rel < 1e-9,
                "{label}: KernelId::Iul ({kernel_val:.6}) vs FullEngine ({full_val:.6}), rel={rel:.3e}"
            );
            assert_eq!(
                kernel_res.block_results["IUL_BLK"][0].reserve_movements["iul_cte70"].model_tier,
                ReserveModelTier::SimplifiedKernel
            );
        }
    }

    #[test]
    fn alm_iul_open_segments_and_duration_charges_fallback_with_explicit_diagnostic() {
        let mort = flat_mortality(0.004);
        let lapse = flat_lapse(0.03);
        let assumptions = FlexibleAssumptions::new(&mort, 0.025)
            .with_lapse(&lapse)
            .with_discount_rate(0.04)
            .with_max_months(36);
        let models = simple_models("IUL_BLK");
        let strats = simple_strats("IUL_BLK");

        // Case A: Mid-term open segments at alm_month = 12 must emit explicit diagnostic
        // and fall back cleanly to FullEngine.
        {
            let (pkey, ul, block) =
                build_iul_block_and_product(2, ChargeDeductionStrategy::ProRata, true, false);
            let products =
                HashMap::from([(pkey.clone(), Arc::new(BlockProduct::UniversalLife(ul)))]);
            let il = HashMap::from([(
                pkey.clone(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "iul_cte70".to_string(),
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
                    stochastic: Some(test_stochastic_config(8, 36, 0.70)),
                },
            )]);
            let assump_map = HashMap::from([(pkey, assumptions.clone())]);
            let cfg = AlmRunConfig {
                projection_months: 12,
                seed_credited_rate: 0.025,
                economic_scenario: test_outer_econ(12),
                projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            };
            let orch =
                AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                    .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("test-iul")));
            let mut blocks = vec![block];
            let res = orch.run(
                &mut blocks,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );
            assert!(
                res.diagnostics
                    .iter()
                    .any(|d| d.message.contains("mid-term open IUL index segments")),
                "expected mid-term open segment fallback diagnostic at m=12, got: {:?}",
                res.diagnostics
            );
            assert!(res.block_results["IUL_BLK"][12].total_reserves["iul_cte70"].is_finite());
            assert!(
                res.block_results["IUL_BLK"][12]
                    .reserve_movements
                    .get("iul_cte70")
                    .is_none_or(|mv| mv.model_tier == ReserveModelTier::FullEngine)
            );
        }

        // Case B: Duration-varying structured charge schedule must emit explicit diagnostic
        // and fall back cleanly to FullEngine.
        {
            let (pkey, ul, block) =
                build_iul_block_and_product(2, ChargeDeductionStrategy::ProRata, true, true);
            let products =
                HashMap::from([(pkey.clone(), Arc::new(BlockProduct::UniversalLife(ul)))]);
            let il = HashMap::from([(
                pkey.clone(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "iul_cte70".to_string(),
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
                    stochastic: Some(test_stochastic_config(8, 36, 0.70)),
                },
            )]);
            let assump_map = HashMap::from([(pkey, assumptions)]);
            let cfg = AlmRunConfig {
                projection_months: 1,
                seed_credited_rate: 0.025,
                economic_scenario: test_outer_econ(1),
                projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            };
            let orch =
                AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                    .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("test-iul")));
            let mut blocks = vec![block];
            let res = orch.run(
                &mut blocks,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );
            assert!(
                res.diagnostics
                    .iter()
                    .any(|d| d.message.contains("duration-varying IUL charge schedule")),
                "expected duration-varying charge fallback diagnostic, got: {:?}",
                res.diagnostics
            );
            assert!(res.block_results["IUL_BLK"][0].total_reserves["iul_cte70"].is_finite());
            assert!(
                res.block_results["IUL_BLK"][0]
                    .reserve_movements
                    .get("iul_cte70")
                    .is_none_or(|mv| mv.model_tier == ReserveModelTier::FullEngine)
            );
        }
    }

    #[cfg(feature = "gpu")]
    #[test]
    #[ignore = "requires GPU hardware"]
    fn alm_metal_gpu_rila_and_iul_end_to_end_match_cpu_reference() {
        let mort = flat_mortality(0.008);
        let lapse = flat_lapse(0.035);

        // 1. RILA end-to-end ALM GPU vs CPU parity (64 policies, AG 54 HP + dynamic MVR, m=0 and m=12).
        {
            let (pkey, prod, block) = build_rila_block_and_product(
                64,
                Some(Ag54Params::default()),
                RilaStrategy::BufferCap {
                    cap: Some(0.14),
                    buffer: 0.10,
                },
                2,
            );
            let assumptions = FlexibleAssumptions::new(&mort, 0.04)
                .with_lapse(&lapse)
                .with_discount_rate(0.04)
                .with_max_months(60);
            let products = HashMap::from([(pkey.clone(), Arc::new(prod))]);
            let il = HashMap::from([(
                pkey.clone(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "rila_cte70".to_string(),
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
                    stochastic: Some(test_stochastic_config(32, 60, 0.70)),
                },
            )]);
            let assump_map = HashMap::from([(pkey, assumptions)]);
            let models = simple_models("RILA_BLK");
            let strats = simple_strats("RILA_BLK");
            let cfg = AlmRunConfig {
                projection_months: 12,
                seed_credited_rate: 0.04,
                economic_scenario: test_outer_econ(12),
                projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            };

            let cpu_orch = AlmOrchestrator::with_parallel_config(
                products.clone(),
                AlmParallelConfig::sequential(),
            );
            let mut cpu_blocks = vec![block.clone()];
            let cpu_res = cpu_orch.run(
                &mut cpu_blocks,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );

            let gpu_orch =
                AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                    .with_reserve_dispatcher(Arc::new(
                        LocalDispatcher::with_worker_id("metal-rila").with_use_gpu(true),
                    ));
            let mut gpu_blocks = vec![block];
            let gpu_res = gpu_orch.run(
                &mut gpu_blocks,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );

            for m in [0usize, 12usize] {
                let c = cpu_res.block_results["RILA_BLK"][m].total_reserves["rila_cte70"];
                let g = gpu_res.block_results["RILA_BLK"][m].total_reserves["rila_cte70"];
                let rel = (g - c).abs() / c.abs().max(1.0);
                eprintln!("ALM RILA Metal GPU m={m}: gpu={g:.4} cpu={c:.4} rel={rel:.3e}");
                assert!(rel < 1e-5, "ALM RILA GPU m={m} rel diff {rel:.3e} >= 1e-5");
                assert_eq!(
                    gpu_res.block_results["RILA_BLK"][m].reserve_movements["rila_cte70"].model_tier,
                    ReserveModelTier::SimplifiedKernel
                );
            }
        }

        // 2. IUL end-to-end ALM GPU vs FullEngine CPU parity (64 policies, dual-strategy ladder).
        {
            let (pkey, ul, block) =
                build_iul_block_and_product(64, ChargeDeductionStrategy::ProRata, true, false);
            let assumptions = FlexibleAssumptions::new(&mort, 0.025)
                .with_lapse(&lapse)
                .with_discount_rate(0.04)
                .with_max_months(36);
            let products =
                HashMap::from([(pkey.clone(), Arc::new(BlockProduct::UniversalLife(ul)))]);
            let il = HashMap::from([(
                pkey.clone(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "iul_cte70".to_string(),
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
                    stochastic: Some(test_stochastic_config(32, 36, 0.70)),
                },
            )]);
            let assump_map = HashMap::from([(pkey, assumptions)]);
            let models = simple_models("IUL_BLK");
            let strats = simple_strats("IUL_BLK");
            let cfg = AlmRunConfig {
                projection_months: 1,
                seed_credited_rate: 0.025,
                economic_scenario: test_outer_econ(1),
                projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            };

            let cpu_orch = AlmOrchestrator::with_parallel_config(
                products.clone(),
                AlmParallelConfig::sequential(),
            );
            let mut cpu_blocks = vec![block.clone()];
            let cpu_res = cpu_orch.run(
                &mut cpu_blocks,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );

            let gpu_orch =
                AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                    .with_reserve_dispatcher(Arc::new(
                        LocalDispatcher::with_worker_id("metal-iul").with_use_gpu(true),
                    ));
            let mut gpu_blocks = vec![block];
            let gpu_res = gpu_orch.run(
                &mut gpu_blocks,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );

            let c = cpu_res.block_results["IUL_BLK"][0].total_reserves["iul_cte70"];
            let g = gpu_res.block_results["IUL_BLK"][0].total_reserves["iul_cte70"];
            let rel = (g - c).abs() / c.abs().max(1.0);
            eprintln!("ALM IUL Metal GPU m=0: gpu={g:.4} cpu={c:.4} rel={rel:.3e}");
            assert!(rel < 1e-5, "ALM IUL GPU rel diff {rel:.3e} >= 1e-5");
            assert_eq!(
                gpu_res.block_results["IUL_BLK"][0].reserve_movements["iul_cte70"].model_tier,
                ReserveModelTier::SimplifiedKernel
            );
        }
    }

    /// F11: Exercise shipped products directly from `config/product_mappings.toml`
    /// (`RILA_BUFFER` and `RILA_AG54`) through `KernelId::Rila` vs `FullEngine`
    /// (`DeferredAnnuityFamily`), and exercise shipped `data/products/iul_accumulation.toml`
    /// verifying clean fallback to `FullEngine` with an explicit `KernelFallback` diagnostic.
    #[test]
    fn alm_shipped_rila_buffer_and_ag54_through_kernel_and_iul_accumulation_fallback() {
        use actuarial_math::product::ProductMappingConfig;
        use flexible_engine::product_config::{PolicyInputs, ProductConfigFile};
        use flexible_engine::valuation_method::ValuationMethodLibrary;

        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let pm_cfg = ProductMappingConfig::parse(
            r#"
[products.RILA_BUFFER]
kind = "rila"
inforce_types = []
[products.RILA_BUFFER.params]
strategy = "buffer_cap"
cap = 0.12
buffer = 0.10
term_years = 1
rop_death = true
rop_max_age = 80
ag54_interim = false
gmsv_rate = 0.01
surrender_charge = [0.09, 0.08, 0.07, 0.06, 0.05, 0.04]
free_withdrawal_pct = 0.10
index_returns = [0.15, -0.15, -0.05, 0.20]
[products.RILA_BUFFER.accounts]
cash = "00110100"

[products.RILA_AG54]
kind = "rila"
inforce_types = []
[products.RILA_AG54.params]
strategy = "buffer_cap"
cap = 0.12
buffer = 0.10
term_years = 1
rop_death = true
rop_max_age = 80
ag54_interim = true
vol = 0.15
div_yield = 0.0
mvr = 0.03
trading_cost_kappa = 0.001
surrender_charge = [0.09, 0.08, 0.07, 0.06, 0.05, 0.04]
free_withdrawal_pct = 0.10
index_returns = [0.15, -0.15, -0.05, 0.20]
[products.RILA_AG54.accounts]
cash = "00110100"
"#,
        )
        .expect("inline RILA config parses");

        let mort = flat_mortality(0.008);
        let lapse = flat_lapse(0.04);

        // 1. Both shipped RILA products (`RILA_BUFFER` Book AV and `RILA_AG54` AG 54 HP)
        //    must pass the KernelId::Rila gate and match FullEngine (`DeferredAnnuityFamily`).
        for code in ["RILA_BUFFER", "RILA_AG54"] {
            let section = pm_cfg.products.get(code).unwrap_or_else(|| {
                panic!("missing shipped product '{code}' in product_mappings.toml")
            });
            let template = DeferredAnnuityTemplate::from_section(code, section)
                .unwrap_or_else(|e| panic!("parse shipped '{code}': {e}"))
                .unwrap_or_else(|| panic!("'{code}' did not parse as DeferredAnnuityTemplate"));
            let issue_age = 60_u32;
            let prod = BlockProduct::DeferredAnnuity(DeferredAnnuityBlockProduct::new(
                code.to_string(),
                issue_age,
                template,
                HashMap::new(),
            ));
            let spec = prod.as_deferred_annuity().unwrap().spec();
            assert!(
                spec.rila_gpu_kernel_unsupported_reason().is_none(),
                "shipped '{code}' should be KernelId::Rila eligible, got {:?}",
                spec.rila_gpu_kernel_unsupported_reason()
            );

            let pkey = format!("{code}_60");
            let mut policies = Vec::new();
            for i in 0..3 {
                let prem = 100_000.0 + 25_000.0 * i as f64;
                let da_state = DeferredAnnuityState {
                    credit: CreditState::new_business(spec),
                    ..Default::default()
                };
                let pol_state = PolicyState {
                    policy_month: 1,
                    attained_age_months: issue_age * 12,
                    account_value: 0.0,
                    inforce: 1.0 + 0.5 * i as f64,
                    issue_year: Some(2026),
                    ..Default::default()
                };
                policies.push(PolicyStateEntry {
                    policy_id: format!("{code}_P{i}"),
                    product_id: pkey.clone(),
                    product_key: pkey.clone(),
                    issue_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                    state: pol_state,
                    contract: ContractState::DeferredAnnuity { state: da_state },
                    overrides: PolicyOverrides {
                        face_amount: prem,
                        annual_premium: prem,
                        premium_mode: Some(1),
                        minimum_monthly_premium: None,
                    },
                    vul_returns: None,
                });
            }
            let block = make_block_state("SHIPPED_RILA", policies);
            let assumptions = FlexibleAssumptions::new(&mort, 0.04)
                .with_lapse(&lapse)
                .with_discount_rate(0.04)
                .with_max_months(36);
            let products = HashMap::from([(pkey.clone(), Arc::new(prod))]);
            let il = HashMap::from([(
                pkey.clone(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "rila_cte70".to_string(),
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
                    stochastic: Some(test_stochastic_config(8, 36, 0.70)),
                },
            )]);
            let assump_map = HashMap::from([(pkey, assumptions)]);
            let models = simple_models("SHIPPED_RILA");
            let strats = simple_strats("SHIPPED_RILA");
            let cfg = AlmRunConfig {
                projection_months: 1,
                seed_credited_rate: 0.04,
                economic_scenario: test_outer_econ(1),
                projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            };

            let kernel_orch = AlmOrchestrator::with_parallel_config(
                products.clone(),
                AlmParallelConfig::sequential(),
            )
            .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("shipped-rila")));
            let mut kb = vec![block.clone()];
            let k_res = kernel_orch.run(
                &mut kb,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );

            let full_orch =
                AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
            let mut fb = vec![block];
            let f_res = full_orch.run(
                &mut fb,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );

            let kr = k_res.block_results["SHIPPED_RILA"][0].total_reserves["rila_cte70"];
            let fr = f_res.block_results["SHIPPED_RILA"][0].total_reserves["rila_cte70"];
            let rel = (kr - fr).abs() / fr.abs().max(1.0);
            assert!(
                rel < 1e-11,
                "shipped '{code}': KernelId::Rila ({kr}) vs FullEngine ({fr}) rel={rel:.3e}"
            );
            assert_eq!(
                k_res.block_results["SHIPPED_RILA"][0].reserve_movements["rila_cte70"].model_tier,
                ReserveModelTier::SimplifiedKernel
            );
            assert_eq!(
                f_res.block_results["SHIPPED_RILA"][0].reserve_movements["rila_cte70"].model_tier,
                ReserveModelTier::FullEngine
            );
        }

        // 2. Shipped `data/products/iul_accumulation.toml` carries a 12-year surrender
        //    charge schedule (> 8-year KernelId::Iul slots) and duration-varying charges,
        //    so with a dispatcher attached it must route cleanly to `FullEngine` with
        //    an explicit `KernelFallback` diagnostic and finite reserve.
        let iul_path = crate::alm::test_fixtures::products_dir().join("iul_accumulation.toml");
        let mut iul_cfg = ProductConfigFile::from_file(&iul_path)
            .unwrap_or_else(|e| panic!("load {}: {e}", iul_path.display()));
        let method_lib =
            ValuationMethodLibrary::from_directory(repo_root.join("data/valuation-methods"))
                .expect("load valuation method library");
        iul_cfg
            .hydrate_with_library(&method_lib)
            .expect("hydrate iul_accumulation");
        let ul = iul_cfg
            .build(PolicyInputs {
                issue_age: 45,
                face_amount: 500_000.0,
                target_premium: 12_000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::from([
                    ("Gender".into(), "M".into()),
                    ("Risk_Class".into(), "NS".into()),
                ]),
            })
            .expect("build iul_accumulation product");
        let pkey = "IUL_ACCUM_SHIPPED".to_string();
        let pol_state = PolicyState::from_ul_product(&ul, 0.0);
        let block = make_block_state(
            "SHIPPED_IUL",
            vec![PolicyStateEntry {
                policy_id: "IUL_SHIP_0".to_string(),
                product_id: pkey.clone(),
                product_key: pkey.clone(),
                issue_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                state: pol_state,
                contract: ContractState::None,
                overrides: PolicyOverrides {
                    face_amount: 500_000.0,
                    annual_premium: 12_000.0,
                    premium_mode: Some(12),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
            }],
        );
        let assumptions = FlexibleAssumptions::new(&mort, 0.025)
            .with_lapse(&lapse)
            .with_discount_rate(0.04)
            .with_max_months(36);
        let products = HashMap::from([(pkey.clone(), Arc::new(BlockProduct::UniversalLife(ul)))]);
        let il = HashMap::from([(
            pkey.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "iul_cte70".to_string(),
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
                stochastic: Some(test_stochastic_config(6, 36, 0.70)),
            },
        )]);
        let assump_map = HashMap::from([(pkey, assumptions)]);
        let models = simple_models("SHIPPED_IUL");
        let strats = simple_strats("SHIPPED_IUL");
        let cfg = AlmRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.025,
            economic_scenario: test_outer_econ(1),
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        };
        let orch = AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
            .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("shipped-iul")));
        let mut blocks = vec![block];
        let res = orch.run(
            &mut blocks,
            &cfg,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.category == DiagnosticCategory::KernelFallback),
            "shipped iul_accumulation.toml should emit KernelFallback diagnostic, got: {:?}",
            res.diagnostics
        );
        assert!(res.block_results["SHIPPED_IUL"][0].total_reserves["iul_cte70"].is_finite());
        assert!(
            res.block_results["SHIPPED_IUL"][0]
                .reserve_movements
                .get("iul_cte70")
                .is_none_or(|mv| mv.model_tier == ReserveModelTier::FullEngine)
        );
    }

    /// F11: Verify batch-shape fidelity, policy-ID matching on `dispatched_ids` and
    /// `carry_seeds`, AV-pro-rata allocation conservation, and invariance to policy
    /// ordering for both `KernelId::Rila` and `KernelId::Iul`.
    #[test]
    fn alm_indexed_batch_shape_policy_id_matching_and_order_invariance() {
        let mort = flat_mortality(0.008);
        let lapse = flat_lapse(0.035);
        let econ = test_outer_econ(1);
        let empty_portfolio = AssetPortfolio::new(0.0);
        let empty_assump: HashMap<String, FlexibleAssumptions<'_>> = HashMap::new();
        let reserve_ctx = ReserveComputeContext {
            econ: &econ.months[0],
            economic_scenario: &econ,
            asset_portfolio: &empty_portfolio,
            credited_rate_history: &[],
            earned_rate_history: &[],
            current_credited_rate: 0.04,
            initializers: None,
            assumptions_by_product: &empty_assump,
            credited_rate_strategies: None,
        };

        // 1. RILA batch-shape + ID-matching + policy-order invariance.
        {
            let (pkey, prod, mut block) = build_rila_block_and_product(
                7,
                Some(Ag54Params::default()),
                RilaStrategy::BufferCap {
                    cap: Some(0.14),
                    buffer: 0.10,
                },
                2,
            );
            // Give each policy a distinct AV so pro-rata allocation is non-trivial.
            for (i, p) in block.policies.iter_mut().enumerate() {
                p.state.account_value = 50_000.0 + (i as f64) * 17_500.0;
                p.state.inforce = 1.0 + (i as f64) * 0.25;
            }
            let expected_ids: HashSet<String> =
                block.policies.iter().map(|p| p.policy_id.clone()).collect();
            let assumptions = FlexibleAssumptions::new(&mort, 0.04)
                .with_lapse(&lapse)
                .with_discount_rate(0.04)
                .with_max_months(36);
            let products = HashMap::from([(pkey.clone(), Arc::new(prod))]);
            let il = HashMap::from([(
                pkey,
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "rila_cte70".to_string(),
                        assumptions,
                        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                        premium_per_payment: None,
                        floor_at_zero: false,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    }],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(test_stochastic_config(8, 36, 0.70)),
                },
            )]);
            let orch =
                AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                    .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id(
                        "shape-rila",
                    )));
            let collector = DiagnosticCollector::new();
            let mut res_fwd = HashMap::new();
            let out_fwd = orch.dispatch_rila_stochastic_reserves(
                &block.policies,
                0,
                &il,
                "RILA_SHAPE",
                ReserveModelTier::SimplifiedKernel,
                &reserve_ctx,
                &HashSet::new(),
                &collector,
                &mut res_fwd,
            );
            assert_eq!(out_fwd.dispatched_ids, expected_ids);
            assert_eq!(out_fwd.carry_seeds.len(), block.policies.len());
            let alloc_sum: f64 = out_fwd
                .carry_seeds
                .iter()
                .map(|s| s.per_unit_reserve * block.policies[s.policy_idx].state.inforce)
                .sum();
            let block_res = res_fwd["rila_cte70"];
            assert!(
                (alloc_sum - block_res).abs() <= 1e-8 * block_res.abs().max(1.0),
                "RILA carry seed sum {alloc_sum} != block reserve {block_res}"
            );

            // Reverse policy order -> identical block reserve and exact same ID set.
            let mut reversed = block.policies.clone();
            reversed.reverse();
            let mut res_rev = HashMap::new();
            let out_rev = orch.dispatch_rila_stochastic_reserves(
                &reversed,
                0,
                &il,
                "RILA_SHAPE",
                ReserveModelTier::SimplifiedKernel,
                &reserve_ctx,
                &HashSet::new(),
                &collector,
                &mut res_rev,
            );
            assert_eq!(out_rev.dispatched_ids, expected_ids);
            let rel = (res_rev["rila_cte70"] - block_res).abs() / block_res.abs().max(1.0);
            assert!(rel < 1e-12, "RILA order invariance drift rel={rel:.3e}");
        }

        // 2. IUL batch-shape + ID-matching + policy-order invariance.
        {
            let (pkey, ul, mut block) =
                build_iul_block_and_product(7, ChargeDeductionStrategy::ProRata, true, false);
            for (i, p) in block.policies.iter_mut().enumerate() {
                p.state.account_value = 10_000.0 + (i as f64) * 6_500.0;
                p.state.inforce = 1.0 + (i as f64) * 0.2;
            }
            let expected_ids: HashSet<String> =
                block.policies.iter().map(|p| p.policy_id.clone()).collect();
            let assumptions = FlexibleAssumptions::new(&mort, 0.025)
                .with_lapse(&lapse)
                .with_discount_rate(0.04)
                .with_max_months(36);
            let products =
                HashMap::from([(pkey.clone(), Arc::new(BlockProduct::UniversalLife(ul)))]);
            let il = HashMap::from([(
                pkey,
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "iul_cte70".to_string(),
                        assumptions,
                        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                        premium_per_payment: None,
                        floor_at_zero: false,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    }],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(test_stochastic_config(8, 36, 0.70)),
                },
            )]);
            let orch =
                AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                    .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id(
                        "shape-iul",
                    )));
            let collector = DiagnosticCollector::new();
            let val_date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
            let mut res_fwd = HashMap::new();
            let out_fwd = orch.dispatch_iul_stochastic_reserves(
                &block.policies,
                0,
                val_date,
                &il,
                "IUL_SHAPE",
                ReserveModelTier::SimplifiedKernel,
                &reserve_ctx,
                &HashSet::new(),
                &collector,
                &mut res_fwd,
            );
            assert_eq!(out_fwd.dispatched_ids, expected_ids);
            assert_eq!(out_fwd.carry_seeds.len(), block.policies.len());
            let alloc_sum: f64 = out_fwd
                .carry_seeds
                .iter()
                .map(|s| s.per_unit_reserve * block.policies[s.policy_idx].state.inforce)
                .sum();
            let block_res = res_fwd["iul_cte70"];
            assert!(
                (alloc_sum - block_res).abs() <= 1e-8 * block_res.abs().max(1.0),
                "IUL carry seed sum {alloc_sum} != block reserve {block_res}"
            );

            let mut reversed = block.policies.clone();
            reversed.reverse();
            let mut res_rev = HashMap::new();
            let out_rev = orch.dispatch_iul_stochastic_reserves(
                &reversed,
                0,
                val_date,
                &il,
                "IUL_SHAPE",
                ReserveModelTier::SimplifiedKernel,
                &reserve_ctx,
                &HashSet::new(),
                &collector,
                &mut res_rev,
            );
            assert_eq!(out_rev.dispatched_ids, expected_ids);
            let rel = (res_rev["iul_cte70"] - block_res).abs() / block_res.abs().max(1.0);
            assert!(rel < 1e-12, "IUL order invariance drift rel={rel:.3e}");
        }
    }

    /// F12: Verify `IndexedScenarioCache` generates scenarios only once across
    /// multiple bases sharing the same stochastic generator, and verify a
    /// multi-basis RILA run matches `FullEngine` on every basis.
    #[test]
    fn alm_indexed_multi_basis_reuses_scenario_cache_identically() {
        let stoch = test_stochastic_config(8, 36, 0.70);
        let factors = [0.015, 0.015, 0.015];
        let mut cache = IndexedScenarioCache::default();
        let (s1_len, eq1_0) = {
            let (scens, eq, _mvr) = cache
                .get_or_extract_equity_and_mvr(&stoch, factors, 0, 36)
                .expect("first generation");
            (scens.len(), eq[0])
        };
        let (s2_len, eq2_0) = {
            let (scens, eq, _mvr) = cache
                .get_or_extract_equity_and_mvr(&stoch, factors, 0, 36)
                .expect("second cached lookup");
            (scens.len(), eq[0])
        };
        assert_eq!(s1_len, s2_len);
        assert_eq!(eq1_0.to_bits(), eq2_0.to_bits());
        assert_eq!(
            cache.generation_calls, 1,
            "scenario cache must generate scenarios once across bases"
        );

        // Multi-basis RILA run (`be_4pct` + `stat_3pct`) matches FullEngine on both bases.
        let mort = flat_mortality(0.008);
        let lapse = flat_lapse(0.035);
        let (pkey, prod, block) = build_rila_block_and_product(
            4,
            Some(Ag54Params::default()),
            RilaStrategy::BufferCap {
                cap: Some(0.14),
                buffer: 0.10,
            },
            2,
        );
        let be_assump = FlexibleAssumptions::new(&mort, 0.04)
            .with_lapse(&lapse)
            .with_discount_rate(0.04)
            .with_max_months(36);
        let stat_assump = FlexibleAssumptions::new(&mort, 0.03)
            .with_lapse(&lapse)
            .with_discount_rate(0.03)
            .with_max_months(36);
        let products = HashMap::from([(pkey.clone(), Arc::new(prod))]);
        let il = HashMap::from([(
            pkey.clone(),
            InnerLoopConfig {
                valuations: vec![
                    InnerLoopValuation {
                        basis_name: "be_4pct".to_string(),
                        assumptions: be_assump.clone(),
                        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                        premium_per_payment: None,
                        floor_at_zero: false,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    },
                    InnerLoopValuation {
                        basis_name: "stat_3pct".to_string(),
                        assumptions: stat_assump,
                        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                        premium_per_payment: None,
                        floor_at_zero: false,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    },
                ],
                frequency: InnerLoopFrequency::Annual,
                stochastic: Some(stoch),
            },
        )]);
        let assump_map = HashMap::from([(pkey, be_assump)]);
        let models = simple_models("RILA_BLK");
        let strats = simple_strats("RILA_BLK");
        let cfg = AlmRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.04,
            economic_scenario: test_outer_econ(1),
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        };

        let k_orch = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("multi-basis")));
        let mut kb = vec![block.clone()];
        let k_res = k_orch.run(
            &mut kb,
            &cfg,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );

        let f_orch =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
        let mut fb = vec![block];
        let f_res = f_orch.run(
            &mut fb,
            &cfg,
            &models,
            &strats,
            &assump_map,
            Some(&il),
            None,
        );

        for basis in ["be_4pct", "stat_3pct"] {
            let kr = k_res.block_results["RILA_BLK"][0].total_reserves[basis];
            let fr = f_res.block_results["RILA_BLK"][0].total_reserves[basis];
            let rel = (kr - fr).abs() / fr.abs().max(1.0);
            assert!(
                rel < 1e-11,
                "multi-basis RILA '{basis}': kernel ({kr}) vs FullEngine ({fr}) rel={rel:.3e}"
            );
        }
    }

    #[test]
    fn rila_and_iul_product_key_subgroups_disambiguate_provenance_keys() {
        use crate::alm::reserve_dispatch::LocalDispatcher;
        use actuarial_math::gpvad::{CteAggregationGrouping, ReserveModelTier};

        let mort = flat_mortality(0.008);
        let lapse = flat_lapse(0.035);
        let assump = FlexibleAssumptions::new(&mort, 0.03)
            .with_lapse(&lapse)
            .with_discount_rate(0.04)
            .with_max_months(24);
        let cfg = AlmRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.03,
            economic_scenario: test_outer_econ(1),
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        };

        // 1. RILA: 2 product keys under ProductKey grouping (SimplifiedKernel & FullEngine)
        //    plus heterogeneous FullEngine cohorts under Block grouping.
        {
            let (_base_key, prod, mut block) = build_rila_block_and_product(
                2,
                None,
                RilaStrategy::BufferCap {
                    buffer: 0.10,
                    cap: Some(0.12),
                },
                2,
            );
            let ka = "RILA_KEY_A".to_string();
            let kb = "RILA_KEY_B".to_string();
            block.policies[0].product_id = ka.clone();
            block.policies[0].product_key = ka.clone();
            block.policies[0].state.account_value = 80_000.0;
            block.policies[1].product_id = kb.clone();
            block.policies[1].product_key = kb.clone();
            block.policies[1].state.account_value = 160_000.0;

            let prod_arc = Arc::new(prod);
            let products =
                HashMap::from([(ka.clone(), Arc::clone(&prod_arc)), (kb.clone(), prod_arc)]);
            let assump_map =
                HashMap::from([(ka.clone(), assump.clone()), (kb.clone(), assump.clone())]);
            let make_il = |cte: f64| InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "rila_cte".into(),
                    assumptions: assump.clone(),
                    reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Annual,
                stochastic: Some(test_stochastic_config(6, 24, cte)),
            };
            let il = HashMap::from([(ka.clone(), make_il(0.70)), (kb.clone(), make_il(0.85))]);
            let models = simple_models("RILA_BLK");
            let strats = simple_strats("RILA_BLK");

            let mut disp = LocalDispatcher::with_worker_id("rila-pk-prov");
            disp.use_gpu = false;
            let k_orch = AlmOrchestrator::with_parallel_config(
                products.clone(),
                AlmParallelConfig::sequential(),
            )
            .with_cte_aggregation_grouping(CteAggregationGrouping::ProductKey)
            .with_reserve_dispatcher(Arc::new(disp));
            let mut kb_vec = vec![block.clone()];
            k_orch.run(
                &mut kb_vec,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );
            {
                let prov = k_orch
                    .stochastic_reserve_provenance()
                    .expect("provenance lock");
                let pa = &prov["RILA_BLK_m0_RILA_KEY_A_rila_cte_rila"];
                let pb = &prov["RILA_BLK_m0_RILA_KEY_B_rila_cte_rila"];
                assert!((pa.cte_level - 0.70).abs() < 1e-12);
                assert!((pb.cte_level - 0.85).abs() < 1e-12);
                assert_eq!(pa.model_tier, ReserveModelTier::SimplifiedKernel);
                assert_eq!(pb.model_tier, ReserveModelTier::SimplifiedKernel);
            }

            let f_pk = AlmOrchestrator::with_parallel_config(
                products.clone(),
                AlmParallelConfig::sequential(),
            )
            .with_cte_aggregation_grouping(CteAggregationGrouping::ProductKey);
            let mut fpk_vec = vec![block.clone()];
            f_pk.run(
                &mut fpk_vec,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );
            {
                let prov = f_pk
                    .stochastic_reserve_provenance()
                    .expect("provenance lock");
                let pa = &prov["RILA_BLK_m0_RILA_KEY_A_rila_cte_rila"];
                let pb = &prov["RILA_BLK_m0_RILA_KEY_B_rila_cte_rila"];
                assert!((pa.cte_level - 0.70).abs() < 1e-12);
                assert!((pb.cte_level - 0.85).abs() < 1e-12);
                assert_eq!(pa.model_tier, ReserveModelTier::FullEngine);
                assert_eq!(pb.model_tier, ReserveModelTier::FullEngine);
            }

            let f_blk =
                AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                    .with_cte_aggregation_grouping(CteAggregationGrouping::Block);
            let mut fblk_vec = vec![block];
            f_blk.run(
                &mut fblk_vec,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );
            {
                let prov = f_blk
                    .stochastic_reserve_provenance()
                    .expect("provenance lock");
                let c0 = &prov["RILA_BLK_m0_rila_cte_c0_rila"];
                let c1 = &prov["RILA_BLK_m0_rila_cte_c1_rila"];
                assert!((c0.cte_level - 0.70).abs() < 1e-12);
                assert!((c1.cte_level - 0.85).abs() < 1e-12);
                assert_eq!(c0.model_tier, ReserveModelTier::FullEngine);
                assert_eq!(c1.model_tier, ReserveModelTier::FullEngine);
            }
        }

        // 2. IUL: 2 product keys under ProductKey grouping (SimplifiedKernel).
        {
            let (_base_key, ul, mut block) =
                build_iul_block_and_product(2, ChargeDeductionStrategy::ProRata, false, false);
            let ka = "IUL_KEY_A".to_string();
            let kb = "IUL_KEY_B".to_string();
            block.policies[0].product_id = ka.clone();
            block.policies[0].product_key = ka.clone();
            block.policies[1].product_id = kb.clone();
            block.policies[1].product_key = kb.clone();

            let ul_arc = Arc::new(BlockProduct::UniversalLife(ul));
            let products = HashMap::from([(ka.clone(), Arc::clone(&ul_arc)), (kb.clone(), ul_arc)]);
            let assump_map =
                HashMap::from([(ka.clone(), assump.clone()), (kb.clone(), assump.clone())]);
            let make_il = |cte: f64| InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "iul_cte".into(),
                    assumptions: assump.clone(),
                    reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Annual,
                stochastic: Some(test_stochastic_config(6, 24, cte)),
            };
            let il = HashMap::from([(ka.clone(), make_il(0.70)), (kb.clone(), make_il(0.85))]);
            let models = simple_models("IUL_BLK");
            let strats = simple_strats("IUL_BLK");

            let mut disp = LocalDispatcher::with_worker_id("iul-pk-prov");
            disp.use_gpu = false;
            let k_orch =
                AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                    .with_cte_aggregation_grouping(CteAggregationGrouping::ProductKey)
                    .with_reserve_dispatcher(Arc::new(disp));
            let mut kb_vec = vec![block];
            k_orch.run(
                &mut kb_vec,
                &cfg,
                &models,
                &strats,
                &assump_map,
                Some(&il),
                None,
            );
            let prov = k_orch
                .stochastic_reserve_provenance()
                .expect("provenance lock");
            let pa = &prov["IUL_BLK_m0_IUL_KEY_A_iul_cte_iul"];
            let pb = &prov["IUL_BLK_m0_IUL_KEY_B_iul_cte_iul"];
            assert!((pa.cte_level - 0.70).abs() < 1e-12);
            assert!((pb.cte_level - 0.85).abs() < 1e-12);
            assert_eq!(pa.model_tier, ReserveModelTier::SimplifiedKernel);
            assert_eq!(pb.model_tier, ReserveModelTier::SimplifiedKernel);
        }
    }

    #[test]
    fn cell_coverage_bitmasks_handle_boundaries_and_disjoint_ranges() {
        use super::{attained_age_year_mask, policy_year_mask};
        // Full mortality table range [0..=1439] covers all 120 attained ages (0..=119).
        assert_eq!(attained_age_year_mask(0, 1439), (1_u128 << 120) - 1);
        // Beyond table range yields empty mask without overflow.
        assert_eq!(attained_age_year_mask(1440, 2000), 0);
        // Disjoint ranges keep intermediate gaps unset.
        let m = attained_age_year_mask(40 * 12, 42 * 12 + 11)
            | attained_age_year_mask(70 * 12, 71 * 12 + 5);
        assert_ne!(m & (1_u128 << 40), 0);
        assert_ne!(m & (1_u128 << 42), 0);
        assert_eq!(m & (1_u128 << 55), 0, "gap age 55 must stay unset");
        assert_ne!(m & (1_u128 << 70), 0);
        assert_ne!(m & (1_u128 << 71), 0);

        // Full lapse range [1..=60] covers all 60 policy years.
        assert_eq!(policy_year_mask(1, 60), (1_u64 << 60) - 1);
        // Beyond year 60 yields empty mask without overflow.
        assert_eq!(policy_year_mask(61, 80), 0);
        let y = policy_year_mask(1, 3) | policy_year_mask(10, 12);
        assert_ne!(y & (1_u64 << 0), 0);
        assert_ne!(y & (1_u64 << 2), 0);
        assert_eq!(y & (1_u64 << 5), 0, "gap policy year 6 must stay unset");
        assert_ne!(y & (1_u64 << 9), 0);
        assert_ne!(y & (1_u64 << 11), 0);
    }

    #[test]
    fn indexed_lapse_table_reports_held_flat_only_for_active_years_and_refuses_uncovered_age() {
        use super::{build_indexed_lapse_table_f64, policy_year_mask};
        use actuarial_math::common::rate_table::RateTableBuilder;
        let mort = flat_mortality(0.01);
        let rt = RateTableBuilder::new("indexed_lapse_30yr")
            .add_dimension("issue_age", 30, 50)
            .add_dimension("policy_year", 1, 30)
            .build_with_fill(40.0)
            .unwrap();
        let lapse = LapseTable::from_rate_table(&rt, "indexed_lapse_30yr").unwrap();
        let val = InnerLoopValuation {
            basis_name: "stat".into(),
            assumptions: FlexibleAssumptions::new(&mort, 0.04).with_lapse(&lapse),
            reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: true,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        };
        let (_, held_inside) =
            build_indexed_lapse_table_f64(&val, 40, policy_year_mask(1, 30)).unwrap();
        assert_eq!(held_inside, None);
        assert!(!lapse.held_flat_notice_raised());

        let (tbl, held_past) =
            build_indexed_lapse_table_f64(&val, 40, policy_year_mask(2, 31)).unwrap();
        assert_eq!(held_past, Some(31));
        assert_eq!(tbl[30 * 12], tbl[29 * 12]);
        assert!(!lapse.held_flat_notice_raised());

        let err = build_indexed_lapse_table_f64(&val, 25, policy_year_mask(1, 10)).unwrap_err();
        assert_eq!(err, "lapse lookup missing within active horizon");

        // Invalid terminal rate (-1.0 per thousand at year 30) must refuse rather than clamp (#746 F3).
        let mut invalid_rt = rt.clone();
        invalid_rt.set(&[40, 30], -1.0).unwrap();
        let invalid_lapse =
            LapseTable::from_rate_table(&invalid_rt, "indexed_lapse_invalid").unwrap();
        let invalid_val = InnerLoopValuation {
            assumptions: FlexibleAssumptions::new(&mort, 0.04).with_lapse(&invalid_lapse),
            ..val
        };
        let invalid_err =
            build_indexed_lapse_table_f64(&invalid_val, 40, policy_year_mask(2, 31)).unwrap_err();
        assert_eq!(invalid_err, "lapse lookup missing within active horizon");
    }
}
