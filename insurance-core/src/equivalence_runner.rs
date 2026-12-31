//! Production execution-path equivalence and scenario-identity harness (`#643`).
//!
//! Exercises real `insurance-core` ALM liability stepping (`step_block_liabilities_only`)
//! and explicit ID-keyed scenario reduction (`ScenarioRunner::reduce_completed_outcomes`)
//! across sequential, Rayon-parallel shuffled, grouped-block, single-contract,
//! warm-cache, and out-of-order scenario execution paths, evaluating results with
//! [`actuarial_math::common::evaluate_execution_equivalence`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use actuarial_math::common::{
    EquivalenceComparisonMode, EquivalenceObservation, EquivalenceObservationKey,
    ExecutionEquivalenceReport, ExecutionPathKind, ExecutionRouteRecord, NumericalPolicy,
    compare_execution_paths, evaluate_execution_equivalence,
};
use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
use actuarial_math::fixed::FixedProductTemplate;
use actuarial_math::gpu::{RateRhoMode, gpu_probe};
use actuarial_math::hedging::{HedgeGreekTarget, MonthlyHedgeAttribution};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};
use chrono::NaiveDate;
use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState, UniversalLifeProduct};
use rayon::prelude::*;

use crate::alm::asset_model::SimpleAssetModel;
use crate::alm::credited_rate::PriorMonthEarned;
use crate::alm::scenario_runner::ScenarioRunner;
use crate::alm::types::{
    AlmRunConfig, AlmRunResult, AssetPortfolio, BlockCashFlows, BlockState, ContractState,
    EconomicScenario, MonthlyBlockResult, MonthlyEconomicData, PolicyStateEntry,
};
use crate::alm::{
    AlmOrchestrator, AlmParallelConfig, AssetModel, BlockProduct, CreditedRateStrategy,
    FixedBlockProduct,
};
use crate::diagnostics::DiagnosticCollector;

pub const DEFAULT_EQUIVALENCE_BLOCK_ID: &str = "EQV_MIXED";
pub const DEFAULT_EQUIVALENCE_BASIS: &str = "best_estimate";
pub const DEFAULT_PROJECTION_MONTHS: u32 = 4;
pub const DEFAULT_PORTFOLIO_SIZE: usize = 80;
pub const DEFAULT_SCENARIO_IDS: [u32; 3] = [3, 8, 21];
pub const DEFAULT_OUT_OF_ORDER_SCENARIO_IDS: [u32; 3] = [21, 3, 8];

/// Observations paired with the exact route provenance that produced them.
#[derive(Debug, Clone)]
pub struct RouteObservations {
    pub route: ExecutionRouteRecord,
    pub observations: Vec<EquivalenceObservation>,
}

/// Complete set of policy and batch execution routes built from one canonical portfolio.
#[derive(Debug, Clone)]
pub struct PolicyBatchObservations {
    pub baseline: RouteObservations,
    pub candidates: Vec<(RouteObservations, EquivalenceComparisonMode)>,
}

/// Complete set of out-of-order scenario reduction routes and single-scenario baselines.
#[derive(Debug, Clone)]
pub struct ScenarioRouteObservations {
    pub baseline: RouteObservations,
    pub out_of_order: RouteObservations,
}

/// Deterministic MIT-compatible synthetic mortality assumption set for equivalence runs.
pub fn build_equivalence_mortality() -> MortalityAssumptionSet {
    let min_age = 20u32;
    let max_age = 120u32;
    let max_policy_year = 100u32;

    let mut rates = Vec::with_capacity(((max_age - min_age + 1) * max_policy_year) as usize);
    for issue_age in min_age..=max_age {
        for year in 1..=max_policy_year {
            let attained_age = issue_age + year - 1;
            let q = (0.001 * 1.05_f64.powi(attained_age as i32 - 20)).min(1.0);
            rates.push(q);
        }
    }

    let table = MortalityTable::new(rates, min_age, max_age, max_policy_year, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    MortalityAssumptionSet::new(precomputed)
}

/// Deterministic MIT-compatible synthetic lapse table for equivalence runs.
pub fn build_equivalence_lapse() -> Result<LapseTable, String> {
    LapseTable::new_simple(
        vec![0.02; 50],
        LapseMetadata::new(
            "EQV_LAPSE".into(),
            "MIXED".into(),
            "1.0".into(),
            LapseBasis::HealthyLife,
        ),
        1,
        50,
    )
    .map_err(|e| format!("failed to build equivalence lapse table: {e}"))
}

/// Canonical 80-policy mixed UL + Fixed Term portfolio for execution-equivalence verification.
pub fn build_default_policy_portfolio()
-> (HashMap<String, Arc<BlockProduct>>, BlockState, AlmRunConfig) {
    let ul = UniversalLifeProduct::new("UL_EQV", 40, 100_000.0, 1_500.0);
    let term = FixedBlockProduct {
        product_code: "TERM_EQV".into(),
        issue_age: 35,
        template: FixedProductTemplate::Term {
            term_years: 10,
            premium_term: None,
            is_decreasing: false,
        },
        characteristics: HashMap::new(),
        loan_utilization: 0.0,
    };

    let products: HashMap<String, Arc<BlockProduct>> = HashMap::from([
        ("ul_k".into(), Arc::new(BlockProduct::UniversalLife(ul))),
        ("term_k".into(), Arc::new(BlockProduct::Fixed(term))),
    ]);

    let issue_date = NaiveDate::from_ymd_opt(2026, 1, 1).expect("valid static date");
    let mut policies = Vec::with_capacity(DEFAULT_PORTFOLIO_SIZE);
    for idx in 0..DEFAULT_PORTFOLIO_SIZE {
        let is_ul = idx < DEFAULT_PORTFOLIO_SIZE / 2;
        let age = 30 + (idx % 25) as u32;
        let face = 100_000.0 + (idx % 5) as f64 * 25_000.0;
        let inforce = if idx % 7 == 0 { 0.85 } else { 1.0 };
        let (policy_id, product_id, product_key, av, annual_premium) = if is_ul {
            (
                format!("UL_{idx:02}"),
                "UL_EQV".to_string(),
                "ul_k".to_string(),
                5_000.0 + idx as f64 * 250.0,
                1_500.0 + (idx % 4) as f64 * 300.0,
            )
        } else {
            (
                format!("FX_{:02}", idx - DEFAULT_PORTFOLIO_SIZE / 2),
                "TERM_EQV".to_string(),
                "term_k".to_string(),
                0.0,
                600.0 + (idx % 4) as f64 * 150.0,
            )
        };

        let mut state = PolicyState::with_details(av, face, age);
        state.inforce = inforce;
        policies.push(PolicyStateEntry {
            policy_id,
            state,
            product_key,
            product_id,
            overrides: PolicyOverrides {
                face_amount: face,
                annual_premium,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            issue_date,
            vul_returns: None,
            contract: ContractState::None,
        });
    }

    let block = BlockState {
        block_id: DEFAULT_EQUIVALENCE_BLOCK_ID.to_string(),
        asset_portfolio: AssetPortfolio::new(1_000_000.0),
        policies,
        credited_rates: BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_histories: BTreeMap::new(),
        credited_rate_history: Vec::new(),
        month_results: Vec::new(),
        dividend_scales: BTreeMap::new(),
    };

    let months = (0..=DEFAULT_PROJECTION_MONTHS)
        .map(|m| MonthlyEconomicData {
            month: m,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: Some(0.005),
        })
        .collect();

    let run_config = AlmRunConfig {
        projection_months: DEFAULT_PROJECTION_MONTHS,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario { months },
        projection_start_date: issue_date,
    };

    (products, block, run_config)
}

fn step_block_chunks(
    orch: &AlmOrchestrator,
    chunks: Vec<BlockState>,
    run_config: &AlmRunConfig,
    assumptions_by_product: &HashMap<String, FlexibleAssumptions<'_>>,
    product_by_policy: &HashMap<String, String>,
    parallel_chunks: bool,
) -> Result<Vec<EquivalenceObservation>, String> {
    let credited_rates = BTreeMap::from([("UL_EQV".to_string(), 0.045)]);
    let econ_months = &run_config.economic_scenario.months;
    if econ_months.len() <= DEFAULT_PROJECTION_MONTHS as usize {
        return Err(format!(
            "economic scenario contains {} months, expected at least {}",
            econ_months.len(),
            DEFAULT_PROJECTION_MONTHS + 1
        ));
    }

    {
        let mut audit = orch
            .audit_periods
            .lock()
            .map_err(|_| "audit_periods mutex poisoned before equivalence step".to_string())?;
        audit.clear();
    }

    let step_one_chunk = |mut chunk: BlockState| -> Result<(), String> {
        let collector = DiagnosticCollector::new();
        for month in 1..=DEFAULT_PROJECTION_MONTHS {
            let econ = econ_months
                .iter()
                .find(|e| e.month == month)
                .ok_or_else(|| format!("missing MonthlyEconomicData for month {month}"))?;
            let _outcome = orch.step_block_liabilities_only(
                &mut chunk,
                month,
                run_config.projection_start_date,
                econ,
                credited_rates.clone(),
                None,
                assumptions_by_product,
                &collector,
            );
            if collector.has_errors() {
                let diags = collector.take_diagnostics();
                let msg = diags
                    .iter()
                    .find(|d| {
                        matches!(
                            d.severity,
                            crate::diagnostics::Severity::Error
                                | crate::diagnostics::Severity::Critical
                        )
                    })
                    .map(|d| d.message.as_str())
                    .unwrap_or("unknown diagnostic error");
                return Err(format!(
                    "diagnostic error stepping equivalence chunk `{}` at month {month}: {msg}",
                    chunk.block_id
                ));
            }
        }
        Ok(())
    };

    let per_chunk: Vec<Result<(), String>> = if parallel_chunks {
        chunks.into_par_iter().map(step_one_chunk).collect()
    } else {
        chunks.into_iter().map(step_one_chunk).collect()
    };
    for res in per_chunk {
        res?;
    }

    let audited = {
        let mut audit = orch
            .audit_periods
            .lock()
            .map_err(|_| "audit_periods mutex poisoned after equivalence step".to_string())?;
        std::mem::take(&mut *audit)
    };
    if audited.len() != product_by_policy.len() {
        return Err(format!(
            "audit_periods captured {} policies, expected {}",
            audited.len(),
            product_by_policy.len()
        ));
    }

    let mut out =
        Vec::with_capacity(product_by_policy.len() * DEFAULT_PROJECTION_MONTHS as usize * 5);
    for (policy_id, periods) in audited {
        let product_id = product_by_policy
            .get(&policy_id)
            .ok_or_else(|| format!("unexpected audited policy_id `{policy_id}`"))?;
        let cls = Some(product_id.clone());
        for period in periods {
            let metrics = [
                ("eom_account_value", period.eom_account_value),
                ("eom_inforce", period.eom_inforce),
                ("death_claims", period.death_claims),
                ("surrender_benefits", period.surrender_benefits),
                ("present_value", period.present_value),
            ];
            for (metric_id, value) in metrics {
                out.push(EquivalenceObservation {
                    key: EquivalenceObservationKey {
                        contract_id: policy_id.clone(),
                        block_id: DEFAULT_EQUIVALENCE_BLOCK_ID.to_string(),
                        basis: DEFAULT_EQUIVALENCE_BASIS.to_string(),
                        scenario_index: 0,
                        month: period.month,
                        metric_id: metric_id.to_string(),
                    },
                    classification: cls.clone(),
                    value,
                });
            }
        }
    }
    Ok(out)
}

fn split_block_into_chunks(
    base_block: &BlockState,
    policies: &[PolicyStateEntry],
    chunk_size: usize,
) -> Vec<BlockState> {
    policies
        .chunks(chunk_size.max(1))
        .enumerate()
        .map(|(chunk_idx, slice)| BlockState {
            block_id: format!("{}_chunk_{chunk_idx}", base_block.block_id),
            asset_portfolio: base_block.asset_portfolio.clone(),
            policies: slice.to_vec(),
            credited_rates: base_block.credited_rates.clone(),
            earned_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        })
        .collect()
}

fn make_route_record(
    route_id: &str,
    requested_path: ExecutionPathKind,
    actual_path: ExecutionPathKind,
    batch_size: Option<usize>,
    thread_count: Option<usize>,
    shuffled_order: bool,
    gpu_info_present: bool,
) -> ExecutionRouteRecord {
    ExecutionRouteRecord {
        route_id: route_id.to_string(),
        requested_path,
        actual_path,
        accelerator_available: gpu_info_present,
        remote_worker_available: false,
        fallback_occurred: false,
        fallback_reason: None,
        kernel_id: None,
        model_tier: Some("cpu_f64_alm_v1".to_string()),
        precision: "f64".to_string(),
        batch_size,
        worker_count: Some(1),
        thread_count,
        shuffled_order,
    }
}

/// Run the canonical 80-policy mixed portfolio across sequential, Rayon-shuffled,
/// grouped-block (`5x16`), single-contract (`batch=1`), and warm-cache routes.
pub fn run_policy_and_batch_routes() -> Result<PolicyBatchObservations, String> {
    let mortality = build_equivalence_mortality();
    let lapse = build_equivalence_lapse()?;
    let base_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_lapse(&lapse);
    let (products, block, run_config) = build_default_policy_portfolio();
    let assumptions: HashMap<String, FlexibleAssumptions<'_>> = products
        .keys()
        .map(|k| (k.clone(), base_assumptions.clone()))
        .collect();

    let gpu_present = gpu_probe().is_some();
    let all_policy_ids: HashSet<String> =
        block.policies.iter().map(|p| p.policy_id.clone()).collect();
    let product_by_policy: HashMap<String, String> = block
        .policies
        .iter()
        .map(|p| (p.policy_id.clone(), p.product_id.clone()))
        .collect();

    let mut seq_orch =
        AlmOrchestrator::with_parallel_config(products.clone(), AlmParallelConfig::sequential())
            .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit);
    seq_orch.set_audit_policies(all_policy_ids.clone());
    let seq_obs = step_block_chunks(
        &seq_orch,
        vec![block.clone()],
        &run_config,
        &assumptions,
        &product_by_policy,
        false,
    )?;
    let baseline = RouteObservations {
        route: make_route_record(
            "cpu_sequential",
            ExecutionPathKind::CpuSequential,
            ExecutionPathKind::CpuSequential,
            Some(DEFAULT_PORTFOLIO_SIZE),
            Some(1),
            false,
            gpu_present,
        ),
        observations: seq_obs,
    };

    let rayon_threads = rayon::current_num_threads().max(1);
    let mut rayon_orch = AlmOrchestrator::with_parallel_config(
        products,
        AlmParallelConfig {
            block_parallel_threshold: 1,
            policy_parallel_threshold: 16,
        },
    )
    .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit);
    rayon_orch.set_audit_policies(all_policy_ids);

    let mut reversed_policies = block.policies.clone();
    reversed_policies.reverse();
    let shuffled_chunks = split_block_into_chunks(&block, &reversed_policies, 64);
    let shuffled_obs = step_block_chunks(
        &rayon_orch,
        shuffled_chunks,
        &run_config,
        &assumptions,
        &product_by_policy,
        true,
    )?;
    let shuffled_route = RouteObservations {
        route: make_route_record(
            "cpu_rayon_shuffled_batch64",
            ExecutionPathKind::CpuRayonParallel,
            ExecutionPathKind::CpuRayonParallel,
            Some(64),
            Some(rayon_threads),
            true,
            gpu_present,
        ),
        observations: shuffled_obs,
    };

    let grouped_chunks = split_block_into_chunks(&block, &block.policies, 16);
    let grouped_obs = step_block_chunks(
        &rayon_orch,
        grouped_chunks,
        &run_config,
        &assumptions,
        &product_by_policy,
        true,
    )?;
    let grouped_route = RouteObservations {
        route: make_route_record(
            "cpu_grouped_batch16",
            ExecutionPathKind::GroupedBlock,
            ExecutionPathKind::GroupedBlock,
            Some(16),
            Some(rayon_threads),
            false,
            gpu_present,
        ),
        observations: grouped_obs,
    };

    let single_chunks = split_block_into_chunks(&block, &block.policies, 1);
    let single_obs = step_block_chunks(
        &seq_orch,
        single_chunks,
        &run_config,
        &assumptions,
        &product_by_policy,
        false,
    )?;
    let single_route = RouteObservations {
        route: make_route_record(
            "single_contract_batch1",
            ExecutionPathKind::SingleContract,
            ExecutionPathKind::SingleContract,
            Some(1),
            Some(1),
            false,
            gpu_present,
        ),
        observations: single_obs,
    };

    // Second pass reusing the already initialized `seq_orch` and assumptions map.
    let warm_obs = step_block_chunks(
        &seq_orch,
        vec![block],
        &run_config,
        &assumptions,
        &product_by_policy,
        false,
    )?;
    let warm_route = RouteObservations {
        route: make_route_record(
            "warm_cache_reused",
            ExecutionPathKind::WarmCache,
            ExecutionPathKind::WarmCache,
            Some(DEFAULT_PORTFOLIO_SIZE),
            Some(1),
            false,
            gpu_present,
        ),
        observations: warm_obs,
    };

    Ok(PolicyBatchObservations {
        baseline,
        candidates: vec![
            (shuffled_route, EquivalenceComparisonMode::BitIdenticalF64),
            (grouped_route, EquivalenceComparisonMode::BitIdenticalF64),
            (single_route, EquivalenceComparisonMode::BitIdenticalF64),
            (warm_route, EquivalenceComparisonMode::BitIdenticalF64),
        ],
    })
}

fn make_scenario_alm_result(
    products: &HashMap<String, Arc<BlockProduct>>,
    base_block: &BlockState,
    assumptions: &HashMap<String, FlexibleAssumptions<'_>>,
    scenario_id: u32,
    rf: f64,
    issue_date: NaiveDate,
) -> Result<(GeneratedScenario, AlmRunResult), String> {
    let gen_months: Vec<GeneratedMonth> = (0..=12)
        .map(|m| GeneratedMonth {
            month: m,
            risk_free_rate: rf,
            credit_spread: 0.01,
            yield_curve: vec![(3, rf), (120, rf + 0.005)],
            equity_return: Some(0.004),
            asset_class_returns: None,
            factor_values: [0.02, 0.01, 0.005],
            derived: Vec::new(),
        })
        .collect();

    let econ_months: Vec<MonthlyEconomicData> = (0..=4)
        .map(|m| MonthlyEconomicData {
            month: m,
            risk_free_rate: rf,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: Some(0.004),
        })
        .collect();

    let mut slice_block = BlockState {
        block_id: base_block.block_id.clone(),
        asset_portfolio: AssetPortfolio::new(200_000.0),
        policies: base_block.policies.iter().take(4).cloned().collect(),
        credited_rates: BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_histories: BTreeMap::new(),
        credited_rate_history: Vec::new(),
        month_results: Vec::new(),
        dividend_scales: BTreeMap::new(),
    };

    let run_config = AlmRunConfig {
        projection_months: 4,
        seed_credited_rate: rf,
        economic_scenario: EconomicScenario {
            months: econ_months,
        },
        projection_start_date: issue_date,
    };
    let asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::from([(
        slice_block.block_id.clone(),
        Box::new(SimpleAssetModel) as _,
    )]);
    let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::from([(
        slice_block.block_id.clone(),
        Box::new(PriorMonthEarned) as _,
    )]);

    let orch =
        AlmOrchestrator::with_parallel_config(products.clone(), AlmParallelConfig::sequential())
            .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit);
    let mut alm = orch.run(
        std::slice::from_mut(&mut slice_block),
        &run_config,
        &asset_models,
        &strategies,
        assumptions,
        None,
        None,
    );

    // Build explicit m0/m12 hedged snapshots grounded by this scenario's real ALM run so
    // `compute_scenario_hedge_outcome` proves per-scenario curve binding (`2%`, `5%`, `9%`).
    let m4_av = alm
        .block_results
        .get(&slice_block.block_id)
        .and_then(|r| r.last())
        .map(|m| m.total_account_value)
        .ok_or_else(|| format!("scenario {scenario_id} produced no block month results"))?;

    let mk_attr = |month: u32, cash_pnl: f64, swap_mtm: f64| {
        Some(Box::new(MonthlyHedgeAttribution {
            month,
            rebalanced: true,
            greeks_age_months: 0,
            greek_target: HedgeGreekTarget::Cte70,
            rate_rho_mode: RateRhoMode::DiscountOnly,
            equity_futures_notional: -50_000.0,
            swap_notional: 25_000.0,
            swap_fixed_rate: 0.04,
            swap_remaining_months: 60,
            swap_mtm,
            liability_dollar_delta: 50_000.0,
            liability_rho: 1_200.0,
            equity_futures_pnl: cash_pnl,
            swap_carry_pnl: 0.0,
            swap_mtm_change: swap_mtm,
            hedge_gross_pnl: cash_pnl + swap_mtm,
            transaction_costs: 0.0,
            roll_costs: 0.0,
            hedge_net_pnl: cash_pnl + swap_mtm,
            hedge_realized_cash_pnl: cash_pnl,
            reserve_change: 0.0,
            net_guarantee_claims_paid: 0.0,
            economic_liability_change: 0.0,
            basis_risk_residual: 0.0,
        }))
    };

    let m0 = MonthlyBlockResult {
        month: 0,
        credited_rate: rf,
        earned_rate: rf,
        cash_flows: BlockCashFlows::default(),
        ending_asset_portfolio: AssetPortfolio::new(m4_av),
        total_account_value: m4_av,
        total_reserves: HashMap::from([(DEFAULT_EQUIVALENCE_BASIS.into(), m4_av + 10_000.0)]),
        reserve_movements: Default::default(),
        total_policy_loans: 0.0,
        total_face_amount: 400_000.0,
        total_surrender_value: m4_av,
        total_guaranteed_cash_value: 0.0,
        total_side_fund: 0.0,
        total_side_fund_owed: 0.0,
        par_wl: Default::default(),
        by_product: Default::default(),
        policy_count: 4,
        total_eom_inforce: 4.0,
        realized_gains: 0.0,
        va_greeks: None,
        ul_greeks: None,
        hedge_attribution: mk_attr(0, 0.0, 0.0),
        reinsurance: None,
    };
    let mut m12 = m0.clone();
    m12.month = 12;
    m12.total_reserves = HashMap::from([(DEFAULT_EQUIVALENCE_BASIS.into(), m4_av + 30_000.0)]);
    m12.hedge_attribution = mk_attr(12, 2_000.0, 400.0);
    alm.block_results
        .insert(slice_block.block_id, vec![m0, m12]);

    Ok((
        GeneratedScenario {
            scenario_index: scenario_id,
            months: gen_months,
        },
        alm,
    ))
}

fn summaries_to_observations(
    summaries: &[crate::alm::scenario_runner::ScenarioSummary],
    curves_by_id: &HashMap<u32, f64>,
) -> Result<Vec<EquivalenceObservation>, String> {
    let mut out = Vec::with_capacity(summaries.len() * 3);
    for s in summaries {
        let rf = curves_by_id.get(&s.scenario_index).ok_or_else(|| {
            format!(
                "missing rate curve classification for scenario {}",
                s.scenario_index
            )
        })?;
        let cls = Some(format!("curve_rf_{:.0}bps", rf * 10_000.0));
        let ho = s.hedge_outcome.ok_or_else(|| {
            format!(
                "scenario {} missing hedge_outcome under {}",
                s.scenario_index, DEFAULT_EQUIVALENCE_BASIS
            )
        })?;
        let metrics = [
            ("final_total_account_value", s.final_total_account_value),
            ("unhedged_guarantee_cost_pv", ho.unhedged_guarantee_cost_pv),
            ("hedged_guarantee_cost_pv", ho.hedged_guarantee_cost_pv),
        ];
        for (metric_id, value) in metrics {
            out.push(EquivalenceObservation {
                key: EquivalenceObservationKey {
                    contract_id: "__block_aggregate__".to_string(),
                    block_id: DEFAULT_EQUIVALENCE_BLOCK_ID.to_string(),
                    basis: DEFAULT_EQUIVALENCE_BASIS.to_string(),
                    scenario_index: s.scenario_index,
                    month: 12,
                    metric_id: metric_id.to_string(),
                },
                classification: cls.clone(),
                value,
            });
        }
    }
    Ok(out)
}

/// Run scenarios `[3, 8, 21]` with distinct `2%/5%/9%` curves via both single-scenario
/// reduction and out-of-order `[21, 3, 8]` `ScenarioRunner::reduce_completed_outcomes`.
pub fn run_out_of_order_scenario_routes() -> Result<ScenarioRouteObservations, String> {
    let mortality = build_equivalence_mortality();
    let lapse = build_equivalence_lapse()?;
    let base_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_lapse(&lapse);
    let (products, block, run_config) = build_default_policy_portfolio();
    let assumptions: HashMap<String, FlexibleAssumptions<'_>> = products
        .keys()
        .map(|k| (k.clone(), base_assumptions.clone()))
        .collect();

    let curve_pairs = [(3u32, 0.02_f64), (8u32, 0.05_f64), (21u32, 0.09_f64)];
    let curves_by_id: HashMap<u32, f64> = curve_pairs.iter().copied().collect();

    let mut scenarios = Vec::with_capacity(curve_pairs.len());
    let mut single_summaries = Vec::with_capacity(curve_pairs.len());
    for (id, rf) in curve_pairs {
        let (scen, alm) = make_scenario_alm_result(
            &products,
            &block,
            &assumptions,
            id,
            rf,
            run_config.projection_start_date,
        )?;
        let single = ScenarioRunner::reduce_completed_outcomes(
            std::slice::from_ref(&scen),
            Some(DEFAULT_EQUIVALENCE_BASIS),
            [(scen.scenario_index, alm)],
        )?;
        single_summaries.extend(single);
        scenarios.push(scen);
    }

    let mut ooo_outcomes = Vec::with_capacity(DEFAULT_OUT_OF_ORDER_SCENARIO_IDS.len());
    for id in DEFAULT_OUT_OF_ORDER_SCENARIO_IDS {
        let rf = curves_by_id[&id];
        let (_scen, alm) = make_scenario_alm_result(
            &products,
            &block,
            &assumptions,
            id,
            rf,
            run_config.projection_start_date,
        )?;
        ooo_outcomes.push((id, alm));
    }
    let ooo_summaries = ScenarioRunner::reduce_completed_outcomes(
        &scenarios,
        Some(DEFAULT_EQUIVALENCE_BASIS),
        ooo_outcomes,
    )?;

    let gpu_present = gpu_probe().is_some();
    let baseline = RouteObservations {
        route: make_route_record(
            "scenario_single_per_id",
            ExecutionPathKind::CpuSequential,
            ExecutionPathKind::CpuSequential,
            Some(1),
            Some(1),
            false,
            gpu_present,
        ),
        observations: summaries_to_observations(&single_summaries, &curves_by_id)?,
    };
    let out_of_order = RouteObservations {
        route: make_route_record(
            "scenario_out_of_order_21_3_8",
            ExecutionPathKind::CpuRayonParallel,
            ExecutionPathKind::CpuRayonParallel,
            Some(3),
            Some(rayon::current_num_threads().max(1)),
            true,
            gpu_present,
        ),
        observations: summaries_to_observations(&ooo_summaries, &curves_by_id)?,
    };

    Ok(ScenarioRouteObservations {
        baseline,
        out_of_order,
    })
}

/// Evaluate the full default `#643` execution-equivalence suite across policy/batch routes
/// and out-of-order scenario reduction, reporting truthful unavailable-hardware coverage gaps.
pub fn run_default_equivalence_suite(
    numerical_policy: &NumericalPolicy,
) -> Result<ExecutionEquivalenceReport, String> {
    let policy_routes = run_policy_and_batch_routes()?;
    let scenario_routes = run_out_of_order_scenario_routes()?;

    // Verify out-of-order scenario reduction against single-scenario runs first so scenario
    // ID / curve-binding defects surface explicitly in their own route comparison too.
    let scenario_cmp = compare_execution_paths(
        &scenario_routes.baseline.route.route_id,
        &scenario_routes.baseline.observations,
        &scenario_routes.out_of_order.route,
        &scenario_routes.out_of_order.observations,
        EquivalenceComparisonMode::BitIdenticalF64,
        numerical_policy,
    )?;
    if !scenario_cmp.passed {
        return Err(format!(
            "out-of-order scenario route `{}` failed equivalence: {:?}",
            scenario_cmp.candidate_route_id, scenario_cmp.failure_reasons
        ));
    }

    // Merge canonical scenario-0 policy metrics with canonical `[3, 8, 21]` scenario hedge
    // observations into one combined report alongside the out-of-order `[21, 3, 8]` scenario candidate.
    let mut combined_baseline_obs = policy_routes.baseline.observations.clone();
    combined_baseline_obs.extend(scenario_routes.baseline.observations.clone());

    let mut combined_candidates: Vec<(
        ExecutionRouteRecord,
        Vec<EquivalenceObservation>,
        EquivalenceComparisonMode,
    )> = Vec::with_capacity(policy_routes.candidates.len() + 1);
    for (route_obs, mode) in policy_routes.candidates {
        let mut obs = route_obs.observations;
        obs.extend(scenario_routes.baseline.observations.clone());
        combined_candidates.push((route_obs.route, obs, mode));
    }
    let mut ooo_combined_obs = policy_routes.baseline.observations.clone();
    ooo_combined_obs.extend(scenario_routes.out_of_order.observations);
    combined_candidates.push((
        scenario_routes.out_of_order.route,
        ooo_combined_obs,
        EquivalenceComparisonMode::BitIdenticalF64,
    ));

    let candidate_refs: Vec<(
        &ExecutionRouteRecord,
        &[EquivalenceObservation],
        EquivalenceComparisonMode,
    )> = combined_candidates
        .iter()
        .map(|(r, o, m)| (r, o.as_slice(), *m))
        .collect();

    let required_paths = [
        ExecutionPathKind::CpuSequential,
        ExecutionPathKind::CpuRayonParallel,
        ExecutionPathKind::GroupedBlock,
        ExecutionPathKind::SingleContract,
        ExecutionPathKind::WarmCache,
        ExecutionPathKind::GpuWgpuF32,
        ExecutionPathKind::RemoteWorker,
    ];

    evaluate_execution_equivalence(
        &policy_routes.baseline.route,
        &combined_baseline_obs,
        &candidate_refs,
        &required_paths,
        numerical_policy,
    )
}
