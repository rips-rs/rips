//! Scenario-generation throughput benchmark (goes-verification PR-3).
//!
//! Measures `ScenarioGenerator::generate()` throughput using the **verified NAIC
//! GOES** Treasury parameters (`goes_verify::GOES_TREASURY`, mapped to RIPS CIR
//! units), at GOES-representative scales. This is the missing measurement for the
//! decoupling question: scenario generation is already done **once per run**
//! (the ALM block loop and inner-loop dispatch only *look up* pre-built scenarios
//! — see `docs/performance/scenario_generation_decoupling.md`), so the relevant
//! costs are (a) one-time generation wall-time and (b) the in-memory footprint of
//! the held `Vec<GeneratedScenario>`.
//!
//! Run: `cargo run --release -p rips-demo --bin scenario_gen_benchmark`

use std::time::Instant;

use actuarial_math::scenario::config::Measure;
use actuarial_math::scenario::goes_verify::GOES_TREASURY;
use actuarial_math::scenario::{CirFactorParams, ScenarioConfig, ScenarioGenerator};

/// 33 GOES output tenors (1mo, 3mo, 6mo, then 1–30y), in months.
fn goes_tenors() -> Vec<u32> {
    let mut t = vec![1u32, 3, 6];
    t.extend((1..=30).map(|y| y * 12));
    t
}

/// A `ScenarioConfig` parameterised by the verified GOES Treasury factors
/// (θ_ours = θ_goes / κ), GOES factor correlations, GOES tenor set.
fn goes_config(num_scenarios: u32, projection_months: u32) -> ScenarioConfig {
    let factors = std::array::from_fn(|i| {
        let f = GOES_TREASURY[i];
        CirFactorParams {
            kappa: f.kappa,
            theta: f.theta / f.kappa, // RIPS units (long-run mean θ/κ)
            sigma: f.sigma,
        }
    });
    ScenarioConfig {
        factors,
        // GOES Treasury factor correlation (factor 2–3 = 0.2, else 0).
        correlation: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.2], [0.0, 0.2, 1.0]],
        initial_factors: [0.03, 0.01, 0.005],
        equity: None,
        asset_classes: None,
        credit_spread: 0.0,
        projection_months,
        num_scenarios,
        seed: 20260331,
        tenors: goes_tenors(),
        floor: Default::default(),
        mean_reversion: None,
        curve_construction: Default::default(),
        credit: None,
        measure: Measure::RealWorld,
    }
}

/// Approximate in-memory size of a generated set (bytes): per month ~ the
/// `GeneratedMonth` fixed fields + the yield-curve Vec (tenors × 12 bytes).
fn approx_bytes(num_scenarios: u64, months: u64, tenors: u64) -> u64 {
    // fixed (rf, credit, equity Option, factor_values[3], asset Option) ≈ 80 B
    // + yield_curve Vec: 24 B header + tenors × 12 B (u32+f64 padded to 16) ≈ tenors*16
    let per_month = 80 + 24 + tenors * 16;
    num_scenarios * months * per_month
}

fn main() {
    let tenors = goes_tenors().len() as u64;
    println!("Scenario-generation throughput — NAIC GOES Treasury params (3-factor CIR)");
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    println!("available parallelism: {threads}");
    println!(
        "{:>9} {:>7} {:>10} {:>12} {:>14} {:>11}",
        "scenarios", "months", "wall (s)", "scen/sec", "ns/scen·month", "mem (approx)"
    );

    for &(n, m) in &[(1_000u32, 360u32), (10_000, 360), (10_000, 1200)] {
        // Build once (parameter validation + Cholesky), then time generate().
        let r#gen = ScenarioGenerator::new(goes_config(n, m)).expect("valid config");
        // Warm + best-of-3.
        let mut best = f64::INFINITY;
        let mut last_len = 0usize;
        for _ in 0..3 {
            let t0 = Instant::now();
            let scenarios = r#gen.generate();
            let secs = t0.elapsed().as_secs_f64();
            best = best.min(secs);
            last_len = scenarios.len();
            std::hint::black_box(&scenarios);
        }
        assert_eq!(last_len, n as usize);
        let scen_per_sec = n as f64 / best;
        let ns_per = best * 1e9 / (n as f64 * m as f64);
        let mem = approx_bytes(n as u64, m as u64, tenors);
        println!(
            "{:>9} {:>7} {:>10.3} {:>12.0} {:>14.1} {:>9.2} GB",
            n,
            m,
            best,
            scen_per_sec,
            ns_per,
            mem as f64 / 1e9
        );
    }

    println!(
        "\nNote: generation is once-per-run; the ALM/inner-loop only look scenarios up.\n\
         See docs/performance/scenario_generation_decoupling.md for the analysis."
    );
}
