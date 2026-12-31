//! Diagnostic probe: run a captured wire-format `ReserveBatch` through the
//! GPU dispatch path and through an f64 replica of the non-GPU branch, and
//! print both. Temporary investigation tool for the fleet-vs-f64 reserve
//! divergence; reads the batch JSON path from `RIPS_PROBE_BATCH`.
#![cfg(feature = "gpu")]

use insurance_core::alm::reserve_dispatch::{LocalDispatcher, ReserveBatch, ReserveDispatcher};

#[test]
#[ignore = "diagnostic probe; needs RIPS_PROBE_BATCH and GPU hardware"]
fn probe_captured_batch_gpu_vs_f64() {
    let path = std::env::var("RIPS_PROBE_BATCH").expect("RIPS_PROBE_BATCH not set");
    let meta = std::fs::metadata(&path).expect("stat probe path");
    let files: Vec<std::path::PathBuf> = if meta.is_dir() {
        let mut v: Vec<_> = std::fs::read_dir(&path)
            .expect("read dir")
            .map(|e| e.expect("dir entry").path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        v.sort();
        v
    } else {
        vec![path.into()]
    };
    for file in files {
        let json = std::fs::read_to_string(&file).expect("read batch file");
        let batch: ReserveBatch = serde_json::from_str(&json).expect("parse batch");
        probe_one(batch);
    }
}

fn probe_one(batch: ReserveBatch) {
    // ── GPU path: exactly what a worker does ──
    let dispatcher = LocalDispatcher::default().with_use_gpu(true);
    let batch_id = batch.batch_id.clone();
    let results = dispatcher.dispatch(vec![batch.clone()]);
    let gpu_result = &results[0];
    let gpu_reserves = &gpu_result.policy_reserves["stochastic"];

    // ── f64 replica of the not(gpu) run_liability_phase branch ──
    let ctx = batch.asset_context.as_ref().expect("asset_context");
    let p = &batch.params;
    let mut scenario_config = ctx.scenario_template.clone();
    scenario_config.initial_factors = ctx.initial_factors;
    scenario_config.num_scenarios = batch.num_scenarios.max(1);
    scenario_config.projection_months = p.max_months;
    let generator = actuarial_math::scenario::ScenarioGenerator::new(scenario_config)
        .expect("scenario generator");
    let scenarios = generator.generate();
    let rate_config = actuarial_math::gpu::AlRatePathConfig {
        portfolio: ctx.portfolio.clone(),
        credited_rate_strategy: ctx.credited_rate_strategy.clone(),
        estimated_net_cash_flow: ctx.estimated_net_cash_flow,
        runoff_factor: ctx.runoff_factor,
    };
    let rate_paths = actuarial_math::gpu::al_rate_paths::generate_al_credited_rate_paths(
        &scenarios,
        &rate_config,
        p.max_months,
        false,
    );
    let scenario_rates = &rate_paths.credited_rates;

    let discount =
        actuarial_math::gpu::precompute_discount_factors(p.discount_rate_annual, p.max_months);
    let mortality = batch.mortality_table.clone();
    let pair_params = actuarial_math::gpu::PairProjectionParams {
        mortality_table: &mortality,
        aux: batch.aux.as_refs(),
        corridor_factor: p.corridor_factor,
        expense_rate_monthly: p.expense_rate_monthly,
        ..Default::default()
    };
    let max_m = p.max_months as usize;
    let num_scen = batch.num_scenarios.max(1) as usize;

    for (i, snap) in batch.policies.iter().enumerate() {
        let policy = &snap.input;
        let per_scenario: Vec<f64> = (0..num_scen)
            .map(|s| {
                let off = s * max_m;
                let rates = &scenario_rates[off..(off + max_m).min(scenario_rates.len())];
                actuarial_math::gpu::project_pair_reserve_f64(
                    policy,
                    rates,
                    &discount,
                    &pair_params,
                )
                .reserve
            })
            .collect();
        let f64_cte = actuarial_math::gpvad::aggregate_cte(&per_scenario, p.cte_level).cte;
        let (_, gpu_val) = &gpu_reserves[i];
        let flag = if (gpu_val - f64_cte).abs() > (1e-4 * f64_cte.abs()).max(0.10) {
            "  <<< DIVERGES"
        } else {
            ""
        };
        println!(
            "{batch_id} policy {}: GPU = {gpu_val:.4}  f64 = {f64_cte:.4}  diff = {:+.4}{flag}",
            snap.policy_id,
            gpu_val - f64_cte
        );
    }
}
