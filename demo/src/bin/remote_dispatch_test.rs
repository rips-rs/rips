//! Remote dispatch test: send a reserve batch from this machine to a remote worker.
//!
//! Usage: cargo run -p rips-demo --bin remote_dispatch_test --release -- <worker_url>
//! Example: cargo run -p rips-demo --bin remote_dispatch_test --release -- http://192.0.2.10:9090

use std::time::Instant;

use insurance_core::alm::reserve_dispatch::{
    PolicySnapshot, RemoteDispatcher, ReserveDispatcher, partition_policies,
    populate_synthetic_asset_context,
};

fn main() {
    let worker_url = std::env::args().nth(1).unwrap_or_else(|| {
        eprintln!("Usage: remote_dispatch_test <worker_url>");
        eprintln!("Example: remote_dispatch_test http://192.0.2.10:9090");
        std::process::exit(1);
    });

    println!("================================================================");
    println!("  Remote Dispatch Test");
    println!("  Worker: {}", worker_url);
    println!("================================================================\n");

    // Health check first
    print!("Health check... ");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let health_ok = rt.block_on(async {
        match reqwest::get(format!("{}/health", worker_url)).await {
            Ok(resp) if resp.status().is_success() => {
                println!("OK");
                true
            }
            Ok(resp) => {
                println!("FAIL (status {})", resp.status());
                false
            }
            Err(e) => {
                println!("FAIL ({})", e);
                false
            }
        }
    });

    if !health_ok {
        eprintln!("\nCannot reach worker. Check:");
        eprintln!("  - Worker is running: rips-engine serve-worker --port 9090");
        eprintln!("  - Firewall allows port 9090");
        eprintln!("  - URL is correct (check VPN/firewall rules if LAN is blocked)");
        std::process::exit(1);
    }

    // Build test policies — mix of deterministic and stochastic
    let num_policies = 500;
    let policies: Vec<PolicySnapshot> = (0..num_policies)
        .map(|i| PolicySnapshot {
            policy_id: format!("P{:05}", i),
            stochastic: i < 200, // 200 stochastic, 300 deterministic
            cell_index: 0,
            input: actuarial_math::gpu::UlPolicyInputF64 {
                account_value: 5_000.0 + (i as f64) * 50.0,
                face_amount: 200_000.0,
                premium_monthly: 0.0,
                attained_age_months: 660 + (i % 30) * 12, // ages 55-84
                remaining_months: 720 - (i % 30) * 12,
                policy_month: 1,
                weight: 1.0,
                ..Default::default()
            },
        })
        .collect();

    let mut batches = partition_policies("remote_test", 0, &policies, 200, 250);
    let mortality_table = rips_demo::synthetic_mortality_table();
    for b in &mut batches {
        b.mortality_table = mortality_table.clone();
    }
    populate_synthetic_asset_context(&mut batches);

    println!(
        "\nDispatching {} batches ({} policies) to {}",
        batches.len(),
        num_policies,
        worker_url
    );
    for b in &batches {
        println!(
            "  {} → {} policies (stochastic={})",
            b.batch_id,
            b.policies.len(),
            b.requires_stochastic
        );
    }

    // Send to remote worker
    let dispatcher = RemoteDispatcher::new(vec![worker_url.clone()]);

    println!("\nSending...");
    let start = Instant::now();
    let results = dispatcher.dispatch(batches);
    let elapsed = start.elapsed();

    println!(
        "\nResults ({:.0}ms round-trip):",
        elapsed.as_secs_f64() * 1000.0
    );
    println!("  Batches returned: {}", results.len());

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
            "  {} → {} reserves, ${:.2} total, {:.1}ms, gpu={}",
            r.batch_id,
            count,
            value,
            r.elapsed.as_secs_f64() * 1000.0,
            r.used_gpu,
        );
        total_reserves += count;
        total_value += value;
    }

    println!("\nSummary:");
    println!("  Total reserves computed: {}", total_reserves);
    println!("  Total reserve value: ${:.2}", total_value);
    println!(
        "  Average per policy: ${:.2}",
        total_value / total_reserves.max(1) as f64
    );
    println!("  Round-trip time: {:.0}ms", elapsed.as_secs_f64() * 1000.0);
    println!(
        "  Effective throughput: {:.0} policies/sec",
        num_policies as f64 / elapsed.as_secs_f64()
    );
    println!("\n================================================================");
}
