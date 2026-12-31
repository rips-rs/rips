//! UL Benchmark
//!
//! Runs premium solves and illustrations for 10,000 contracts using the full
//! rips infrastructure: product TOML, rate table registry, and assumption-driven
//! mortality pipeline.
//!
//! Benchmarks 1-2 use hand-rolled loops for premium solves (not yet in batch API).
//! Benchmarks 3-8 use the batch API with affinity grouping and parallelism.
//! A cross-validation section verifies batch results match hand-rolled projections.
//!
//! Run with:
//!   cargo run -p rips-demo --release --bin ul_benchmark

use actuarial_math::ProjectionBasis;
use actuarial_math::common::RateTableRegistry;
use actuarial_math::mortality::MortalityAssumptionSet;
use flexible_engine::assumption_bundle::build_mortality_from_bundle;
use flexible_engine::batch::{BatchConfig, BatchPolicy, run_batch};
use flexible_engine::product_config::{PolicyInputs, ProductConfigFile};
use flexible_engine::valuation_assumptions::ValuationAssumptionRegistry;
use flexible_engine::{
    FlexibleAssumptions, FlexibleProductEngine, InnerLoopConfig, InnerLoopFrequency,
    UniversalLifeProduct,
};
use rayon::prelude::*;

use rips_demo::contracts::load_contracts;
use std::collections::HashMap;
use std::time::{Duration, Instant};

// ── Contract CSV ────────────────────────────────────────────────

// ── Result printer ──────────────────────────────────────────────

fn result_printer(label: &str, last_value: f64, elapsed: Duration, num_tasks: usize) {
    println!("{}", label);
    println!("  Last value: {:.2}", last_value);
    println!("  Total time: {:.3?}", elapsed);
    println!("  Tasks: {}", num_tasks);
    println!("  Per task: {:.3?}", elapsed / num_tasks as u32);
    println!();
}

// ── Premium solver ──────────────────────────────────────────────

/// Binary search for minimum premium that funds to maturity.
fn solve_premium(
    engine: &FlexibleProductEngine,
    product: &UniversalLifeProduct,
    mortality: &MortalityAssumptionSet,
    coi_table: &actuarial_math::common::RateTable,
    credited_rate: f64,
    max_months: u32,
) -> f64 {
    let face_amount = product.face_amount;
    let mut guess_lo = 0.0;
    let mut guess_hi = face_amount / 100.0;

    // Find upper bound
    loop {
        let ev = project_end_value(
            engine,
            product,
            mortality,
            coi_table,
            credited_rate,
            guess_hi,
            max_months,
        );
        if ev <= 0.0 {
            guess_lo = guess_hi;
            guess_hi *= 2.0;
        } else {
            break;
        }
    }

    // Bisect
    let mut guess_md = 0.0;
    while (guess_hi - guess_lo) > 0.005 {
        guess_md = (guess_lo + guess_hi) / 2.0;
        let ev = project_end_value(
            engine,
            product,
            mortality,
            coi_table,
            credited_rate,
            guess_md,
            max_months,
        );
        if ev <= 0.0 {
            guess_lo = guess_md;
        } else {
            guess_hi = guess_md;
        }
    }

    // Round to nearest penny, bump if needed
    let mut result = (guess_md * 100.0).round() / 100.0;
    let ev = project_end_value(
        engine,
        product,
        mortality,
        coi_table,
        credited_rate,
        result,
        max_months,
    );
    if ev <= 0.0 {
        result += 0.01;
    }

    result
}

/// Project to get final account value for a given premium.
fn project_end_value(
    engine: &FlexibleProductEngine,
    product: &UniversalLifeProduct,
    mortality: &MortalityAssumptionSet,
    coi_table: &actuarial_math::common::RateTable,
    credited_rate: f64,
    annual_premium: f64,
    max_months: u32,
) -> f64 {
    let assumptions = FlexibleAssumptions::new(mortality, credited_rate)
        .with_coi_table(coi_table)
        .with_projection_basis(ProjectionBasis::Current)
        .with_max_months(max_months);

    match engine.project_ul(product, &assumptions, annual_premium) {
        Ok(projection) => projection.final_account_value,
        Err(_) => -1.0,
    }
}

// ── Main ────────────────────────────────────────────────────────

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
    println!("  RIPS -- UL Benchmark (10K contracts)");
    println!("===============================================================");
    println!();

    // ── Load infrastructure ─────────────────────────────────────
    let t0 = Instant::now();
    let data_dir = rips_demo::resolve_data_dir();
    let contracts_file = data_dir.join("contracts/contracts_10k.csv");
    let product_toml = data_dir.join("products/ul_standard.toml");
    let tables_dir = data_dir.join("tables");
    let assumptions_dir = data_dir.join("assumptions");
    let assumptions_local_dir = data_dir.join("assumptions-local");

    let contracts = load_contracts(&contracts_file);
    let num_tasks = contracts.len();

    let registry =
        RateTableRegistry::from_directory(&tables_dir).expect("Failed to load rate tables");
    let mut product_config =
        ProductConfigFile::from_file(&product_toml).expect("Failed to load product TOML");
    let method_lib = flexible_engine::valuation_method::load_method_library_for(&data_dir)
        .expect("Failed to load valuation-method library");
    product_config
        .hydrate_with_library(&method_lib)
        .expect("Failed to resolve valuation methods");

    // Load valuation assumptions and build mortality from the real table
    let assumption_registry = ValuationAssumptionRegistry::from_directories(
        assumptions_dir.to_str().unwrap(),
        assumptions_local_dir.to_str().unwrap(),
    )
    .expect("Failed to load valuation assumptions");
    let issue_date = chrono::NaiveDate::from_ymd_opt(2025, 3, 1).unwrap();
    // Use best_estimate basis for the outer loop projection
    let outer_basis_name = "best_estimate";
    let outer_basis_cfg = product_config
        .valuation_bases
        .iter()
        .find(|b| b.name == outer_basis_name)
        .unwrap_or_else(|| panic!("No '{}' basis in product valuation_bases", outer_basis_name));
    let outer_bundle = assumption_registry
        .resolve_bundle(outer_basis_cfg.assumption_set_name(), issue_date)
        .unwrap_or_else(|| panic!("No '{}' assumption bundle", outer_basis_name));

    // Build mortality once (same table for all contracts in this benchmark)
    let mortality = build_mortality_from_bundle(outer_bundle, &registry, &demo_characteristics())
        .expect("Failed to build mortality");

    let credited_rate = outer_bundle.discount_rate();

    let inner_loop_basis_names: Vec<String> = product_config
        .inner_loop_bases()
        .map(|b| b.name.clone())
        .collect();

    let load_elapsed = t0.elapsed();
    println!(
        "Loaded {} contracts, {} rate table sets",
        num_tasks,
        registry.len()
    );
    println!(
        "Outer loop: '{}' mortality with {} adjustment(s), credited={:.2}%",
        outer_bundle.mortality.table,
        outer_bundle.effective_mortality_adjustments().len(),
        credited_rate * 100.0,
    );
    println!("Inner loop bases: {:?}", inner_loop_basis_names);
    println!("Load time: {:.3?}", load_elapsed);
    println!();

    // ── Pre-build products (for premium solves) ─────────────────
    let t1 = Instant::now();

    let products: Vec<UniversalLifeProduct> = contracts
        .iter()
        .enumerate()
        .map(|(i, c)| {
            product_config
                .build_with_registry(
                    PolicyInputs {
                        issue_age: c.issue_age,
                        face_amount: c.face_amount,
                        target_premium: c.face_amount / 100.0, // placeholder
                        db_option: None,
                        premium_mode: Some(1), // annual
                        characteristics: HashMap::from([
                            ("Gender".into(), c.gender.clone()),
                            ("Risk_Class".into(), c.risk_class.clone()),
                        ]),
                    },
                    &registry,
                )
                .unwrap_or_else(|e| panic!("Failed to build product for contract {}: {}", i, e))
        })
        .collect();

    let build_elapsed = t1.elapsed();
    println!("Built {} products in {:.3?}", products.len(), build_elapsed);
    println!();

    // ── Resolve COI tables per product ──────────────────────────
    let coi_tables: Vec<&actuarial_math::common::RateTable> = products
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let coi_name = p
                .resolved_table("coi", ProjectionBasis::Current)
                .unwrap_or_else(|| panic!("No COI table for contract {}", i));
            registry
                .resolve_with_characteristics(coi_name, &p.characteristics)
                .unwrap_or_else(|e| panic!("Failed to resolve COI for contract {}: {}", i, e))
        })
        .collect();

    let engine = FlexibleProductEngine::new();
    let max_months = 50 * 12;

    let num_cpus = rayon::current_num_threads();
    println!("Rayon threads: {}", num_cpus);
    println!();

    // ── Benchmark 1: Premium solves (sequential) ────────────────
    let now = Instant::now();
    let premiums: Vec<f64> = products
        .iter()
        .zip(coi_tables.iter())
        .map(|(product, coi_table)| {
            solve_premium(
                &engine,
                product,
                &mortality,
                coi_table,
                credited_rate,
                max_months,
            )
        })
        .collect();
    let elapsed = now.elapsed();
    result_printer(
        "Premium Solves (sequential)",
        *premiums.last().unwrap(),
        elapsed,
        num_tasks,
    );

    // ── Benchmark 2: Premium solves (parallel) ──────────────────
    let now = Instant::now();
    let premiums_par: Vec<f64> = products
        .par_iter()
        .zip(coi_tables.par_iter())
        .map(|(product, coi_table)| {
            solve_premium(
                &engine,
                product,
                &mortality,
                coi_table,
                credited_rate,
                max_months,
            )
        })
        .collect();
    let elapsed_par = now.elapsed();
    result_printer(
        "Premium Solves (parallel)",
        *premiums_par.last().unwrap(),
        elapsed_par,
        num_tasks,
    );

    // ── Build BatchPolicy list (using solved premiums) ──────────
    let batch_policies: Vec<BatchPolicy> = contracts
        .iter()
        .zip(premiums.iter())
        .enumerate()
        .map(|(i, (c, &premium))| BatchPolicy {
            policy_id: i as u64,
            inputs: PolicyInputs {
                issue_age: c.issue_age,
                face_amount: c.face_amount,
                target_premium: c.face_amount / 100.0, // same placeholder as hand-rolled
                db_option: None,
                premium_mode: Some(1),
                characteristics: HashMap::from([
                    ("Gender".into(), c.gender.clone()),
                    ("Risk_Class".into(), c.risk_class.clone()),
                ]),
            },
            annual_premium: Some(premium),
        })
        .collect();

    // ── Benchmark 3: Batch illustrations (sequential) ───────────
    let batch_config_seq = BatchConfig {
        outer_credited_rate: credited_rate,
        max_months,
        inner_loop_frequency: None,
        issue_date,
        parallel_threshold: usize::MAX, // force sequential
        outer_basis_name: outer_basis_name.to_string(),
    };

    let now = Instant::now();
    let (results_seq, summary_seq) = run_batch(
        &batch_policies,
        &batch_config_seq,
        &engine,
        &product_config,
        &registry,
        Some(&assumption_registry),
    )
    .expect("Batch illustration (seq) failed");
    let elapsed = now.elapsed();
    println!("Batch Illustrations (sequential)");
    println!(
        "  {} policies, {} groups, {} succeeded",
        summary_seq.total, summary_seq.groups, summary_seq.succeeded
    );
    println!("  Total time: {:.3?}", elapsed);
    println!("  Per task: {:.3?}", elapsed / num_tasks as u32);
    println!();

    // ── Benchmark 4: Batch illustrations (parallel) ─────────────
    let batch_config_par = BatchConfig {
        parallel_threshold: 1,
        ..batch_config_seq.clone()
    };

    let now = Instant::now();
    let (results_par, summary_par) = run_batch(
        &batch_policies,
        &batch_config_par,
        &engine,
        &product_config,
        &registry,
        Some(&assumption_registry),
    )
    .expect("Batch illustration (par) failed");
    let elapsed_par = now.elapsed();
    println!("Batch Illustrations (parallel)");
    println!(
        "  {} policies, {} groups, {} succeeded",
        summary_par.total, summary_par.groups, summary_par.succeeded
    );
    println!("  Total time: {:.3?}", elapsed_par);
    println!("  Per task: {:.3?}", elapsed_par / num_tasks as u32);
    println!();

    // ── Benchmark 5: Batch annual reserves (sequential) ─────────
    let batch_config_reserves_seq = BatchConfig {
        inner_loop_frequency: Some(InnerLoopFrequency::Annual),
        parallel_threshold: usize::MAX,
        ..batch_config_seq.clone()
    };

    let now = Instant::now();
    let (results_reserves_seq, summary_reserves_seq) = run_batch(
        &batch_policies,
        &batch_config_reserves_seq,
        &engine,
        &product_config,
        &registry,
        Some(&assumption_registry),
    )
    .expect("Batch annual reserves (seq) failed");
    let elapsed = now.elapsed();
    println!("Batch Annual Reserves (sequential)");
    println!(
        "  {} policies, {} groups, {} succeeded",
        summary_reserves_seq.total, summary_reserves_seq.groups, summary_reserves_seq.succeeded
    );
    println!("  Total time: {:.3?}", elapsed);
    println!("  Per task: {:.3?}", elapsed / num_tasks as u32);
    println!();

    // ── Benchmark 6: Batch annual reserves (parallel) ───────────
    let batch_config_reserves_par = BatchConfig {
        parallel_threshold: 1,
        ..batch_config_reserves_seq.clone()
    };

    let now = Instant::now();
    let (_results_reserves_par, summary_reserves_par) = run_batch(
        &batch_policies,
        &batch_config_reserves_par,
        &engine,
        &product_config,
        &registry,
        Some(&assumption_registry),
    )
    .expect("Batch annual reserves (par) failed");
    let elapsed_par = now.elapsed();
    println!("Batch Annual Reserves (parallel)");
    println!(
        "  {} policies, {} groups, {} succeeded",
        summary_reserves_par.total, summary_reserves_par.groups, summary_reserves_par.succeeded
    );
    println!("  Total time: {:.3?}", elapsed_par);
    println!("  Per task: {:.3?}", elapsed_par / num_tasks as u32);
    println!();

    // ── Benchmark 7: Batch monthly reserves (sequential) ────────
    let batch_config_monthly_seq = BatchConfig {
        inner_loop_frequency: Some(InnerLoopFrequency::Monthly),
        parallel_threshold: usize::MAX,
        ..batch_config_seq.clone()
    };

    let now = Instant::now();
    let (_results_monthly_seq, summary_monthly_seq) = run_batch(
        &batch_policies,
        &batch_config_monthly_seq,
        &engine,
        &product_config,
        &registry,
        Some(&assumption_registry),
    )
    .expect("Batch monthly reserves (seq) failed");
    let elapsed = now.elapsed();
    println!("Batch Monthly Reserves (sequential)");
    println!(
        "  {} policies, {} groups, {} succeeded",
        summary_monthly_seq.total, summary_monthly_seq.groups, summary_monthly_seq.succeeded
    );
    println!("  Total time: {:.3?}", elapsed);
    println!("  Per task: {:.3?}", elapsed / num_tasks as u32);
    println!();

    // ── Benchmark 8: Batch monthly reserves (parallel) ──────────
    let batch_config_monthly_par = BatchConfig {
        parallel_threshold: 1,
        ..batch_config_monthly_seq.clone()
    };

    let now = Instant::now();
    let (_results_monthly_par, summary_monthly_par) = run_batch(
        &batch_policies,
        &batch_config_monthly_par,
        &engine,
        &product_config,
        &registry,
        Some(&assumption_registry),
    )
    .expect("Batch monthly reserves (par) failed");
    let elapsed_par = now.elapsed();
    println!("Batch Monthly Reserves (parallel)");
    println!(
        "  {} policies, {} groups, {} succeeded",
        summary_monthly_par.total, summary_monthly_par.groups, summary_monthly_par.succeeded
    );
    println!("  Total time: {:.3?}", elapsed_par);
    println!("  Per task: {:.3?}", elapsed_par / num_tasks as u32);
    println!();

    // ── Cross-validation: batch vs hand-rolled ──────────────────
    println!("--- Cross-validation (first 20 policies) ---");

    // Build inner loop infrastructure for hand-rolled validation
    let inner_loop_basis_configs: Vec<_> = product_config.inner_loop_bases().collect();
    let inner_mortalities: Vec<MortalityAssumptionSet> = inner_loop_basis_configs
        .iter()
        .map(|basis_cfg| {
            match assumption_registry.resolve_bundle(basis_cfg.assumption_set_name(), issue_date) {
                Some(bundle) => {
                    build_mortality_from_bundle(bundle, &registry, &demo_characteristics())
                        .unwrap_or_else(|e| panic!("Mortality for '{}': {}", basis_cfg.name, e))
                }
                None => panic!("No '{}' assumption bundle", basis_cfg.name),
            }
        })
        .collect();

    use flexible_engine::PolicyOverrides;
    use flexible_engine::product_config::InnerLoopBasis;
    let inner_basis_params: Vec<(f64, f64, ProjectionBasis)> = inner_loop_basis_configs
        .iter()
        .map(|basis_cfg| {
            let bundle = assumption_registry
                .resolve_bundle(basis_cfg.assumption_set_name(), issue_date)
                .unwrap();
            let (cr, proj_basis) = match basis_cfg.projection_basis_resolved() {
                InnerLoopBasis::Guaranteed => (
                    product_config.product.guaranteed_interest_rate,
                    ProjectionBasis::Guaranteed,
                ),
                InnerLoopBasis::Current => (credited_rate, ProjectionBasis::Current),
            };
            (cr, bundle.discount_rate(), proj_basis)
        })
        .collect();

    let validation_count = 20.min(num_tasks);
    let mut mismatches = 0;

    for i in 0..validation_count {
        // Direct projection with overrides (same path as batch)
        let valuations: Vec<_> = inner_loop_basis_configs
            .iter()
            .zip(inner_mortalities.iter())
            .zip(inner_basis_params.iter())
            .filter_map(|((basis_cfg, mort), &(cr, dr, proj_basis))| {
                let assumptions = FlexibleAssumptions::new(mort, cr)
                    .with_coi_table(coi_tables[i])
                    .with_max_months(max_months)
                    .with_projection_basis(proj_basis)
                    .with_discount_rate(dr);
                basis_cfg.to_inner_loop_valuation(assumptions)
            })
            .collect();
        let inner_config = InnerLoopConfig {
            valuations,
            frequency: InnerLoopFrequency::Annual,
            stochastic: None,
        };
        let outer_assumptions = FlexibleAssumptions::new(&mortality, credited_rate)
            .with_coi_table(coi_tables[i])
            .with_projection_basis(ProjectionBasis::Current)
            .with_max_months(max_months);

        let overrides_i = PolicyOverrides {
            face_amount: contracts[i].face_amount,
            annual_premium: premiums[i],
            premium_mode: None,
            minimum_monthly_premium: None,
        };

        let hand_rolled = engine
            .project_ul_with_reserves_and_overrides(
                &products[i],
                &overrides_i,
                &outer_assumptions,
                premiums[i],
                &inner_config,
            )
            .expect("Override projection failed");

        // Compare with batch result
        let batch_proj = results_reserves_seq[i]
            .result
            .as_ref()
            .expect("Batch result failed");

        // Compare final AV
        let hand_av = hand_rolled.final_account_value;
        let batch_av = batch_proj.final_account_value;
        let av_diff = (hand_av - batch_av).abs();

        // Compare statutory reserve at year 1 (month 12)
        let hand_stat = hand_rolled
            .periods
            .get(11)
            .and_then(|p| p.reserves.get("statutory"))
            .copied()
            .unwrap_or(0.0);
        let batch_stat = batch_proj
            .periods
            .get(11)
            .and_then(|p| p.reserves.get("statutory"))
            .copied()
            .unwrap_or(0.0);
        let stat_diff = (hand_stat - batch_stat).abs();

        let ok = av_diff < 0.01 && stat_diff < 0.01;
        if !ok {
            mismatches += 1;
            println!(
                "  MISMATCH P{:05}: AV diff={:.4}, statutory diff={:.4}",
                i, av_diff, stat_diff
            );
        }
    }

    if mismatches == 0 {
        println!(
            "  All {} policies match (final AV and statutory reserve at year 1)",
            validation_count
        );
    } else {
        println!(
            "  {} of {} policies had mismatches!",
            mismatches, validation_count
        );
    }
    println!();

    // ── Summary ─────────────────────────────────────────────────
    let total_elapsed = t0.elapsed();
    println!("Total wall time: {:.3?}", total_elapsed);

    // Quick stats on solved premiums
    let sum: f64 = premiums.iter().sum();
    let min = premiums.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = premiums.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    println!(
        "Premium stats: min={:.2}, max={:.2}, avg={:.2}",
        min,
        max,
        sum / premiums.len() as f64
    );

    // Affinity group stats
    println!(
        "Affinity groups: {} (illustration), {} (reserves)",
        summary_seq.groups, summary_reserves_seq.groups
    );

    // Batch API-reported timings
    println!();
    println!("--- Batch internal timings ---");
    println!("  Illustrations seq: {:.3?}", summary_seq.elapsed);
    println!("  Illustrations par: {:.3?}", summary_par.elapsed);
    println!(
        "  Annual reserves seq: {:.3?}",
        summary_reserves_seq.elapsed
    );
    println!(
        "  Annual reserves par: {:.3?}",
        summary_reserves_par.elapsed
    );
    println!(
        "  Monthly reserves seq: {:.3?}",
        summary_monthly_seq.elapsed
    );
    println!(
        "  Monthly reserves par: {:.3?}",
        summary_monthly_par.elapsed
    );

    // Spot-check: show reserves for first 5 policies
    println!();
    println!("--- Reserve spot-check (first 5) ---");
    for entry in results_reserves_seq.iter().take(5) {
        if let Ok(proj) = &entry.result {
            let stat = proj
                .periods
                .get(11)
                .and_then(|p| p.reserves.get("statutory"))
                .unwrap_or(&0.0);
            let be = proj
                .periods
                .get(11)
                .and_then(|p| p.reserves.get("best_estimate"))
                .unwrap_or(&0.0);
            let nlg = proj
                .periods
                .get(11)
                .and_then(|p| p.reserves.get("guaranteed_gpv"))
                .unwrap_or(&0.0);
            println!(
                "  {}: statutory={:.2}, best_estimate={:.2}, guaranteed_gpv={:.2}",
                entry.policy_id, stat, be, nlg
            );
        }
    }

    // Count seq vs par illustration results that differ (should be zero)
    let illustration_diffs: usize = results_seq
        .iter()
        .zip(results_par.iter())
        .filter(|(s, p)| {
            let s_av = s
                .result
                .as_ref()
                .map(|r| r.final_account_value)
                .unwrap_or(0.0);
            let p_av = p
                .result
                .as_ref()
                .map(|r| r.final_account_value)
                .unwrap_or(0.0);
            (s_av - p_av).abs() > 0.01
        })
        .count();
    println!();
    println!(
        "Seq vs par illustration consistency: {} of {} differ",
        illustration_diffs, num_tasks
    );
}
