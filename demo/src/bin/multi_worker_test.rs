//! Multi-worker dispatch test: distribute reserve batches across multiple workers.
//!
//! Usage: cargo run -p rips-demo --bin multi_worker_test --release -- <url1> <url2> [url3...]
//! Example: cargo run -p rips-demo --bin multi_worker_test --release -- \
//!   http://192.0.2.10:9090 http://192.0.2.11:9090

use std::time::Instant;

use insurance_core::alm::reserve_dispatch::{
    PolicySnapshot, RemoteDispatcher, ReserveDispatcher, partition_policies,
    populate_synthetic_asset_context,
};

fn main() {
    let urls: Vec<String> = std::env::args().skip(1).collect();
    if urls.is_empty() {
        eprintln!("Usage: multi_worker_test <worker_url_1> <worker_url_2> [...]");
        std::process::exit(1);
    }

    println!("================================================================");
    println!("  Multi-Worker Dispatch Test");
    println!("  Workers: {}", urls.len());
    for (i, url) in urls.iter().enumerate() {
        println!("    [{}] {}", i, url);
    }
    println!("================================================================\n");

    // Health check all workers
    let rt = tokio::runtime::Runtime::new().unwrap();
    for url in &urls {
        print!("Health check {}... ", url);
        let ok = rt.block_on(async {
            reqwest::get(format!("{}/health", url))
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false)
        });
        if ok {
            println!("OK");
        } else {
            println!("FAIL");
            std::process::exit(1);
        }
    }

    // Larger workload: 2000 policies, heavy stochastic
    let num_policies = 2000;
    let policies: Vec<PolicySnapshot> = (0..num_policies)
        .map(|i| PolicySnapshot {
            policy_id: format!("P{:05}", i),
            stochastic: i < 1200, // 60% stochastic
            cell_index: 0,
            input: actuarial_math::gpu::UlPolicyInputF64 {
                account_value: 5_000.0 + (i as f64) * 25.0,
                face_amount: 200_000.0,
                premium_monthly: 0.0,
                attained_age_months: 660 + (i % 30) * 12,
                remaining_months: 720 - (i % 30) * 12,
                policy_month: 1,
                weight: 1.0,
                ..Default::default()
            },
        })
        .collect();

    // Smaller batch size to get more batches for distribution
    let mut batches = partition_policies("multi_test", 0, &policies, 200, 500);
    let mortality_table = rips_demo::synthetic_mortality_table();
    for b in &mut batches {
        b.mortality_table = mortality_table.clone();
    }
    populate_synthetic_asset_context(&mut batches);
    let det_batches = batches.iter().filter(|b| !b.requires_stochastic).count();
    let stoch_batches = batches.iter().filter(|b| b.requires_stochastic).count();

    println!(
        "\nDispatching {} batches ({} det + {} stoch) across {} workers ({} policies)",
        batches.len(),
        det_batches,
        stoch_batches,
        urls.len(),
        num_policies
    );

    // Dispatch with round-robin across workers
    let dispatcher = RemoteDispatcher::new(urls.clone());

    let start = Instant::now();
    let results = dispatcher.dispatch(batches);
    let elapsed = start.elapsed();

    // Results
    println!("\nResults ({:.0}ms total):", elapsed.as_secs_f64() * 1000.0);

    let mut total_reserves = 0usize;
    let mut total_value = 0.0f64;

    for r in &results {
        let count: usize = r.policy_reserves.values().map(|v| v.len()).sum();
        let value: f64 = r
            .policy_reserves
            .values()
            .flat_map(|v| v.iter())
            .map(|(_, r)| r)
            .sum();
        println!(
            "  {} → {} reserves, ${:.0}, {:.1}ms",
            r.batch_id,
            count,
            value,
            r.elapsed.as_secs_f64() * 1000.0,
        );
        total_reserves += count;
        total_value += value;
    }

    println!("\nSummary:");
    println!("  Workers: {}", urls.len());
    println!("  Total policies: {}", num_policies);
    println!("  Total reserves: {}", total_reserves);
    println!("  Total value: ${:.2}", total_value);
    println!(
        "  Average per policy: ${:.2}",
        total_value / total_reserves.max(1) as f64
    );
    println!("  Total time: {:.0}ms", elapsed.as_secs_f64() * 1000.0);
    println!(
        "  Effective throughput: {:.0} policies/sec",
        num_policies as f64 / elapsed.as_secs_f64()
    );
    println!(
        "  Per-worker average: {:.0} policies/sec",
        num_policies as f64 / elapsed.as_secs_f64() / urls.len() as f64
    );
    println!("\n================================================================");
}
