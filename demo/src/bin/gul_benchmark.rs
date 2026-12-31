//! GUL Benchmark — secondary-guarantee Universal Life hot path.
//!
//! Covers the no-lapse-guarantee mini-cycle (premium funding test +
//! accumulated value tracking) on `data/products/gul_lifetime.toml`.
//! Pre-existing perf gates (`policy_id_clone_bench`, `ul_banded_benchmark`)
//! exercise standard UL paths only — neither touches NLG. This benchmark
//! catches regressions on:
//!
//!   - `EvaluateNoLapseGuarantee` cycle step
//!   - Premium-funding accumulator with interest
//!   - NLG-active branch in `ApplyLapse` (zero-rate override)
//!   - Negative-AV-suppress logic when NLG is active
//!
//! Mirrors the structure of `ul_banded_benchmark` — best-of-5 sequential
//! and parallel runs against 10K policies × 50 years. The GUL product's
//! `target_premium` is sized to keep NLG funded so the test path actually
//! exercises the active branches.
//!
//! Run with:
//!   cargo run -p rips-demo --release --bin gul_benchmark

use actuarial_math::common::RateTableRegistry;
use flexible_engine::FlexibleProductEngine;
use flexible_engine::assumption_bundle::build_mortality_from_bundle;
use flexible_engine::batch::{BatchConfig, BatchPolicy, run_batch};
use flexible_engine::product_config::{PolicyInputs, ProductConfigFile};
use flexible_engine::valuation_assumptions::ValuationAssumptionRegistry;

use rips_demo::contracts::{Contract, load_contracts};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const ITERATIONS: usize = 5;

fn run_once(
    policies: &[BatchPolicy],
    config: &BatchConfig,
    engine: &FlexibleProductEngine,
    product_config: &ProductConfigFile,
    registry: &RateTableRegistry,
    assumption_registry: &ValuationAssumptionRegistry,
) -> Duration {
    let now = Instant::now();
    let (_results, _summary) = run_batch(
        policies,
        config,
        engine,
        product_config,
        registry,
        Some(assumption_registry),
    )
    .expect("GUL batch illustration failed");
    now.elapsed()
}

fn best_of_n(
    label: &str,
    policies: &[BatchPolicy],
    config: &BatchConfig,
    engine: &FlexibleProductEngine,
    product_config: &ProductConfigFile,
    registry: &RateTableRegistry,
    assumption_registry: &ValuationAssumptionRegistry,
) -> Duration {
    // Warmup
    run_once(
        policies,
        config,
        engine,
        product_config,
        registry,
        assumption_registry,
    );
    let mut best = Duration::from_secs(u64::MAX);
    for _ in 0..ITERATIONS {
        let t = run_once(
            policies,
            config,
            engine,
            product_config,
            registry,
            assumption_registry,
        );
        if t < best {
            best = t;
        }
    }
    println!(
        "  {:<40} min of {} = {:.3?}  ({:.3?}/task)",
        label,
        ITERATIONS,
        best,
        best / policies.len() as u32
    );
    best
}

/// Representative characteristics for benchmark mortality resolution —
/// the valuation mortality set is categorical (sex/smoker-distinct).
fn demo_characteristics() -> std::collections::HashMap<String, String> {
    std::collections::HashMap::from([
        ("Gender".to_string(), "M".to_string()),
        ("Risk_Class".to_string(), "NS".to_string()),
    ])
}

fn main() {
    println!("===============================================================");
    println!("  RIPS — GUL (no-lapse guarantee) benchmark");
    println!("===============================================================");
    println!();

    let t0 = Instant::now();
    let data_dir = rips_demo::resolve_data_dir();
    let contracts_file = data_dir.join("contracts/contracts_10k.csv");
    let gul_product_toml = data_dir.join("products/gul_lifetime.toml");
    let tables_dir = data_dir.join("tables");
    let assumptions_dir = data_dir.join("assumptions");
    let assumptions_local_dir = data_dir.join("assumptions-local");
    let contracts: Vec<Contract> = load_contracts(&contracts_file)
        .into_iter()
        // GUL product constraint: issue age 25-85. Filter to keep
        // the benchmark honest (can't fake-aging a contract just to
        // measure the hot path).
        .filter(|c| (25..=85).contains(&c.issue_age))
        .collect();
    let num_tasks = contracts.len();
    let registry =
        RateTableRegistry::from_directory(&tables_dir).expect("Failed to load rate tables");
    let assumption_registry = ValuationAssumptionRegistry::from_directories(
        assumptions_dir.to_str().unwrap(),
        assumptions_local_dir.to_str().unwrap(),
    )
    .expect("Failed to load valuation assumptions");

    let method_lib = flexible_engine::valuation_method::load_method_library_for(&data_dir)
        .expect("Failed to load valuation-method library");

    let mut gul_config =
        ProductConfigFile::from_file(&gul_product_toml).expect("Failed to load gul_lifetime.toml");
    gul_config
        .hydrate_with_library(&method_lib)
        .expect("Failed to hydrate gul_lifetime methods");

    // Sanity: the product must have NLG enabled — otherwise this isn't
    // measuring the GUL path at all.
    {
        let sample = gul_config
            .build(PolicyInputs {
                issue_age: 55,
                face_amount: 500_000.0,
                target_premium: 8_000.0,
                db_option: None,
                premium_mode: Some(1),
                characteristics: HashMap::from([
                    ("Gender".into(), "M".into()),
                    ("Risk_Class".into(), "NS".into()),
                ]),
            })
            .expect("build gul sample");
        assert!(
            sample.nlg.is_some(),
            "gul_lifetime.toml must have NLG enabled — otherwise this benchmark \
             is just measuring standard UL"
        );
    }

    let issue_date = chrono::NaiveDate::from_ymd_opt(2025, 3, 1).unwrap();
    let outer_basis_name = "best_estimate";
    let outer_basis_cfg = gul_config
        .valuation_bases
        .iter()
        .find(|b| b.name == outer_basis_name)
        .unwrap_or_else(|| panic!("No '{}' basis in product valuation_bases", outer_basis_name));
    let outer_bundle = assumption_registry
        .resolve_bundle(outer_basis_cfg.assumption_set_name(), issue_date)
        .unwrap_or_else(|| panic!("No '{}' assumption bundle for gul", outer_basis_name));
    let _mortality = build_mortality_from_bundle(outer_bundle, &registry, &demo_characteristics())
        .expect("Failed to build outer mortality");
    let credited_rate = outer_bundle.discount_rate();

    let engine = FlexibleProductEngine::new();
    let max_months = 50 * 12;

    println!(
        "Loaded {} contracts, {} rate table sets, load time {:.3?}",
        num_tasks,
        registry.len(),
        t0.elapsed()
    );
    println!("Rayon threads: {}", rayon::current_num_threads());
    println!("Iterations per config: {} (+ 1 warmup)", ITERATIONS);
    println!();

    // GUL pricing assumption: premium roughly 1.6% of face — tight by
    // design (the whole point of GUL is "lowest premium that keeps the
    // NLG funded for life"). This sizing keeps the NLG funding test
    // mostly passing, exercising the active-NLG branches.
    let batch_policies: Vec<BatchPolicy> = contracts
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let target_premium = c.face_amount * 0.016;
            BatchPolicy {
                policy_id: i as u64,
                inputs: PolicyInputs {
                    issue_age: c.issue_age,
                    face_amount: c.face_amount,
                    target_premium,
                    db_option: None,
                    premium_mode: Some(1),
                    characteristics: HashMap::from([
                        ("Gender".into(), c.gender.clone()),
                        ("Risk_Class".into(), c.risk_class.clone()),
                    ]),
                },
                annual_premium: Some(target_premium),
            }
        })
        .collect();

    let batch_config_seq = BatchConfig {
        outer_credited_rate: credited_rate,
        max_months,
        inner_loop_frequency: None,
        issue_date,
        parallel_threshold: usize::MAX,
        outer_basis_name: outer_basis_name.to_string(),
    };
    let batch_config_par = BatchConfig {
        parallel_threshold: 1,
        ..batch_config_seq.clone()
    };

    println!("--- GUL (gul_lifetime.toml, NLG enabled) ---");
    let gul_seq = best_of_n(
        "Batch illustrations (sequential)",
        &batch_policies,
        &batch_config_seq,
        &engine,
        &gul_config,
        &registry,
        &assumption_registry,
    );
    let gul_par = best_of_n(
        "Batch illustrations (parallel)",
        &batch_policies,
        &batch_config_par,
        &engine,
        &gul_config,
        &registry,
        &assumption_registry,
    );
    println!();

    let speedup = gul_seq.as_secs_f64() / gul_par.as_secs_f64();
    println!(
        "Parallel speedup (vs sequential): {:.2}x on {} threads",
        speedup,
        rayon::current_num_threads()
    );
    println!();
    println!("Total wall time: {:.3?}", t0.elapsed());
}
