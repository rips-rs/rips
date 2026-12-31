//! Allocation test verifying `InlineInvariants` streaming `reserve_coverage`
//! eliminates per-policy-month heap churn relative to `FullAudit` (`#797b`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use actuarial_math::common::ReconciliationMode;
use chrono::NaiveDate;
use flexible_engine::{
    FlexibleAssumptions, InnerLoopConfig, InnerLoopFrequency, InnerLoopValuation, PolicyOverrides,
    PolicyState, UniversalLifeProduct,
};
use insurance_core::alm::asset_model::SimpleAssetModel;
use insurance_core::alm::credited_rate::PriorMonthEarned;
use insurance_core::alm::types::{
    AlmRunConfig, AssetPortfolio, BlockState, ContractState, EconomicScenario, MonthlyEconomicData,
    PolicyStateEntry,
};
use insurance_core::alm::{
    AlmOrchestrator, AlmParallelConfig, AssetModel, BlockProduct, CreditedRateStrategy,
};
use insurance_core::equivalence_runner::build_equivalence_mortality;

struct ThreadCountingAlloc;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: ThreadCountingAlloc = ThreadCountingAlloc;

// SAFETY: Delegates directly to `std::alloc::System`.
unsafe impl GlobalAlloc for ThreadCountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.get() {
            ALLOCS.set(ALLOCS.get() + 1);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING.get() {
            ALLOCS.set(ALLOCS.get() + 1);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

fn run_block(n: usize, mode: ReconciliationMode) -> (usize, insurance_core::alm::AlmRunResult) {
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mort = build_equivalence_mortality();
    let assump = FlexibleAssumptions::new(&mort, 0.04).with_max_months(24);
    let ul = UniversalLifeProduct::new("UL_A", 40, 100_000.0, 1_200.0);
    let policies: Vec<PolicyStateEntry> = (0..n)
        .map(|i| PolicyStateEntry {
            policy_id: format!("P{i:04}"),
            product_id: "UL_A".into(),
            product_key: "ul_k".into(),
            issue_date: start,
            state: PolicyState::with_details(10_000.0, 100_000.0, 40),
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 1_200.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract: ContractState::None,
        })
        .collect();
    let mut block = BlockState {
        block_id: "BLK_A".into(),
        policies,
        asset_portfolio: AssetPortfolio::new(100_000.0),
        credited_rates: BTreeMap::new(),
        credited_rate_histories: BTreeMap::new(),
        credited_rate_history: Vec::new(),
        earned_rate_history: Vec::new(),
        month_results: Vec::new(),
        dividend_scales: BTreeMap::new(),
    };
    let bases = ["statutory", "best_estimate", "guaranteed_gpv"];
    let valuations = bases
        .iter()
        .map(|&name| InnerLoopValuation {
            basis_name: name.into(),
            assumptions: assump.clone(),
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        })
        .collect();
    let il_map = HashMap::from([(
        "ul_k".into(),
        InnerLoopConfig {
            frequency: InnerLoopFrequency::Annual,
            valuations,
            stochastic: None,
        },
    )]);
    let assump_map = HashMap::from([("ul_k".into(), assump)]);
    let months = 6u32;
    let cfg = AlmRunConfig {
        projection_months: months,
        projection_start_date: start,
        economic_scenario: EconomicScenario {
            months: (0..=months)
                .map(|month| MonthlyEconomicData {
                    month,
                    risk_free_rate: 0.04,
                    credit_spread: 0.01,
                    yield_curve: None,
                    factor_values: None,
                    derived: Vec::new(),
                    equity_return: Some(0.0),
                })
                .collect(),
        },
        seed_credited_rate: 0.04,
    };
    let assets: HashMap<String, Box<dyn AssetModel>> =
        HashMap::from([("BLK_A".into(), Box::new(SimpleAssetModel) as _)]);
    let strats: HashMap<String, Box<dyn CreditedRateStrategy>> =
        HashMap::from([("BLK_A".into(), Box::new(PriorMonthEarned) as _)]);
    let orch = AlmOrchestrator::with_parallel_config(
        HashMap::from([("ul_k".into(), Arc::new(BlockProduct::UniversalLife(ul)))]),
        AlmParallelConfig::sequential(),
    )
    .with_reconciliation_mode(mode);

    ALLOCS.set(0);
    COUNTING.set(true);
    let res = orch.run(
        std::slice::from_mut(&mut block),
        &cfg,
        &assets,
        &strats,
        &assump_map,
        Some(&il_map),
        None,
    );
    COUNTING.set(false);
    (ALLOCS.get(), res)
}

#[test]
fn inline_reserve_coverage_eliminates_per_policy_heap_churn() {
    let (il_64, r_il_64) = run_block(64, ReconciliationMode::InlineInvariants);
    let (fa_64, r_fa_64) = run_block(64, ReconciliationMode::FullAudit);
    let (il_256, r_il_256) = run_block(256, ReconciliationMode::InlineInvariants);
    let (fa_256, r_fa_256) = run_block(256, ReconciliationMode::FullAudit);

    for (ra, rb) in [(&r_il_64, &r_fa_64), (&r_il_256, &r_fa_256)] {
        let va = ra.reserve_coverage_verification.as_ref().unwrap();
        let vb = rb.reserve_coverage_verification.as_ref().unwrap();
        assert!(va.all_passed() && vb.all_passed());
        assert_eq!(
            (
                va.expected_units_checked,
                va.produced_observations_checked,
                va.block_bridges_checked,
                &va.basis_scopes
            ),
            (
                vb.expected_units_checked,
                vb.produced_observations_checked,
                vb.block_bridges_checked,
                &vb.basis_scopes
            )
        );
    }
    assert!(
        il_256 < fa_256,
        "expected inline ({il_256}) < full audit ({fa_256})"
    );
    let months = 7.0;
    let il_slope = (il_256.saturating_sub(il_64)) as f64 / (192.0 * months);
    let fa_slope = (fa_256.saturating_sub(fa_64)) as f64 / (192.0 * months);
    let saved = fa_slope - il_slope;
    assert!(
        saved >= 15.0,
        "expected >=15 allocs saved per policy-month on 3 bases (inline={il_slope:.2}, full={fa_slope:.2}, saved={saved:.2})"
    );
}
