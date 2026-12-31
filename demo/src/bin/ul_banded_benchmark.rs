//! UL Banded COI A/B Benchmark
//!
//! Measures the per-cycle overhead of the banded (NAAR-selected) COI hot path
//! against the flat-COI baseline. Runs batch illustrations (sequential + parallel)
//! for two product configurations back-to-back in the same process:
//!
//!   A. `data/products/ul_standard.toml`  — flat COI (`banded_coi = None`)
//!   B. `data/products/ul_banded.toml`    — active banded path (3 bands, MultiplyBaseRate)
//!
//! Both products share charges, COI table mappings,
//! and 7702 config — the only difference is the `[banded_coi]` section. Any
//! timing delta is therefore attributable to the banded path (one extra
//! `Option` check per cycle, a 3-slot `Vec<f64>` built in `build_cycle_context`,
//! a linear-scan band selection in `DeductCOI`).
//!
//! Run with:
//!   cargo run -p rips-demo --release --bin ul_banded_benchmark

use actuarial_math::common::RateTableRegistry;
use flexible_engine::FlexibleProductEngine;
use flexible_engine::assumption_bundle::build_mortality_from_bundle;
use flexible_engine::batch::{BatchConfig, BatchPolicy, run_batch};
use flexible_engine::product_config::{PolicyInputs, ProductConfigFile};
use flexible_engine::valuation_assumptions::ValuationAssumptionRegistry;

use rips_demo::contracts::load_contracts;
use std::collections::HashMap;
use std::time::{Duration, Instant};

const ITERATIONS: usize = 5;

/// Run one batch-illustrations pass, returning wall time.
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
    .expect("Batch illustration failed");
    now.elapsed()
}

/// Run the same batch `ITERATIONS` times and return the minimum wall time.
/// Minimum is the right aggregator for benchmarks — it's the cleanest measurement
/// because every other factor (GC pauses, scheduler noise, thermal throttling)
/// only adds time, never subtracts.
fn best_of_n(
    label: &str,
    policies: &[BatchPolicy],
    config: &BatchConfig,
    engine: &FlexibleProductEngine,
    product_config: &ProductConfigFile,
    registry: &RateTableRegistry,
    assumption_registry: &ValuationAssumptionRegistry,
) -> Duration {
    // Warmup pass — first run pays caches + one-time allocations.
    // Validate completeness and expected expense/commission detail outside measured intervals.
    let (warmup_results, warmup_summary) = run_batch(
        policies,
        config,
        engine,
        product_config,
        registry,
        Some(assumption_registry),
    )
    .expect("Batch illustration warmup failed");
    assert_eq!(warmup_summary.failed, 0, "{label}: warmup failures");
    assert_eq!(
        warmup_summary.succeeded,
        policies.len(),
        "{label}: warmup succeeded"
    );
    assert_eq!(
        warmup_results.len(),
        policies.len(),
        "{label}: warmup count"
    );
    let maturity_age = product_config.maturity_age;
    for (pol, br) in policies.iter().zip(&warmup_results) {
        let proj = br
            .result
            .as_ref()
            .unwrap_or_else(|e| panic!("{label}: policy {} failed: {e}", pol.policy_id));
        let exp = config
            .max_months
            .min(maturity_age.saturating_sub(pol.inputs.issue_age) * 12) as usize;
        assert!(
            !proj.periods.is_empty(),
            "{label}: policy {} empty",
            pol.policy_id
        );
        assert!(
            proj.periods.len() == exp || proj.termination_reason.is_some(),
            "{label}: policy {} truncated ({} < {exp})",
            pol.policy_id,
            proj.periods.len()
        );
        for p in &proj.periods {
            assert!(
                !p.expenses_by_category.is_empty() && !p.commissions_by_category.is_empty(),
                "{label}: policy {} month {} missing categories",
                pol.policy_id,
                p.month
            );
        }
    }
    drop((warmup_results, warmup_summary));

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
fn demo_characteristics() -> HashMap<String, String> {
    HashMap::from([
        ("Gender".to_string(), "M".to_string()),
        ("Risk_Class".to_string(), "NS".to_string()),
    ])
}

fn delta_pct(banded: Duration, flat: Duration) -> f64 {
    let b = banded.as_secs_f64();
    let f = flat.as_secs_f64();
    (b - f) / f * 100.0
}

fn main() {
    println!("===============================================================");
    println!("  RIPS — UL Banded COI A/B Benchmark");
    println!("===============================================================");
    println!();

    // ── Shared infrastructure ──────────────────────────────────────
    let t0 = Instant::now();
    let data_dir = rips_demo::resolve_data_dir();
    let contracts_file = data_dir.join("contracts/contracts_10k.csv");
    let flat_product_toml = data_dir.join("products/ul_standard.toml");
    let banded_product_toml = data_dir.join("products/ul_banded.toml");
    let tables_dir = data_dir.join("tables");
    let assumptions_dir = data_dir.join("assumptions");
    let assumptions_local_dir = data_dir.join("assumptions-local");

    let contracts = load_contracts(&contracts_file);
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
    let mut flat_config =
        ProductConfigFile::from_file(&flat_product_toml).expect("Failed to load ul_standard.toml");
    flat_config
        .hydrate_with_library(&method_lib)
        .expect("Failed to resolve methods for flat config");
    let mut banded_config =
        ProductConfigFile::from_file(&banded_product_toml).expect("Failed to load ul_banded.toml");
    banded_config
        .hydrate_with_library(&method_lib)
        .expect("Failed to resolve methods for banded config");

    // Sanity: banded product must actually carry a banded_coi spec.
    {
        let sample = banded_config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 500_000.0,
                target_premium: 5_000.0,
                db_option: None,
                premium_mode: Some(1),
                characteristics: HashMap::from([
                    ("Gender".into(), "M".into()),
                    ("Risk_Class".into(), "NS".into()),
                ]),
            })
            .expect("build banded sample");
        assert!(
            sample.banded_coi.is_some(),
            "ul_banded.toml must carry a [banded_coi] section"
        );
        assert!(
            flat_config
                .build(PolicyInputs {
                    issue_age: 35,
                    face_amount: 500_000.0,
                    target_premium: 5_000.0,
                    db_option: None,
                    premium_mode: Some(1),
                    characteristics: HashMap::from([
                        ("Gender".into(), "M".into()),
                        ("Risk_Class".into(), "NS".into()),
                    ]),
                })
                .expect("build flat sample")
                .banded_coi
                .is_none(),
            "ul_standard.toml must NOT carry a [banded_coi] section"
        );
    }

    let issue_date = chrono::NaiveDate::from_ymd_opt(2025, 3, 1).unwrap();
    let outer_basis_name = "best_estimate";
    let outer_basis_cfg = flat_config
        .valuation_bases
        .iter()
        .find(|b| b.name == outer_basis_name)
        .unwrap_or_else(|| panic!("No '{}' basis in product valuation_bases", outer_basis_name));
    let outer_bundle = assumption_registry
        .resolve_bundle(outer_basis_cfg.assumption_set_name(), issue_date)
        .unwrap_or_else(|| panic!("No '{}' assumption bundle", outer_basis_name));

    let _mortality = build_mortality_from_bundle(outer_bundle, &registry, &demo_characteristics())
        .expect("Failed to build mortality");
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

    // ── Build the shared BatchPolicy list ──────────────────────────
    // Use a placeholder annual premium — the batch API will project whatever
    // we give it, and we only care about wall time, not final AV.
    let placeholder_premium = 5_000.0;
    let batch_policies: Vec<BatchPolicy> = contracts
        .iter()
        .enumerate()
        .map(|(i, c)| BatchPolicy {
            policy_id: i as u64,
            inputs: PolicyInputs {
                issue_age: c.issue_age,
                face_amount: c.face_amount,
                target_premium: c.face_amount / 100.0,
                db_option: None,
                premium_mode: Some(1),
                characteristics: HashMap::from([
                    ("Gender".into(), c.gender.clone()),
                    ("Risk_Class".into(), c.risk_class.clone()),
                ]),
            },
            annual_premium: Some(placeholder_premium),
        })
        .collect();

    let batch_config_seq = BatchConfig {
        outer_credited_rate: credited_rate,
        max_months,
        inner_loop_frequency: None,
        issue_date,
        parallel_threshold: usize::MAX, // force sequential
        outer_basis_name: outer_basis_name.to_string(),
    };
    let batch_config_par = BatchConfig {
        parallel_threshold: 1,
        ..batch_config_seq.clone()
    };

    // ── A: Flat COI (baseline) ─────────────────────────────────────
    println!("--- A: Flat COI (ul_standard.toml) ---");
    let flat_seq = best_of_n(
        "Batch illustrations (sequential)",
        &batch_policies,
        &batch_config_seq,
        &engine,
        &flat_config,
        &registry,
        &assumption_registry,
    );
    let flat_par = best_of_n(
        "Batch illustrations (parallel)",
        &batch_policies,
        &batch_config_par,
        &engine,
        &flat_config,
        &registry,
        &assumption_registry,
    );
    println!();

    // ── B: Banded COI (active path) ────────────────────────────────
    println!("--- B: Banded COI (ul_banded.toml, 3 bands MultiplyBaseRate) ---");
    let banded_seq = best_of_n(
        "Batch illustrations (sequential)",
        &batch_policies,
        &batch_config_seq,
        &engine,
        &banded_config,
        &registry,
        &assumption_registry,
    );
    let banded_par = best_of_n(
        "Batch illustrations (parallel)",
        &batch_policies,
        &batch_config_par,
        &engine,
        &banded_config,
        &registry,
        &assumption_registry,
    );
    println!();

    // ── Deltas ─────────────────────────────────────────────────────
    println!("--- Overhead (banded vs flat) ---");
    println!(
        "  Sequential: flat {:.3?}  banded {:.3?}  delta {:+.2}%",
        flat_seq,
        banded_seq,
        delta_pct(banded_seq, flat_seq)
    );
    println!(
        "  Parallel:   flat {:.3?}  banded {:.3?}  delta {:+.2}%",
        flat_par,
        banded_par,
        delta_pct(banded_par, flat_par)
    );
    println!();
    println!("Total wall time: {:.3?}", t0.elapsed());
}
