//! Inner-loop PV discounting micro-benchmark.
//!
//! Regression gate for `project_inner_loop` — the reserve inner loop that
//! `ul_banded_benchmark` does not exercise (it runs with
//! `inner_loop_frequency: None`). Times 600-month flat-discount inner loops
//! and prints the summed reserve at full precision so A/B runs across a
//! change can be diffed numerically as well as timed.
//!
//! Baseline at introduction (M4-class, best-of-5): ~53 µs/policy before the
//! running-PV-factor rewrite, ~48 µs/policy after (#218).
//!
//! Run with:
//!   cargo run -p rips-demo --release --bin inner_loop_pv_bench

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{
    InnerLoopValuation, PolicyState, charges::ExpenseCharges, engine::FlexibleProductEngine,
    engine_assumptions::FlexibleAssumptions, product::UniversalLifeProduct,
};
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

const NUM_POLICIES: usize = 500;
const TIMING_RUNS: usize = 5;

fn flat_mortality_static() -> &'static MortalityAssumptionSet {
    let rates = vec![0.002_f64; 66 * 100];
    let table = MortalityTable::new(rates, 20, 85, 100, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    Box::leak(Box::new(MortalityAssumptionSet::new(precomputed)))
}

fn main() {
    let mortality = flat_mortality_static();
    let engine = FlexibleProductEngine::new();

    let policies: Vec<(UniversalLifeProduct, f64)> = (0..NUM_POLICIES)
        .map(|i| {
            let issue_age = 30 + (i % 25) as u32;
            let face = 100_000.0 + (i as f64) * 1_000.0;
            let annual_premium = 2_000.0 + (i as f64) * 10.0;
            let product =
                UniversalLifeProduct::new(format!("ILB_{i}"), issue_age, face, annual_premium)
                    .with_corridor_factor(1.0)
                    .with_expense_charges(
                        ExpenseCharges::new()
                            .with_per_policy(10.0)
                            .with_premium_load(0.05),
                    )
                    .with_maturity_age(121);
            (product, annual_premium)
        })
        .collect();

    let mut best = f64::INFINITY;
    let mut total_reserve = 0.0_f64;
    for _ in 0..TIMING_RUNS {
        let start = Instant::now();
        let mut sum = 0.0_f64;
        for (product, annual_premium) in &policies {
            let assumptions = FlexibleAssumptions::new(mortality, 0.04)
                .with_max_months(600)
                .with_discount_rate(0.035);
            let valuation = InnerLoopValuation {
                basis_name: "bench".to_string(),
                assumptions,
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            };
            let initial_state = PolicyState::from_ul_product(product, *annual_premium);
            let result = engine
                .project_inner_loop(
                    &initial_state,
                    product,
                    &valuation,
                    annual_premium / 12.0,
                    1,
                )
                .expect("inner loop failed");
            sum += result.reserve;
        }
        black_box(sum);
        let elapsed = start.elapsed().as_secs_f64();
        if elapsed < best {
            best = elapsed;
        }
        total_reserve = sum;
    }

    println!("policies: {NUM_POLICIES}, months: 600, best-of-{TIMING_RUNS}");
    println!(
        "best wall: {:.4} s  ({:.1} us/policy)",
        best,
        best * 1e6 / NUM_POLICIES as f64
    );
    println!("sum of reserves (full precision): {total_reserve:.10e}");
}
