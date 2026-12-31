//! GPU stochastic inner-loop reserve test.
//!
//! Runs a small batch of policies through the GPU compute shader
//! (or CPU fallback) to validate the pipeline works end-to-end.
//!
//! Build with: cargo run -p rips-demo --bin gpu_test --release --features gpu
//! (without --features gpu, this will use CPU-only types)

#[cfg(feature = "gpu")]
fn main() {
    if std::env::args().any(|a| a == "--matrix") {
        run_benchmark_matrix();
        return;
    }

    use std::time::Instant;

    use actuarial_math::gpu::{
        AggregateReservePaths, GpuInnerLoopConfig, GpuPolicyInput, run_gpu_inner_loop,
    };

    println!("================================================================");
    println!("  GPU Stochastic Inner Loop Test");
    println!("================================================================\n");

    // ── Build test policies ──────────────────────────────────────
    let num_policies = 1000;
    let num_scenarios = 200;
    let max_months = 360; // 30-year projection

    let policies: Vec<GpuPolicyInput> = (0..num_policies)
        .map(|i| {
            let age = 55 + (i % 30) as u32; // ages 55-84 (older block)
            let face = 200_000.0 + (i as f32) * 100.0;
            let av = face * 0.05; // low AV relative to face (underfunded)
            GpuPolicyInput {
                account_value: av,
                face_amount: face,
                premium_monthly: 0.0, // paid-up, no future premiums (worst case for reserves)
                attained_age_months: age * 12,
                remaining_months: (121 - age).min(60) * 12, // project remaining
                policy_month: (age - 35) * 12,              // assume issued at age 35
                weight: 1.0,
                ..Default::default()
            }
        })
        .collect();

    println!(
        "Policies: {} (ages 55-84, face $200K-$300K, paid-up, low AV)",
        num_policies
    );
    println!("Scenarios: {} per policy", num_scenarios);
    println!("Max months: {}", max_months);
    println!(
        "Total threads: {} ({:.1}M policy-months)",
        num_policies * num_scenarios,
        num_policies as f64 * num_scenarios as f64 * max_months as f64 / 1e6,
    );

    // ── Build scenario rates ─────────────────────────────────────
    // Simple: each scenario has a flat credited rate with random variation
    let mut scenario_rates = vec![0.0f32; num_scenarios * max_months as usize];
    for s in 0..num_scenarios {
        let base_rate = 0.003 + (s as f32) * 0.00002; // 3.6% to 4.0% annual, monthly
        for m in 0..max_months as usize {
            let drift = (m as f32) * 0.0000005;
            scenario_rates[s * max_months as usize + m] = base_rate + drift;
        }
    }
    println!(
        "Rate range: {:.2}% to {:.2}% annual",
        (0.003 + 0.0) * 1200.0,
        (0.003 + 199.0 * 0.00002 + 360.0 * 0.0000005) * 1200.0,
    );

    // ── Build mortality table ────────────────────────────────────
    // Simple Makeham-style: qx increases with age
    let mut mortality_table = vec![0.0f32; 1440]; // ages 0-119 in months
    for age_month in 0..1440u32 {
        let age_years = age_month as f32 / 12.0;
        // Monthly qx ≈ annual qx / 12
        let annual_qx = 0.0005 * (1.1f32).powf(age_years / 10.0);
        mortality_table[age_month as usize] = (annual_qx / 12.0).min(1.0);
    }
    println!(
        "Mortality: qx(35)={:.6}/mo, qx(65)={:.6}/mo, qx(90)={:.5}/mo",
        mortality_table[35 * 12],
        mortality_table[65 * 12],
        mortality_table[90 * 12],
    );

    // ── Run ──────────────────────────────────────────────────────
    let config = GpuInnerLoopConfig {
        num_scenarios: num_scenarios as u32,
        max_months: max_months as u32,
        discount_rate: 0.045,
        corridor_factor: 1.0,
        expense_rate_monthly: 0.001,
        cte_level: 0.70,
        allow_cpu_fallback: true, // allow CPU for testing
        cpu_threshold: 100_000,
        starting_assets: actuarial_math::gpvad::StartingAssets::explicit(5_000_000.0),
        ..Default::default()
    };
    // Flat earned / prescribed paths for the demo; a production run derives
    // both from its scenarios.
    let paths = AggregateReservePaths::flat(
        &scenario_rates,
        num_scenarios as u32,
        max_months as u32,
        0.045,
        config.discount_rate,
    );

    println!("\n--- Running ---\n");
    let start = Instant::now();

    let lapse_table: Vec<f32> = Vec::new(); // no lapses in basic test
    let result = run_gpu_inner_loop(&policies, &paths, &mortality_table, &lapse_table, &config)
        .expect("GPU inner loop failed");

    let total = start.elapsed();

    // ── Results ──────────────────────────────────────────────────
    println!("\nResults:");
    println!(
        "  Backend: {}",
        if result.used_gpu {
            "GPU"
        } else {
            "CPU (fallback)"
        }
    );
    println!(
        "  Execution time: {:.2}ms",
        result.gpu_elapsed.as_secs_f64() * 1000.0
    );
    println!(
        "  Total time (incl setup): {:.2}ms",
        total.as_secs_f64() * 1000.0
    );
    println!("  Policies processed: {}", result.num_policies);
    println!("  Scenarios: {}", result.num_scenarios);
    println!(
        "  Chunks: {}  tiles: {}  accumulation: {}",
        result.chunks,
        result.num_tiles,
        result.provenance.accumulation_mode.as_str()
    );
    println!(
        "  Stochastic reserve (aggregate CTE70): ${:.2}",
        result.stochastic_reserve
    );
    println!(
        "  Biting scenarios: {} of {}",
        result.biting_scenarios.len(),
        result.num_scenarios
    );
    println!(
        "  Average allocated per policy: ${:.2}",
        result.stochastic_reserve / result.num_policies as f64
    );

    // Distribution of the AV pro-rata allocation
    let mut sorted = result.allocated_policy_reserves.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = sorted.len();
    println!("\n  Allocated per-policy reserve distribution (AV pro rata):");
    println!("    Min:    ${:.2}", sorted[0]);
    println!("    P25:    ${:.2}", sorted[n / 4]);
    println!("    Median: ${:.2}", sorted[n / 2]);
    println!("    P75:    ${:.2}", sorted[3 * n / 4]);
    println!("    Max:    ${:.2}", sorted[n - 1]);

    // Throughput
    let policy_months = num_policies as f64 * num_scenarios as f64 * max_months as f64;
    let throughput = policy_months / result.gpu_elapsed.as_secs_f64();
    println!("\n  Throughput: {:.0}M policy-months/sec", throughput / 1e6);

    println!("\n================================================================");
}

#[cfg(feature = "gpu")]
fn run_benchmark_matrix() {
    use std::time::Instant;

    use actuarial_math::gpu::aggregate::run_aggregate_reserve_cpu;
    use actuarial_math::gpu::{
        AggregateReservePaths, GpuInnerLoopConfig, GpuPolicyInput, run_gpu_inner_loop,
    };

    let max_months: u32 = 360;
    let policy_counts = [100usize, 1_000, 10_000];
    let scenario_counts = [50usize, 200, 1_000];

    let mortality_table: Vec<f32> = (0..1440u32)
        .map(|age_month| {
            let age_years = age_month as f64 / 12.0;
            let annual_qx = (0.0005 + 0.00004 * (0.088 * age_years).exp()).min(1.0);
            (1.0 - (1.0 - annual_qx).powf(1.0 / 12.0)) as f32
        })
        .collect();
    let lapse_table: Vec<f32> = (0..600u32)
        .map(|m| if m < 120 { 0.005 } else { 0.0025 })
        .collect();
    let sc_table: Vec<f32> = (0..120u32)
        .map(|m| (0.10 - 0.01 * (m / 12) as f32).max(0.0))
        .collect();
    let corridor_table: Vec<f32> = (0..122u32)
        .map(|age| {
            if age <= 40 {
                2.50
            } else {
                (2.50 - 0.07 * (age - 40) as f32).max(1.05)
            }
        })
        .collect();
    let coi_table: Vec<f32> = mortality_table.iter().map(|&q| q * 1.15).collect();

    let build_policies = |n: usize| -> Vec<GpuPolicyInput> {
        (0..n)
            .map(|i| {
                let age = 40 + (i % 40) as u32;
                let face = 200_000.0 + (i % 50) as f32 * 5_000.0;
                let av = face * 0.12;
                let has_nlg = u32::from(i % 2 == 0);
                let has_loan = i % 5 == 0;
                GpuPolicyInput {
                    account_value: av,
                    face_amount: face,
                    premium_monthly: face * 0.001,
                    attained_age_months: age * 12,
                    remaining_months: (121 - age) * 12,
                    policy_month: (i % 60) as u32,
                    weight: 1.0,
                    shadow_av: if has_nlg == 1 { av * 1.1 } else { 0.0 },
                    shadow_rate_monthly: if has_nlg == 1 { 0.003 } else { 0.0 },
                    has_nlg,
                    loan_balance: if has_loan { av * 0.25 } else { 0.0 },
                    loan_rate_monthly: if has_loan { 0.0048 } else { 0.0 },
                    db_option: u32::from(i % 4 == 0),
                    expense_per_policy_monthly: 10.0,
                    expense_per_unit_monthly: 0.05,
                    premium_load_pct: 0.04,
                    guaranteed_rate_monthly: 0.002,
                    crediting_spread_monthly: 0.0005,
                    ..Default::default()
                }
            })
            .collect()
    };

    let build_paths = |num_scenarios: usize| -> AggregateReservePaths {
        let mut rates = vec![0.0f32; num_scenarios * max_months as usize];
        for s in 0..num_scenarios {
            let base = 0.0025 + (s as f32 / num_scenarios as f32) * 0.003;
            for m in 0..max_months as usize {
                rates[s * max_months as usize + m] = base + (m as f32) * 0.0000005;
            }
        }
        AggregateReservePaths::flat(&rates, num_scenarios as u32, max_months, 0.045, 0.045)
    };

    let requested_banks: u32 = {
        let mut args = std::env::args().skip(1);
        let mut val = 0u32;
        while let Some(arg) = args.next() {
            if let Some(rest) = arg.strip_prefix("--banks=") {
                val = rest.parse().expect("invalid --banks value");
            } else if arg == "--banks" {
                val = args
                    .next()
                    .expect("--banks requires an integer value")
                    .parse()
                    .expect("invalid --banks value");
            }
        }
        val
    };

    let build_config = |num_scenarios: usize, starting_assets: f64| -> GpuInnerLoopConfig {
        GpuInnerLoopConfig {
            num_scenarios: num_scenarios as u32,
            max_months,
            discount_rate: 0.045,
            corridor_factor: 1.0,
            expense_rate_monthly: 0.0005,
            cte_level: 0.70,
            allow_cpu_fallback: false,
            cpu_threshold: 0,
            starting_assets: actuarial_math::gpvad::StartingAssets::explicit(starting_assets),
            num_tiles: requested_banks,
            aux: actuarial_math::gpu::AuxTableSet {
                surrender_charge_table: sc_table.clone(),
                corridor_table: corridor_table.clone(),
                coi_table: coi_table.clone(),
                ..Default::default()
            },
            coi_discount_rate_monthly: 0.002,
            ..Default::default()
        }
    };

    // Warm up GPU pipeline (device + WGSL shader compile) and report cold-start time.
    let warm_policies = build_policies(16);
    let warm_paths = build_paths(16);
    let warm_assets: f64 = warm_policies.iter().map(|p| p.account_value as f64).sum();
    let warm_cfg = build_config(16, warm_assets);
    let t_cold = Instant::now();
    let warm = run_gpu_inner_loop(
        &warm_policies,
        &warm_paths,
        &mortality_table,
        &lapse_table,
        &warm_cfg,
    )
    .expect("GPU warmup failed");
    assert!(warm.used_gpu, "matrix benchmark requires GPU hardware");
    println!(
        "Cold GPU init + warmup (16x16): {:.2} ms\n",
        t_cold.elapsed().as_secs_f64() * 1000.0
    );

    println!(
        "| Policies | Scenarios | Pairs | Pair-Months (M) | Banks | Dispatches | GPU (ms) | CPU Rayon (ms) | GPU M pm/s | CPU M pm/s | Speedup (CPU/GPU) | CTE70 ($M) | SR Rel Diff | NCF Rel Diff |"
    );
    println!("|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");

    for &n_pol in &policy_counts {
        let policies = build_policies(n_pol);
        let starting_assets: f64 = policies.iter().map(|p| p.account_value as f64).sum();
        for &n_scen in &scenario_counts {
            let paths = build_paths(n_scen);
            let cfg = build_config(n_scen, starting_assets);
            let pairs = n_pol * n_scen;
            let pm = pairs as f64 * max_months as f64;
            let reps = if pairs >= 2_000_000 { 1 } else { 3 };

            let mut gpu_times = Vec::with_capacity(reps);
            let mut gpu_res = None;
            for _ in 0..reps {
                let t0 = Instant::now();
                let r = run_gpu_inner_loop(&policies, &paths, &mortality_table, &lapse_table, &cfg)
                    .expect("GPU run failed");
                assert!(r.used_gpu);
                gpu_times.push(t0.elapsed().as_secs_f64() * 1000.0);
                gpu_res = Some(r);
            }
            gpu_times.sort_by(|a, b| a.total_cmp(b));
            let gpu_ms = gpu_times[gpu_times.len() / 2];

            let mut cpu_times = Vec::with_capacity(reps);
            let mut cpu_res = None;
            for _ in 0..reps {
                let t0 = Instant::now();
                let r = run_aggregate_reserve_cpu(
                    &policies,
                    &paths,
                    &mortality_table,
                    &lapse_table,
                    &cfg,
                )
                .expect("CPU run failed");
                cpu_times.push(t0.elapsed().as_secs_f64() * 1000.0);
                cpu_res = Some(r);
            }
            cpu_times.sort_by(|a, b| a.total_cmp(b));
            let cpu_ms = cpu_times[cpu_times.len() / 2];

            let g_res = gpu_res.unwrap();
            let c_res = cpu_res.unwrap();
            let g_sr = g_res.stochastic_reserve;
            let c_sr = c_res.stochastic_reserve;
            assert!(
                c_sr > 0.0 && g_sr > 0.0,
                "matrix cell {n_pol}x{n_scen} reserve collapsed to zero (gpu={g_sr}, cpu={c_sr})"
            );
            let sr_rel_diff = (g_sr - c_sr).abs() / c_sr.abs().max(1.0);
            let g_ncf = g_res.aggregate_ncf.to_vec();
            let c_ncf = c_res.aggregate_ncf.to_vec();
            let ncf_abs_err: f64 = g_ncf.iter().zip(&c_ncf).map(|(g, c)| (g - c).abs()).sum();
            let ncf_abs_ref: f64 = c_ncf.iter().map(|c| c.abs()).sum();
            let ncf_rel_diff = ncf_abs_err / ncf_abs_ref.max(1.0);
            let gpu_mpm = (pm / 1e6) / (gpu_ms / 1000.0);
            let cpu_mpm = (pm / 1e6) / (cpu_ms / 1000.0);
            let speedup = cpu_ms / gpu_ms;

            println!(
                "| {n_pol} | {n_scen} | {pairs} | {:.1} | {} | {} | {gpu_ms:.2} | {cpu_ms:.2} | {gpu_mpm:.1} | {cpu_mpm:.1} | {speedup:.2}x | {:.2} | {sr_rel_diff:.2e} | {ncf_rel_diff:.2e} |",
                pm / 1e6,
                g_res.num_tiles,
                g_res.chunks,
                c_sr / 1e6,
            );
        }
    }
}

#[cfg(not(feature = "gpu"))]
fn main() {
    println!("GPU test requires the 'gpu' feature.");
    println!("Run with: cargo run -p rips-demo --bin gpu_test --release --features gpu");
}
