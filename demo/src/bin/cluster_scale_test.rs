//! Large-scale distributed reserve computation test.
//!
//! Runs 50K policies across a GPU worker cluster with live progress output.
//! Simulates a realistic VM-20 stochastic reserve workload.
//!
//! Usage: cargo run -p rips-demo --bin cluster_scale_test --release -- <url1> <url2> [...]

use std::time::Instant;

use insurance_core::alm::reserve_dispatch::{
    PolicySnapshot, RemoteDispatcher, ReserveDispatcher, partition_policies,
    populate_synthetic_asset_context,
};

fn main() {
    let urls: Vec<String> = std::env::args().skip(1).collect();
    if urls.is_empty() {
        eprintln!("Usage: cluster_scale_test <worker_url_1> [worker_url_2] [...]");
        std::process::exit(1);
    }

    let num_policies = 50_000;
    let stochastic_pct = 0.30; // 30% need stochastic reserves
    let num_stochastic = (num_policies as f64 * stochastic_pct) as usize;
    let num_deterministic = num_policies - num_stochastic;
    let batch_size = 2_500;

    println!("================================================================");
    println!("  Cluster Scale Test: {} Policies", num_policies);
    println!("================================================================");
    println!();
    println!("  Workers:       {}", urls.len());
    for url in &urls {
        println!("                 {}", url);
    }
    println!("  Policies:      {} total", num_policies);
    println!(
        "  Deterministic: {} ({:.0}%)",
        num_deterministic,
        (1.0 - stochastic_pct) * 100.0
    );
    println!(
        "  Stochastic:    {} ({:.0}%, 200 scenarios each)",
        num_stochastic,
        stochastic_pct * 100.0
    );
    println!("  Batch size:    {}", batch_size);
    println!();

    // Health check
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut live_workers = Vec::new();
    for url in &urls {
        let ok = rt.block_on(async {
            reqwest::get(format!("{}/health", url))
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false)
        });
        if ok {
            println!("  [OK] {}", url);
            live_workers.push(url.clone());
        } else {
            println!("  [FAIL] {} — skipping", url);
        }
    }

    if live_workers.is_empty() {
        eprintln!("\nNo workers available. Exiting.");
        std::process::exit(1);
    }
    println!("\n  Active workers: {}", live_workers.len());

    // Build policies
    print!("\nBuilding {} policies... ", num_policies);
    let build_start = Instant::now();
    let policies: Vec<PolicySnapshot> = (0..num_policies)
        .map(|i| {
            let age_offset = i % 45; // ages 40-84
            PolicySnapshot {
                policy_id: format!("P{:06}", i),
                stochastic: i < num_stochastic,
                cell_index: 0,
                input: actuarial_math::gpu::UlPolicyInputF64 {
                    account_value: 3_000.0 + (i as f64) * 10.0,
                    face_amount: 150_000.0 + (i % 100) as f64 * 1_000.0,
                    premium_monthly: 0.0, // paid-up for reserve stress
                    attained_age_months: (40 + age_offset as u32) * 12,
                    remaining_months: (121 - 40 - age_offset as u32) * 12,
                    policy_month: 1,
                    weight: 1.0,
                    ..Default::default()
                },
            }
        })
        .collect();
    println!("{:.0}ms", build_start.elapsed().as_secs_f64() * 1000.0);

    // Partition into batches
    print!("Partitioning into batches... ");
    let mut batches = partition_policies("scale_test", 0, &policies, 200, batch_size);
    let mortality_table = rips_demo::synthetic_mortality_table();
    for b in &mut batches {
        b.mortality_table = mortality_table.clone();
    }
    populate_synthetic_asset_context(&mut batches);
    let det_batches = batches.iter().filter(|b| !b.requires_stochastic).count();
    let stoch_batches = batches.iter().filter(|b| b.requires_stochastic).count();
    println!(
        "{} batches ({} det + {} stoch)",
        batches.len(),
        det_batches,
        stoch_batches
    );

    // Dispatch
    let dispatcher = RemoteDispatcher::new(live_workers.clone());

    println!("\n--- Dispatching to {} workers ---\n", live_workers.len());

    let dispatch_start = Instant::now();
    let results = dispatcher.dispatch(batches);
    let dispatch_elapsed = dispatch_start.elapsed();

    // Results
    println!("--- Complete ---\n");

    let mut total_reserves = 0usize;
    let mut total_value = 0.0f64;
    let mut det_time = 0.0f64;
    let mut stoch_time = 0.0f64;

    for r in &results {
        let count: usize = r.policy_reserves.values().map(|v| v.len()).sum();
        let value: f64 = r
            .policy_reserves
            .values()
            .flat_map(|v| v.iter())
            .map(|(_, r)| r)
            .sum();
        let is_stoch = r.batch_id.contains("stoch");
        if is_stoch {
            stoch_time += r.elapsed.as_secs_f64();
        } else {
            det_time += r.elapsed.as_secs_f64();
        }
        total_reserves += count;
        total_value += value;
    }

    println!("================================================================");
    println!("  RESULTS");
    println!("================================================================");
    println!();
    println!("  Policies processed:   {}", num_policies);
    println!("  Reserves computed:    {}", total_reserves);
    println!(
        "  Batches completed:    {} / {}",
        results.len(),
        det_batches + stoch_batches
    );
    println!();
    println!("  Total reserve value:  ${:.2}", total_value);
    println!(
        "  Average per policy:   ${:.2}",
        total_value / num_policies as f64
    );
    println!();
    println!(
        "  Wall-clock time:      {:.0}ms",
        dispatch_elapsed.as_secs_f64() * 1000.0
    );
    println!(
        "  Deterministic time:   {:.1}ms (sum across batches)",
        det_time * 1000.0
    );
    println!(
        "  Stochastic time:      {:.1}ms (sum across batches)",
        stoch_time * 1000.0
    );
    println!();
    println!(
        "  Throughput:           {:.0} policies/sec",
        num_policies as f64 / dispatch_elapsed.as_secs_f64()
    );
    println!(
        "  Per worker:           {:.0} policies/sec",
        num_policies as f64 / dispatch_elapsed.as_secs_f64() / live_workers.len() as f64
    );

    // Extrapolation
    let per_valuation = dispatch_elapsed.as_secs_f64();
    let vm20_dates = 30;
    let vm20_total = per_valuation * vm20_dates as f64;
    println!();
    println!("  --- VM-20 Projection ---");
    println!("  Per valuation date:   {:.1}s", per_valuation);
    println!(
        "  30 annual dates:      {:.1}s ({:.1} min)",
        vm20_total,
        vm20_total / 60.0
    );
    println!(
        "  100K policies (2x):   ~{:.1}s ({:.1} min)",
        vm20_total * 2.0,
        vm20_total * 2.0 / 60.0
    );
    println!();
    println!("================================================================");
}
