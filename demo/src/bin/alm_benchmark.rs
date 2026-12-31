//! ALM Orchestration Benchmark
//!
//! Benchmarks the monthly liability-asset feedback loop comparing sequential
//! vs parallel execution at various scales:
//!
//! **Part 1 — Outer Loop Only (no reserves)**
//! 1. Small:  10 blocks × 100 policies × 360 months (360K policy-months)
//! 2. Medium: 10 blocks × 500 policies × 360 months (1.8M policy-months)
//! 3. Large:  10 blocks × 1000 policies × 360 months (3.6M policy-months)
//!
//! **Part 2 — With Inner-Loop Reserves**
//! Same scales with annual statutory reserves (inner loop at each anniversary).
//! Measures the impact of parallel reserve computation.
//!
//! Uses synthetic data (no file dependencies) so it runs standalone.
//!
//! Run with:
//!   cargo run -p rips-demo --release --bin alm_benchmark

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::NaiveDate;

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{
    FlexibleAssumptions, InnerLoopConfig, InnerLoopFrequency, InnerLoopValuation, PolicyOverrides,
    PolicyState, UniversalLifeProduct,
};

use insurance_core::alm::AlmParallelConfig;
use insurance_core::alm::BlockProduct;
use insurance_core::alm::{
    AlmOrchestrator, AlmRunConfig, AlmRunResult, AssetPortfolio, BlockState, EconomicScenario,
    FloorWrapped, MonthlyEconomicData, PolicyStateEntry, PriorMonthEarned, RollingAverage,
    SimpleAssetModel,
};
use rips::engine::TimingBreakdown;

const PROJECTION_MONTHS: u32 = 360;
const SEED_CREDITED_RATE: f64 = 0.04;

// ── Helpers ──────────────────────────────────────────────────────

fn build_mortality() -> MortalityAssumptionSet {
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

fn build_product(product_id: &str) -> UniversalLifeProduct {
    UniversalLifeProduct::new(product_id, 35, 500_000.0, 5_000.0)
}

fn build_economic_scenario(months: u32) -> EconomicScenario {
    let data: Vec<MonthlyEconomicData> = (0..months)
        .map(|m| MonthlyEconomicData {
            month: m,
            risk_free_rate: 0.035 + (m as f64) * 0.00005,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        })
        .collect();
    EconomicScenario { months: data }
}

fn build_blocks(
    num_blocks: usize,
    policies_per_block: usize,
    product_key: &str,
) -> Vec<BlockState> {
    (0..num_blocks)
        .map(|block_idx| {
            let block_id = format!("block_{}", block_idx);
            let policies: Vec<PolicyStateEntry> = (0..policies_per_block)
                .map(|policy_idx| {
                    let issue_age = 25 + (policy_idx % 40) as u32; // ages 25-64
                    let face = 250_000.0 + (policy_idx as f64) * 5_000.0;
                    let premium = 3_000.0 + (policy_idx as f64) * 30.0;
                    PolicyStateEntry {
                        policy_id: format!("B{}P{}", block_idx, policy_idx),
                        state: PolicyState::with_details(premium / 12.0, face, issue_age),
                        product_key: product_key.to_string(),
                        product_id: product_key.to_string(),
                        overrides: PolicyOverrides {
                            face_amount: face,
                            annual_premium: premium,
                            premium_mode: None,
                            minimum_monthly_premium: None,
                        },
                        issue_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                        vul_returns: None,
                        contract: insurance_core::alm::ContractState::None,
                    }
                })
                .collect();

            let initial_av: f64 = policies.iter().map(|p| p.state.account_value).sum();

            BlockState {
                block_id,
                asset_portfolio: AssetPortfolio::new(initial_av * 1.05),
                policies,
                credited_rates: std::collections::BTreeMap::new(),
                earned_rate_history: Vec::new(),
                credited_rate_history: Vec::new(),
                credited_rate_histories: std::collections::BTreeMap::new(),
                dividend_scales: Default::default(),
                month_results: Vec::new(),
            }
        })
        .collect()
}

fn build_asset_models(
    num_blocks: usize,
) -> HashMap<String, Box<dyn insurance_core::alm::AssetModel>> {
    (0..num_blocks)
        .map(|i| {
            (
                format!("block_{}", i),
                Box::new(SimpleAssetModel) as Box<dyn insurance_core::alm::AssetModel>,
            )
        })
        .collect()
}

fn build_strategies(
    num_blocks: usize,
) -> HashMap<String, Box<dyn insurance_core::alm::CreditedRateStrategy>> {
    (0..num_blocks)
        .map(|i| {
            let strategy: Box<dyn insurance_core::alm::CreditedRateStrategy> = match i % 3 {
                0 => Box::new(PriorMonthEarned),
                1 => Box::new(RollingAverage { window: 6 }),
                _ => Box::new(FloorWrapped {
                    inner: Box::new(PriorMonthEarned),
                    floor: 0.02,
                }),
            };
            (format!("block_{}", i), strategy)
        })
        .collect()
}

struct RunPhaseSnapshot {
    setup: Duration,
    wall: Duration,
    march: Duration,
    reconcile: Duration,
    reconciliation_drain: Duration,
    reserve_firing: Duration,
    block_month: Duration,
    liability_step: Duration,
    assurance_capture: Duration,
    teardown: Duration,
}

impl RunPhaseSnapshot {
    fn capture(setup: Duration, wall: Duration, result: &AlmRunResult) -> Self {
        Self {
            setup,
            wall,
            march: result.elapsed,
            reconcile: result.reconcile_elapsed,
            reconciliation_drain: result.reconciliation_elapsed,
            reserve_firing: result.reserve_elapsed,
            block_month: result.block_month_elapsed,
            liability_step: result.liability_step_elapsed,
            assurance_capture: result.assurance_capture_elapsed,
            teardown: Duration::ZERO,
        }
    }

    fn with_teardown(mut self, teardown: Duration) -> Self {
        self.teardown = teardown;
        self
    }

    fn reserve_share(&self) -> Duration {
        TimingBreakdown::reserve_share(self.march, self.reserve_firing, self.block_month)
    }

    fn to_timing_breakdown(&self) -> TimingBreakdown {
        TimingBreakdown {
            data_loading_ms: 0,
            setup_ms: self.setup.as_millis() as u64,
            projection_ms: self.march.as_millis() as u64,
            reserve_ms: self.reserve_share().as_millis() as u64,
            reconcile_ms: self.reconcile.as_millis() as u64,
            output_ms: 0,
            ledger_write_ms: 0,
            teardown_ms: self.teardown.as_millis() as u64,
        }
    }
}

fn emit_json_case(case: &str, snap: &RunPhaseSnapshot) {
    let payload = serde_json::json!({
        "case": case,
        "timing": snap.to_timing_breakdown(),
    });
    println!(
        "{}",
        serde_json::to_string(&payload).expect("serialize benchmark timing")
    );
}

fn print_phases(snap: &RunPhaseSnapshot) {
    println!(
        "  Phases: march {:.3?}  reconcile {:.3?}  reserve share {:.3?}  teardown {:.3?}  setup {:.3?}",
        snap.march,
        snap.reconcile,
        snap.reserve_share(),
        snap.teardown,
        snap.setup,
    );
    println!(
        "  Counters: liability {:.3?}  capture {:.3?}  reconcile-drain {:.3?}  reserves {:.3?}  block-month {:.3?}",
        snap.liability_step,
        snap.assurance_capture,
        snap.reconciliation_drain,
        snap.reserve_firing,
        snap.block_month,
    );
    println!(
        "  (liability, capture, reserves, and block-month are summed thread time; march/reconcile/teardown/setup are wall time)"
    );
}

fn print_result(
    label: &str,
    num_blocks: usize,
    policies_per_block: usize,
    projection_months: u32,
    elapsed: Duration,
) {
    let total_policies = num_blocks * policies_per_block;
    let total_policy_months = total_policies as u64 * projection_months as u64;
    println!("{}", label);
    println!(
        "  {} blocks × {} policies × {} months = {} policy-months",
        num_blocks, policies_per_block, projection_months, total_policy_months
    );
    println!("  Total time: {:.3?}", elapsed);
    println!(
        "  Per policy-month: {:.0}ns",
        elapsed.as_nanos() as f64 / total_policy_months as f64
    );
    println!(
        "  Throughput: {:.1}M policy-months/sec",
        total_policy_months as f64 / elapsed.as_secs_f64() / 1_000_000.0
    );
}

fn print_speedup(seq_elapsed: Duration, par_elapsed: Duration) {
    let speedup = seq_elapsed.as_secs_f64() / par_elapsed.as_secs_f64();
    println!(
        "  Speedup: {:.2}x ({:.3?} → {:.3?})",
        speedup, seq_elapsed, par_elapsed
    );
    println!();
}

/// Cross-validate that sequential and parallel produce identical results.
fn validate_results(seq: &AlmRunResult, par: &AlmRunResult, label: &str) {
    for (block_id, seq_results) in &seq.block_results {
        let par_results = &par.block_results[block_id];
        assert_eq!(seq_results.len(), par_results.len());
        for (s, p) in seq_results.iter().zip(par_results.iter()) {
            assert!(
                (s.total_account_value - p.total_account_value).abs() < 1e-6,
                "{} block {} month {}: AV mismatch seq={} par={}",
                label,
                block_id,
                s.month,
                s.total_account_value,
                p.total_account_value,
            );
            assert_eq!(s.policy_count, p.policy_count);
        }
    }
}

// ── Main ─────────────────────────────────────────────────────────

fn main() {
    let json_mode = std::env::args().any(|arg| arg == "--json");
    let only_outer_large = std::env::var("ALM_BENCH_ONLY").ok().as_deref() == Some("outer-large");
    if !json_mode {
        println!("===============================================================");
        println!("  RIPS -- ALM Orchestration Benchmark (Sequential vs Parallel)");
        println!("===============================================================");
        println!();
        println!("Rayon threads: {}", rayon::current_num_threads());
        if only_outer_large {
            println!("ALM_BENCH_ONLY=outer-large");
        }
        println!();
    }

    let mortality = build_mortality();
    let product_key = "UL_BENCH".to_string();
    let product = Arc::new(build_product(&product_key));

    let mut products = HashMap::new();
    products.insert(
        product_key.clone(),
        Arc::new(BlockProduct::from((*product).clone())),
    );

    let assumptions = FlexibleAssumptions::new(&mortality, SEED_CREDITED_RATE);
    let mut assumptions_by_product = HashMap::new();
    assumptions_by_product.insert(product_key.clone(), assumptions);

    let seq_orchestrator =
        AlmOrchestrator::with_parallel_config(products.clone(), AlmParallelConfig::sequential());
    let par_orchestrator = AlmOrchestrator::new(products);

    let mut scenarios: Vec<(&str, usize, usize)> = vec![
        ("Small  (10 × 100)", 10, 100),
        ("Medium (10 × 500)", 10, 500),
        ("Large  (10 × 1000)", 10, 1000),
    ];
    if only_outer_large {
        scenarios.retain(|(_, _, policies)| *policies == 1000);
    }

    for (label, num_blocks, policies_per_block) in &scenarios {
        let asset_models = build_asset_models(*num_blocks);
        let strategies = build_strategies(*num_blocks);
        let config = AlmRunConfig {
            projection_months: PROJECTION_MONTHS,
            seed_credited_rate: SEED_CREDITED_RATE,
            economic_scenario: build_economic_scenario(PROJECTION_MONTHS),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        };

        // Warm-up (both paths)
        let warmup_config = AlmRunConfig {
            projection_months: 12,
            seed_credited_rate: SEED_CREDITED_RATE,
            economic_scenario: build_economic_scenario(12),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        };
        let mut warmup_blocks = build_blocks(*num_blocks, *policies_per_block, &product_key);
        let _ = seq_orchestrator.run(
            &mut warmup_blocks,
            &warmup_config,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            None,
            None,
        );
        let mut warmup_blocks = build_blocks(*num_blocks, *policies_per_block, &product_key);
        let _ = par_orchestrator.run(
            &mut warmup_blocks,
            &warmup_config,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            None,
            None,
        );

        // Sequential
        let setup_seq_start = Instant::now();
        let mut blocks_seq = build_blocks(*num_blocks, *policies_per_block, &product_key);
        let setup_seq = setup_seq_start.elapsed();
        let now = Instant::now();
        let result_seq = seq_orchestrator.run(
            &mut blocks_seq,
            &config,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            None,
            None,
        );
        let elapsed_seq = now.elapsed();

        // Parallel
        let setup_par_start = Instant::now();
        let mut blocks_par = build_blocks(*num_blocks, *policies_per_block, &product_key);
        let setup_par = setup_par_start.elapsed();
        let now = Instant::now();
        let result_par = par_orchestrator.run(
            &mut blocks_par,
            &config,
            &asset_models,
            &strategies,
            &assumptions_by_product,
            None,
            None,
        );
        let elapsed_par = now.elapsed();

        // Cross-validate before dropping results
        validate_results(&result_seq, &result_par, label);
        assert_eq!(result_seq.block_results.len(), *num_blocks);
        assert_eq!(result_par.block_results.len(), *num_blocks);

        let snap_seq = RunPhaseSnapshot::capture(setup_seq, elapsed_seq, &result_seq);
        let snap_par = RunPhaseSnapshot::capture(setup_par, elapsed_par, &result_par);

        let teardown_seq_start = Instant::now();
        drop(result_seq);
        drop(blocks_seq);
        let snap_seq = snap_seq.with_teardown(teardown_seq_start.elapsed());

        let teardown_par_start = Instant::now();
        drop(result_par);
        drop(blocks_par);
        let snap_par = snap_par.with_teardown(teardown_par_start.elapsed());

        if json_mode {
            emit_json_case(&format!("{} — seq", label), &snap_seq);
            emit_json_case(&format!("{} — par", label), &snap_par);
        } else {
            let seq_label = format!("{} — Sequential", label);
            print_result(
                &seq_label,
                *num_blocks,
                *policies_per_block,
                PROJECTION_MONTHS,
                snap_seq.wall,
            );
            print_phases(&snap_seq);
            println!();

            let par_label = format!("{} — Parallel", label);
            print_result(
                &par_label,
                *num_blocks,
                *policies_per_block,
                PROJECTION_MONTHS,
                snap_par.wall,
            );
            print_phases(&snap_par);
            print_speedup(snap_seq.wall, snap_par.wall);
        }
    }

    if !json_mode {
        println!("PASS: All cross-validations passed (sequential == parallel)");
        println!();
    }
    if only_outer_large {
        return;
    }

    // ══════════════════════════════════════════════════════════════
    // Part 2: With Inner-Loop Reserves (Annual and Monthly)
    // ══════════════════════════════════════════════════════════════

    let reserve_frequencies: Vec<(&str, InnerLoopFrequency, u32)> = vec![
        ("Annual", InnerLoopFrequency::Annual, 120),   // 10 years
        ("Monthly", InnerLoopFrequency::Monthly, 120), // 10 years
    ];

    let reserve_scales: Vec<(&str, usize, usize)> = vec![
        ("Small  (10 × 100)", 10, 100),
        ("Medium (10 × 500)", 10, 500),
        ("Large  (10 × 1000)", 10, 1000),
    ];

    for (freq_label, frequency, reserve_months) in &reserve_frequencies {
        if !json_mode {
            println!("===============================================================");
            println!(
                "  Part 2{}: With {} Inner-Loop Reserves ({} months)",
                if *freq_label == "Monthly" { "b" } else { "a" },
                freq_label,
                reserve_months,
            );
            println!("===============================================================");
            println!();
        }

        for (label, num_blocks, policies_per_block) in &reserve_scales {
            let asset_models = build_asset_models(*num_blocks);
            let strategies = build_strategies(*num_blocks);
            let config = AlmRunConfig {
                projection_months: *reserve_months,
                seed_credited_rate: SEED_CREDITED_RATE,
                economic_scenario: build_economic_scenario(*reserve_months),
                projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            };

            // Sequential
            let setup_seq_start = Instant::now();
            let seq_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(360);
            let mut inner_configs_seq = HashMap::new();
            inner_configs_seq.insert(
                product_key.clone(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "statutory".to_string(),
                        assumptions: seq_assumptions,
                        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                        premium_per_payment: None,
                        floor_at_zero: true,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    }],
                    frequency: frequency.clone(),
                    stochastic: None,
                },
            );
            let mut blocks_seq = build_blocks(*num_blocks, *policies_per_block, &product_key);
            let setup_seq = setup_seq_start.elapsed();
            let now = Instant::now();
            let result_seq = seq_orchestrator.run(
                &mut blocks_seq,
                &config,
                &asset_models,
                &strategies,
                &assumptions_by_product,
                Some(&inner_configs_seq),
                None,
            );
            let elapsed_seq = now.elapsed();

            // Parallel
            let setup_par_start = Instant::now();
            let par_assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(360);
            let mut inner_configs_par = HashMap::new();
            inner_configs_par.insert(
                product_key.clone(),
                InnerLoopConfig {
                    valuations: vec![InnerLoopValuation {
                        basis_name: "statutory".to_string(),
                        assumptions: par_assumptions,
                        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                        premium_per_payment: None,
                        floor_at_zero: true,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    }],
                    frequency: frequency.clone(),
                    stochastic: None,
                },
            );
            let mut blocks_par = build_blocks(*num_blocks, *policies_per_block, &product_key);
            let setup_par = setup_par_start.elapsed();
            let now = Instant::now();
            let result_par = par_orchestrator.run(
                &mut blocks_par,
                &config,
                &asset_models,
                &strategies,
                &assumptions_by_product,
                Some(&inner_configs_par),
                None,
            );
            let elapsed_par = now.elapsed();

            // Cross-validate reserves match before dropping results
            for (block_id, seq_results) in &result_seq.block_results {
                let par_results = &result_par.block_results[block_id];
                for (s, p) in seq_results.iter().zip(par_results.iter()) {
                    assert!(
                        (s.total_account_value - p.total_account_value).abs() < 1e-6,
                        "{} {} bench {} block {} month {}: AV mismatch",
                        freq_label,
                        label,
                        block_id,
                        s.month,
                        p.month,
                    );
                    for (basis, s_reserve) in &s.total_reserves {
                        let p_reserve = p.total_reserves.get(basis).unwrap_or(&0.0);
                        assert!(
                            (s_reserve - p_reserve).abs() < 1e-4,
                            "{} {} block {} month {} {}: seq={} par={}",
                            freq_label,
                            label,
                            block_id,
                            s.month,
                            basis,
                            s_reserve,
                            p_reserve,
                        );
                    }
                }
            }

            // Capture spot-check data before dropping results
            let spot_check = if *policies_per_block == 1000 {
                let seq_m12 = &result_seq.block_results["block_0"][12];
                seq_m12
                    .total_reserves
                    .get("statutory")
                    .map(|&statutory| (statutory, seq_m12.policy_count))
            } else {
                None
            };

            let snap_seq = RunPhaseSnapshot::capture(setup_seq, elapsed_seq, &result_seq);
            let snap_par = RunPhaseSnapshot::capture(setup_par, elapsed_par, &result_par);

            let teardown_seq_start = Instant::now();
            drop(result_seq);
            drop(blocks_seq);
            let snap_seq = snap_seq.with_teardown(teardown_seq_start.elapsed());

            let teardown_par_start = Instant::now();
            drop(result_par);
            drop(blocks_par);
            let snap_par = snap_par.with_teardown(teardown_par_start.elapsed());

            if json_mode {
                emit_json_case(
                    &format!("{} ({} reserves) — seq", label, freq_label),
                    &snap_seq,
                );
                emit_json_case(
                    &format!("{} ({} reserves) — par", label, freq_label),
                    &snap_par,
                );
            } else {
                let seq_label = format!("{} — Sequential ({} reserves)", label, freq_label);
                print_result(
                    &seq_label,
                    *num_blocks,
                    *policies_per_block,
                    *reserve_months,
                    snap_seq.wall,
                );
                print_phases(&snap_seq);
                println!();

                let par_label = format!("{} — Parallel ({} reserves)", label, freq_label);
                print_result(
                    &par_label,
                    *num_blocks,
                    *policies_per_block,
                    *reserve_months,
                    snap_par.wall,
                );
                print_phases(&snap_par);
                print_speedup(snap_seq.wall, snap_par.wall);

                if let Some((statutory, policy_count)) = spot_check {
                    println!("  --- Reserve spot-check (month 12, block_0) ---");
                    println!("  Statutory reserve: {:.2}", statutory);
                    println!("  Policies in force: {}", policy_count);
                }
            }
        }

        if !json_mode {
            println!("PASS: All {} reserve cross-validations passed", freq_label);
            println!();
        }
    }

    // ── Detailed metrics for the large scenario ──────────────────
    if !json_mode {
        println!("--- Detailed (Large Parallel) ---");
    }
    let num_blocks = 10;
    let policies_per_block = 1000;

    let asset_models = build_asset_models(num_blocks);
    let strategies = build_strategies(num_blocks);
    let setup_start = Instant::now();
    let mut blocks = build_blocks(num_blocks, policies_per_block, &product_key);
    let setup_detailed = setup_start.elapsed();
    let config = AlmRunConfig {
        projection_months: PROJECTION_MONTHS,
        seed_credited_rate: SEED_CREDITED_RATE,
        economic_scenario: build_economic_scenario(PROJECTION_MONTHS),
        projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
    };

    let now = Instant::now();
    let result = par_orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_by_product,
        None,
        None,
    );
    let elapsed = now.elapsed();
    assert_eq!(result.block_results.len(), num_blocks);

    let mut block_rows = Vec::with_capacity(num_blocks);
    let mut block_ids: Vec<&String> = result.block_results.keys().collect();
    block_ids.sort();
    for block_id in &block_ids {
        let results = &result.block_results[*block_id];
        let last = results.last().unwrap();
        block_rows.push((
            (*block_id).clone(),
            last.credited_rate,
            last.policy_count,
            last.total_account_value,
            last.ending_asset_portfolio.market_value,
        ));
    }
    let total_av: f64 = block_rows.iter().map(|r| r.3).sum();
    let total_inforce: usize = block_rows.iter().map(|r| r.2).sum();

    let snap_detailed = RunPhaseSnapshot::capture(setup_detailed, elapsed, &result);
    let teardown_start = Instant::now();
    drop(result);
    drop(blocks);
    let snap_detailed = snap_detailed.with_teardown(teardown_start.elapsed());

    if json_mode {
        emit_json_case("Detailed (Large) — par", &snap_detailed);
    } else {
        println!(
            "  {:>10} {:>10} {:>8} {:>14} {:>14}",
            "Block", "Cred Rate", "InForce", "Total AV", "Asset MV"
        );
        for (block_id, cred_rate, policy_count, av, asset_mv) in &block_rows {
            println!(
                "  {:>10} {:>9.4}% {:>8} {:>14.0} {:>14.0}",
                block_id,
                cred_rate * 100.0,
                policy_count,
                av,
                asset_mv,
            );
        }
        println!();
        println!("  Total in force: {}", total_inforce);
        println!("  Total AV: {:.0}", total_av);
        println!("  Elapsed: {:.3?}", snap_detailed.wall);
        print_phases(&snap_detailed);
    }
}
