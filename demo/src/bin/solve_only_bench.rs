//! Solve-Only Projection Micro-Benchmark
//!
//! Measures the per-iteration cost of the `SolveToMaturity` bisection objective
//! under two implementations:
//!
//!   A. Old path: `project_ul_with_overrides` (full projection, 600 periods Vec)
//!   B. New path: `project_ul_for_solve` (solve-only, single scratch period)
//!
//! Simulates 25 bisection iterations per policy (typical for $100K face, 25-year
//! horizon) and reports wall-clock per-iteration and total savings.
//!
//! Run with:
//!   cargo run -p rips-demo --release --bin solve_only_bench

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{
    charges::ExpenseCharges,
    engine::{FlexibleProductEngine, PolicyOverrides},
    engine_assumptions::FlexibleAssumptions,
    product::UniversalLifeProduct,
    types::PremiumStrategy,
};

use std::time::{Duration, Instant};

// ── Configuration ─────────────────────────────────────────────────────────────

/// Number of distinct "policies" (different face amounts / issue ages) to cycle
/// through. Prevents the CPU from caching the entire policy state.
const NUM_POLICIES: usize = 50;

/// Simulated bisection iterations per policy — matches the typical count from
/// bracket-doubling + bisection to half-penny precision on a $100K face product.
const BISECT_ITERS: usize = 25;

/// Best-of-N timing iterations to reduce run-to-run noise.
const TIMING_RUNS: usize = 5;

// ── Product and assumption setup ──────────────────────────────────────────────

fn flat_mortality_static() -> &'static MortalityAssumptionSet {
    let rates = vec![0.001_f64; 66 * 100];
    let table = MortalityTable::new(rates, 20, 85, 100, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    Box::leak(Box::new(MortalityAssumptionSet::new(precomputed)))
}

fn build_policies(
    mortality: &'static MortalityAssumptionSet,
) -> Vec<(UniversalLifeProduct, FlexibleAssumptions<'static>)> {
    (0..NUM_POLICIES)
        .map(|i| {
            let issue_age = 30 + (i % 30) as u32; // ages 30–59
            let face = 50_000.0 + (i as f64) * 5_000.0; // $50K–$295K
            let product = UniversalLifeProduct::new(format!("BENCH_{}", i), issue_age, face, 0.0)
                .with_corridor_factor(1.0)
                .with_expense_charges(
                    ExpenseCharges::new()
                        .with_per_policy(10.0)
                        .with_premium_load(0.05),
                )
                .with_maturity_age(121); // full lifetime horizon (1032 months for age 35)
            let assumptions = FlexibleAssumptions {
                premium_strategy: PremiumStrategy::Level,
                lapse_prevention: None,
                premium_suspension: None,
                ..FlexibleAssumptions::new(mortality, 0.04)
            };
            (product, assumptions)
        })
        .collect()
}

// ── Benchmark drivers ─────────────────────────────────────────────────────────

/// Old path: call `project_ul_with_overrides` 25 times per policy.
fn run_old_path(
    engine: &FlexibleProductEngine,
    policies: &[(UniversalLifeProduct, FlexibleAssumptions<'static>)],
    premiums: &[f64],
) -> f64 {
    let mut sink = 0.0_f64;
    for ((product, assumptions), trial_premiums) in
        policies.iter().zip(premiums.chunks(BISECT_ITERS))
    {
        for &p in trial_premiums {
            let overrides = PolicyOverrides {
                face_amount: product.face_amount,
                annual_premium: p,
                premium_mode: None,
                minimum_monthly_premium: None,
            };
            if let Ok(proj) =
                engine.project_ul_with_overrides(product, &overrides, assumptions, 0.0)
                && let Some(last) = proj.periods.last()
            {
                sink += last.surrender_value - last.death_benefit;
            }
        }
    }
    sink
}

/// New path: call `project_ul_for_solve` 25 times per policy.
fn run_new_path(
    engine: &FlexibleProductEngine,
    policies: &[(UniversalLifeProduct, FlexibleAssumptions<'static>)],
    premiums: &[f64],
) -> f64 {
    let mut sink = 0.0_f64;
    for ((product, assumptions), trial_premiums) in
        policies.iter().zip(premiums.chunks(BISECT_ITERS))
    {
        for &p in trial_premiums {
            let overrides = PolicyOverrides {
                face_amount: product.face_amount,
                annual_premium: p,
                premium_mode: None,
                minimum_monthly_premium: None,
            };
            if let Ok(state) = engine.project_ul_for_solve(product, &overrides, assumptions) {
                sink += state.surrender_value - state.death_benefit;
            }
        }
    }
    sink
}

// ── Timing helpers ────────────────────────────────────────────────────────────

fn best_of_n<F: Fn() -> f64>(label: &str, f: F) -> (Duration, f64) {
    // Warmup
    let _ = f();

    let mut best = Duration::from_secs(u64::MAX);
    let mut sink = 0.0;
    for _ in 0..TIMING_RUNS {
        let t0 = Instant::now();
        sink += f();
        let t = t0.elapsed();
        if t < best {
            best = t;
        }
    }
    let total_iters = NUM_POLICIES * BISECT_ITERS;
    let per_iter = best / total_iters as u32;
    println!(
        "  {:<55}  min of {}  total={:.3?}  per-iter={:.3?}  [sink={:.0}]",
        label, TIMING_RUNS, best, per_iter, sink
    );
    (best, sink)
}

// ── Main ──────────────────────────────────────────────────────────────────────

fn main() {
    println!("================================================================");
    println!("  RIPS — solve_only_bench: SolveToMaturity per-iteration cost");
    println!("================================================================");
    println!();
    println!(
        "  Policies: {}  ×  {} bisection iters  =  {} total trial projections",
        NUM_POLICIES,
        BISECT_ITERS,
        NUM_POLICIES * BISECT_ITERS
    );
    println!();

    let mortality = flat_mortality_static();
    let policies = build_policies(mortality);

    // Build a fixed set of trial premiums that sustain the policy for most of
    // its lifetime (bisection explores premiums near the endowment premium).
    // Using face/30 as a midpoint — enough to accumulate significant AV.
    // Cycle through 25 values per policy spanning the likely bracket.
    let premiums: Vec<f64> = policies
        .iter()
        .flat_map(|(product, _)| {
            let mid = product.face_amount / 30.0;
            (0..BISECT_ITERS).map(move |j| {
                // Span from 0.5× to 1.5× the midpoint, as a bisection would
                let t = j as f64 / (BISECT_ITERS - 1) as f64;
                mid * (0.5 + t)
            })
        })
        .collect();

    let engine = FlexibleProductEngine::new();

    let (old_best, _old_sink) = best_of_n(
        "A: project_ul_with_overrides (full, Vec<MonthlyPeriod>)",
        || run_old_path(&engine, &policies, &premiums),
    );

    let (new_best, _new_sink) = best_of_n(
        "B: project_ul_for_solve (solve-only, scratch period)",
        || run_new_path(&engine, &policies, &premiums),
    );

    // Re-run A for drift check.
    let (old_best2, _) = best_of_n("A': project_ul_with_overrides re-run", || {
        run_old_path(&engine, &policies, &premiums)
    });

    println!();
    println!("--- Results ---");

    let speedup_vs_a = old_best.as_secs_f64() / new_best.as_secs_f64();
    let speedup_vs_a2 = old_best2.as_secs_f64() / new_best.as_secs_f64();

    println!(
        "  B vs A:   speedup = {:.2}x  (old={:.3?}  new={:.3?})",
        speedup_vs_a, old_best, new_best
    );
    println!(
        "  B vs A':  speedup = {:.2}x  (old={:.3?}  new={:.3?})",
        speedup_vs_a2, old_best2, new_best
    );
    println!();

    // Extrapolate savings for a 10K-policy batch with 25 iters each.
    let batch_policies = 10_000_usize;
    let batch_iters = 25_usize;
    let total_batch_iters = batch_policies * batch_iters;
    let per_iter_old = old_best.as_secs_f64() / (NUM_POLICIES * BISECT_ITERS) as f64;
    let per_iter_new = new_best.as_secs_f64() / (NUM_POLICIES * BISECT_ITERS) as f64;
    let saved_per_iter = per_iter_old - per_iter_new;
    let total_saved = saved_per_iter * total_batch_iters as f64;

    println!(
        "--- Extrapolation: 10K-policy batch @ {} iters each ---",
        batch_iters
    );
    println!(
        "  Old wall time  (estimated): {:.2}s",
        per_iter_old * total_batch_iters as f64
    );
    println!(
        "  New wall time  (estimated): {:.2}s",
        per_iter_new * total_batch_iters as f64
    );
    println!(
        "  Wall-clock saving          : {:.2}s  ({:.2}x speedup)",
        total_saved, speedup_vs_a
    );
    println!();

    if speedup_vs_a >= 2.0 {
        println!("  PASS: speedup >= 2x target ({:.2}x)", speedup_vs_a);
    } else {
        println!(
            "  WARN: speedup {:.2}x is below the 2x target — review if slim path is paying for maintenance cost",
            speedup_vs_a
        );
    }
}
