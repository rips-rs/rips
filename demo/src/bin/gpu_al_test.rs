//! GPU A/L stochastic inner-loop reserve test.
//!
//! Runs a roll-forward asset model through CIR scenarios, feeds the
//! resulting credited rate paths to the GPU liability shader, and
//! reports timing breakdown and reserve statistics.
//!
//! Build with: cargo run -p rips-demo --bin gpu_al_test --release --features gpu

#[cfg(feature = "gpu")]
fn main() {
    use std::time::Instant;

    use actuarial_math::gpu::{
        GpuAlInnerLoopConfig, GpuInnerLoopConfig, GpuPolicyInput,
        al_rate_paths::{AlRatePathConfig, CreditedRateStrategyType, RollForwardPortfolio},
        run_gpu_al_inner_loop,
    };
    use actuarial_math::scenario::{CirFactorParams, ScenarioConfig};

    println!("================================================================");
    println!("  GPU A/L Stochastic Inner Loop Test");
    println!("================================================================\n");

    // ── Configuration ────────────────────────────────────────────
    let num_policies = 500;
    let num_scenarios = 1_000;
    let max_months = 600; // 50-year projection to maturity

    // ── Build test policies ──────────────────────────────────────
    let policies: Vec<GpuPolicyInput> = (0..num_policies)
        .map(|i| {
            let age = 45 + (i % 40) as u32; // ages 45-84
            let face = 250_000.0 + (i as f32) * 200.0;
            let av = face * (0.15 + (i as f32) * 0.0005); // 15%-40% funded
            let monthly_premium = face * 0.0004; // ~$100/mo per $250K
            GpuPolicyInput {
                account_value: av,
                face_amount: face,
                premium_monthly: monthly_premium,
                attained_age_months: age * 12,
                remaining_months: (121u32).saturating_sub(age) * 12,
                policy_month: (age - 30) * 12, // assume issued at age 30
                weight: 1.0,
                ..Default::default()
            }
        })
        .collect();

    println!("Policies: {} (ages 45-84)", num_policies);
    println!("Scenarios: {} CIR stochastic paths", num_scenarios);
    println!("Max months: {} (to maturity)", max_months);
    println!(
        "Total (policy x scenario) pairs: {}",
        num_policies * num_scenarios
    );
    println!(
        "Total policy-months: {:.1}M",
        num_policies as f64 * num_scenarios as f64 * max_months as f64 / 1e6,
    );

    // ── Build mortality table ────────────────────────────────────
    let mut mortality_table = vec![0.0f32; 1440];
    for age_month in 0..1440u32 {
        let age_years = age_month as f32 / 12.0;
        let annual_qx = 0.0005 * (1.1f32).powf(age_years / 10.0);
        mortality_table[age_month as usize] = (1.0 - (1.0 - annual_qx).powf(1.0 / 12.0)).min(1.0);
    }

    // ── Build lapse table ─────────────────────────────────────────
    // Duration-based: high early (shock lapse), declining over time
    let mut lapse_table = vec![0.0f32; 720]; // 60 years
    for dur_month in 0..720u32 {
        let policy_year = dur_month / 12 + 1;
        let annual_lapse = match policy_year {
            1 => 0.10,      // 10% year 1
            2 => 0.08,      // 8% year 2
            3..=5 => 0.05,  // 5% years 3-5
            6..=10 => 0.03, // 3% years 6-10
            _ => 0.02,      // 2% ultimate
        };
        lapse_table[dur_month as usize] =
            (1.0 - (1.0 - annual_lapse as f32).powf(1.0 / 12.0)).min(1.0);
    }

    // ── Portfolio (roll-forward) ─────────────────────────────────
    let portfolio = RollForwardPortfolio {
        total_par: 50_000_000.0,     // $50M bond portfolio
        weighted_avg_coupon: 0.045,  // 4.5% WAC
        weighted_avg_maturity: 84.0, // 7-year WAM
        cash: 2_000_000.0,           // $2M cash
        mbs_fraction: 0.20,          // 20% MBS
        credit_spread: 0.01,         // 100bps spread
        cash_target_fraction: 0.03,  // 3% cash target
    };

    println!("\nPortfolio:");
    println!("  Total par: ${:.0}M", portfolio.total_par / 1e6);
    println!("  WAC: {:.2}%", portfolio.weighted_avg_coupon * 100.0);
    println!("  WAM: {:.0} months", portfolio.weighted_avg_maturity);
    println!("  Cash: ${:.0}K", portfolio.cash / 1e3);
    println!("  MBS fraction: {:.0}%", portfolio.mbs_fraction * 100.0);

    // ── CIR Scenario Config ─────────────────────────────────────
    let scenario_config = ScenarioConfig {
        factors: [
            CirFactorParams {
                kappa: 0.1,
                theta: 0.03,
                sigma: 0.02,
            },
            CirFactorParams {
                kappa: 0.5,
                theta: 0.01,
                sigma: 0.01,
            },
            CirFactorParams {
                kappa: 1.0,
                theta: 0.005,
                sigma: 0.005,
            },
        ],
        correlation: [[1.0, 0.3, 0.1], [0.3, 1.0, 0.2], [0.1, 0.2, 1.0]],
        initial_factors: [0.035, 0.008, 0.003],
        equity: None,
        asset_classes: None,
        credit_spread: 0.01,
        projection_months: max_months as u32,
        num_scenarios: num_scenarios as u32,
        seed: 42,
        tenors: vec![3, 6, 12, 24, 60, 120, 240, 360],
        floor: Default::default(),
        mean_reversion: None,
        curve_construction: Default::default(),
        credit: None,
        measure: Default::default(),
    };

    // ── Test multiple credited rate strategies ───────────────────
    let strategies: Vec<(&str, CreditedRateStrategyType)> = vec![
        (
            "PriorMonthEarned",
            CreditedRateStrategyType::PriorMonthEarned,
        ),
        (
            "RollingAvg(12)",
            CreditedRateStrategyType::RollingAverage { window: 12 },
        ),
        (
            "IndexLinked(+50bp)",
            CreditedRateStrategyType::IndexLinked { spread: 0.005 },
        ),
        (
            "PeriodicReset(Q)",
            CreditedRateStrategyType::PeriodicReset {
                lookback_months: 3,
                reset_interval: 3,
            },
        ),
    ];

    let overall_start = Instant::now();

    for (name, strategy) in &strategies {
        println!("\n--- Strategy: {} ---\n", name);

        let al_config = GpuAlInnerLoopConfig {
            base: GpuInnerLoopConfig {
                num_scenarios: num_scenarios as u32,
                max_months: max_months as u32,
                discount_rate: 0.045,
                corridor_factor: 1.0,
                expense_rate_monthly: 0.001,
                cte_level: 0.70,
                allow_cpu_fallback: true,
                cpu_threshold: 100_000,
                ..Default::default()
            },
            rate_path_config: AlRatePathConfig {
                portfolio: portfolio.clone(),
                credited_rate_strategy: strategy.clone(),
                estimated_net_cash_flow: 50_000.0, // $50K/mo net inflow
                runoff_factor: 0.998,
            },
            scenario_config: scenario_config.clone(),
            initial_factors: [0.035, 0.008, 0.003],
            capture_diagnostics: true,
        };

        let start = Instant::now();
        let result = run_gpu_al_inner_loop(&policies, &mortality_table, &lapse_table, &al_config)
            .expect("A/L GPU failed");
        let total = start.elapsed();

        // Results
        println!(
            "  Backend: {}",
            if result.reserve.used_gpu {
                "GPU"
            } else {
                "CPU (fallback)"
            }
        );
        println!("  Timing:");
        println!(
            "    Scenario gen:   {:>7.1}ms",
            result.scenario_gen_elapsed.as_secs_f64() * 1000.0
        );
        println!(
            "    Rate paths:     {:>7.1}ms",
            result.rate_path_elapsed.as_secs_f64() * 1000.0
        );
        println!(
            "    GPU/CPU inner:  {:>7.1}ms",
            result.reserve.gpu_elapsed.as_secs_f64() * 1000.0
        );
        println!(
            "    Total:          {:>7.1}ms",
            total.as_secs_f64() * 1000.0
        );

        println!("  Reserves (aggregate contract):");
        println!("    Starting assets: ${:.2}", result.starting_assets);
        println!(
            "    Stochastic reserve CTE(70): ${:.2}",
            result.reserve.stochastic_reserve
        );
        println!(
            "    Biting scenarios: {} of {}",
            result.reserve.biting_scenarios.len(),
            result.reserve.num_scenarios
        );
        println!(
            "    Avg allocated per policy: ${:.2}",
            result.reserve.stochastic_reserve / result.reserve.num_policies as f64
        );

        // Distribution of the AV pro-rata allocation
        let mut sorted = result.reserve.allocated_policy_reserves.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let n = sorted.len();
        if n > 0 {
            println!("    Distribution:");
            println!("      Min:    ${:.2}", sorted[0]);
            println!("      P25:    ${:.2}", sorted[n / 4]);
            println!("      Median: ${:.2}", sorted[n / 2]);
            println!("      P75:    ${:.2}", sorted[3 * n / 4]);
            println!("      Max:    ${:.2}", sorted[n - 1]);
        }

        // Asset diagnostics
        if let Some(ref diags) = result.asset_diagnostics {
            let mut terminal_values: Vec<f64> = diags.iter().map(|d| d.terminal_value).collect();
            terminal_values.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let nd = terminal_values.len();
            if nd > 0 {
                println!("  Asset Diagnostics ({} scenarios):", nd);
                println!("    Terminal portfolio (min): ${:.0}", terminal_values[0]);
                println!(
                    "    Terminal portfolio (med): ${:.0}",
                    terminal_values[nd / 2]
                );
                println!(
                    "    Terminal portfolio (max): ${:.0}",
                    terminal_values[nd - 1]
                );

                let avg_wac: f64 = diags.iter().map(|d| d.terminal_wac).sum::<f64>() / nd as f64;
                println!("    Avg terminal WAC: {:.3}%", avg_wac * 100.0);
            }
        }

        // Throughput
        let policy_months = num_policies as f64 * num_scenarios as f64 * max_months as f64;
        let throughput = policy_months / result.reserve.gpu_elapsed.as_secs_f64();
        println!("  Throughput: {:.0}M policy-months/sec", throughput / 1e6);
    }

    println!(
        "\n\nTotal time for all strategies: {:.1}ms",
        overall_start.elapsed().as_secs_f64() * 1000.0
    );
    println!("================================================================");
}

#[cfg(not(feature = "gpu"))]
fn main() {
    println!("GPU A/L test requires the 'gpu' feature.");
    println!("Run with: cargo run -p rips-demo --bin gpu_al_test --release --features gpu");
}
