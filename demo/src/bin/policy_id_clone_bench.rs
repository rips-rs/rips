//! Policy-ID Clone Micro-Benchmark
//!
//! Measures the isolated impact of cloning `FlexibleAssumptions.policy_id`
//! once per cycle inside `build_cycle_context_impl`. Runs `project_ul`
//! 10K times at 600-month horizons under two configurations, back-to-back
//! in the same process:
//!
//!   A. `policy_id = ""`       — batch-API path (empty String, no malloc)
//!   B. `policy_id = "policy_N"` — ALM-orchestrator path (populated String)
//!
//! Before the fix at `actuarial-math/src/flexible/engine.rs:480`, the B
//! configuration paid ~6M mallocs (10K × 600) per run. After the fix, the
//! `should_trace` guard returns `false` on both paths (no TraceCollector
//! attached), so both configurations fall into `String::new()` and the
//! delta should collapse into measurement noise.
//!
//! Run with:
//!   cargo run -p rips-demo --release --bin policy_id_clone_bench

use actuarial_math::ProjectionBasis;
use actuarial_math::common::RateTableRegistry;
use flexible_engine::assumption_bundle::build_mortality_from_bundle;
use flexible_engine::product_config::{PolicyInputs, ProductConfigFile};
use flexible_engine::valuation_assumptions::ValuationAssumptionRegistry;
use flexible_engine::{FlexibleAssumptions, FlexibleProductEngine, UniversalLifeProduct};

use rips_demo::contracts::load_contracts;
use std::collections::HashMap;
use std::time::{Duration, Instant};

const ITERATIONS: usize = 5;

fn project_all(
    engine: &FlexibleProductEngine,
    products: &[UniversalLifeProduct],
    coi_tables: &[&actuarial_math::common::RateTable],
    mortality: &actuarial_math::mortality::MortalityAssumptionSet,
    credited_rate: f64,
    max_months: u32,
    set_policy_id: bool,
) -> f64 {
    // Accumulate final AV just to prevent the optimizer from eliding the calls.
    let mut acc = 0.0;
    for (i, (product, coi_table)) in products.iter().zip(coi_tables.iter()).enumerate() {
        let mut assumptions = FlexibleAssumptions::new(mortality, credited_rate)
            .with_coi_table(coi_table)
            .with_projection_basis(ProjectionBasis::Current)
            .with_max_months(max_months);
        if set_policy_id {
            // Mirrors `alm/mod.rs:1856` — a formatted u64 as String.
            assumptions.policy_id = format!("policy_{}", i);
        }
        if let Ok(proj) = engine.project_ul(product, &assumptions, 0.0) {
            acc += proj.final_account_value;
        }
    }
    acc
}

#[expect(clippy::too_many_arguments)]
fn best_of_n(
    label: &str,
    engine: &FlexibleProductEngine,
    products: &[UniversalLifeProduct],
    coi_tables: &[&actuarial_math::common::RateTable],
    mortality: &actuarial_math::mortality::MortalityAssumptionSet,
    credited_rate: f64,
    max_months: u32,
    set_policy_id: bool,
) -> Duration {
    // Warmup
    let _ = project_all(
        engine,
        products,
        coi_tables,
        mortality,
        credited_rate,
        max_months,
        set_policy_id,
    );

    let mut best = Duration::from_secs(u64::MAX);
    let mut sink = 0.0;
    for _ in 0..ITERATIONS {
        let t0 = Instant::now();
        sink += project_all(
            engine,
            products,
            coi_tables,
            mortality,
            credited_rate,
            max_months,
            set_policy_id,
        );
        let t = t0.elapsed();
        if t < best {
            best = t;
        }
    }
    // Print the sink so the compiler can't elide the work.
    println!(
        "  {:<48} min of {} = {:.3?}  ({:.3?}/task)   [sink={:.0}]",
        label,
        ITERATIONS,
        best,
        best / products.len() as u32,
        sink
    );
    best
}

fn delta_pct(b: Duration, a: Duration) -> f64 {
    (b.as_secs_f64() - a.as_secs_f64()) / a.as_secs_f64() * 100.0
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
    println!("  RIPS — policy_id Clone Micro-Benchmark");
    println!("===============================================================");
    println!();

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
    let assumption_registry = ValuationAssumptionRegistry::from_directories(
        assumptions_dir.to_str().unwrap(),
        assumptions_local_dir.to_str().unwrap(),
    )
    .expect("Failed to load valuation assumptions");

    let issue_date = chrono::NaiveDate::from_ymd_opt(2025, 3, 1).unwrap();
    let outer_basis_name = "best_estimate";
    let outer_basis_cfg = product_config
        .valuation_bases
        .iter()
        .find(|b| b.name == outer_basis_name)
        .unwrap_or_else(|| panic!("No '{}' basis in product valuation_bases", outer_basis_name));
    let outer_bundle = assumption_registry
        .resolve_bundle(outer_basis_cfg.assumption_set_name(), issue_date)
        .unwrap_or_else(|| panic!("No '{}' assumption bundle", outer_basis_name));

    let mortality = build_mortality_from_bundle(outer_bundle, &registry, &demo_characteristics())
        .expect("Failed to build mortality");
    let credited_rate = outer_bundle.discount_rate();

    let products: Vec<UniversalLifeProduct> = contracts
        .iter()
        .enumerate()
        .map(|(i, c)| {
            product_config
                .build_with_registry(
                    PolicyInputs {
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
                    &registry,
                )
                .unwrap_or_else(|e| panic!("Build failed for contract {}: {}", i, e))
        })
        .collect();

    let coi_tables: Vec<&actuarial_math::common::RateTable> = products
        .iter()
        .map(|p| {
            let name = p
                .resolved_table("coi", ProjectionBasis::Current)
                .expect("no COI table");
            registry
                .resolve_with_characteristics(name, &p.characteristics)
                .expect("failed to resolve COI")
        })
        .collect();

    let engine = FlexibleProductEngine::new();
    let max_months = 50 * 12;

    println!(
        "Loaded {} contracts in {:.3?}, max_months={}, iterations={}",
        num_tasks,
        t0.elapsed(),
        max_months,
        ITERATIONS
    );
    println!();

    // Run order matters less when we take the minimum. Still, alternate to
    // reduce any systematic drift (thermal, JIT warmup, etc.).
    let empty = best_of_n(
        "A: project_ul, policy_id = \"\"",
        &engine,
        &products,
        &coi_tables,
        &mortality,
        credited_rate,
        max_months,
        false,
    );
    let populated = best_of_n(
        "B: project_ul, policy_id = \"policy_N\"",
        &engine,
        &products,
        &coi_tables,
        &mortality,
        credited_rate,
        max_months,
        true,
    );
    // Re-run A after B to sanity-check run-to-run drift.
    let empty2 = best_of_n(
        "A': project_ul, policy_id = \"\" (re-run)",
        &engine,
        &products,
        &coi_tables,
        &mortality,
        credited_rate,
        max_months,
        false,
    );
    println!();

    println!("--- Isolated overhead of populated vs empty policy_id ---");
    println!(
        "  B vs A:   populated {:.3?}  empty {:.3?}  delta {:+.2}%",
        populated,
        empty,
        delta_pct(populated, empty)
    );
    println!(
        "  B vs A':  populated {:.3?}  empty {:.3?}  delta {:+.2}%",
        populated,
        empty2,
        delta_pct(populated, empty2)
    );
    println!();
    println!("Total wall time: {:.3?}", t0.elapsed());
}
