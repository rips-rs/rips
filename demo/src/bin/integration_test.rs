//! End-to-end integration test: N-PORT portfolio + 100K policies + quarterly credited rate.
//!
//! Loads the Vanguard Total Bond Market sample portfolio from N-PORT data,
//! scales it to match the 100K policy inforce, and runs a 24-month ALM
//! projection with:
//! - Earned rate from the real bond/MBS portfolio
//! - Quarterly credited rate reset = trailing 12-month earned rate average
//! - Credit spreads graded from current to ultimate over 60 months
//!
//! This validates the full pipeline: holdings → classified portfolio (bonds + MBS) →
//! credit spreads → ALM monthly loop → portfolio-driven earned rate → quarterly
//! credited rate → liability projection → results.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use chrono::NaiveDate;

use actuarial_math::ProjectionBasis;
use actuarial_math::common::RateTableRegistry;
use flexible_engine::product_config::{PolicyInputs, ProductConfigFile};
use flexible_engine::valuation_assumptions::ValuationAssumptionRegistry;
use flexible_engine::{
    FlexibleAssumptions, InnerLoopConfig, InnerLoopFrequency, InnerLoopValuation, PolicyOverrides,
    PolicyState,
};
use insurance_core::alm::BlockProduct;
use insurance_core::alm::{
    AlmOrchestrator, AlmParallelConfig, AlmRunConfig, AssetScalingMethod, BlockState,
    BondPortfolioAssetModel, CreditSpreadTable, EconomicScenario, GradedCreditSpreads,
    GradingMethod, HoldingsFile, MonthlyEconomicData, PeriodicReset, PolicyStateEntry,
    ScalingInput, YieldCurve, compute_scaling, scale_portfolio, us_tax_reserve,
};
use rips_demo::contracts::load_contracts;

fn main() {
    let start = Instant::now();
    let data_dir = rips_demo::resolve_data_dir();
    let projection_date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let projection_months: u32 = 24;

    println!("================================================================");
    println!("  RIPS Integration Test: N-PORT Portfolio + 100K Policies");
    println!("================================================================\n");

    // ── Load Holdings ────────────────────────────────────────────
    let holdings_path = data_dir.join("inforce/nport_sample_holdings.csv");
    let holdings_file = HoldingsFile::from_csv(&holdings_path, projection_date)
        .expect("Failed to load N-PORT holdings");
    let summary = holdings_file.summary();
    println!(
        "Holdings: {} positions, ${:.0}M par, ${:.0}M fair value",
        summary.total_holdings,
        summary.total_par / 1e6,
        summary.total_fair_value / 1e6,
    );
    println!("  Asset classes:");
    for (class, count, par) in &summary.by_asset_class {
        println!("    {}: {} holdings, ${:.0}M", class, count, par / 1e6);
    }

    let base_portfolio = holdings_file.to_portfolio();
    println!(
        "  Portfolio: {} bonds, {} MBS, {} swaps, ${:.0}K cash",
        base_portfolio.bonds.len(),
        base_portfolio.mbs.len(),
        base_portfolio.swaps.len(),
        base_portfolio.cash / 1e3,
    );

    // ── Load Credit Spreads ──────────────────────────────────────
    let current_spreads =
        CreditSpreadTable::from_csv(&data_dir.join("tables/credit_spreads/credit_spreads.csv"))
            .expect("Failed to load current spreads");
    let ultimate_spreads = CreditSpreadTable::from_csv(
        &data_dir.join("tables/credit_spreads/credit_spreads_ultimate.csv"),
    )
    .expect("Failed to load ultimate spreads");

    let graded = GradedCreditSpreads::new(
        current_spreads,
        ultimate_spreads,
        GradingMethod::Linear { grading_months: 60 },
    );
    println!(
        "\nCredit spreads: {} current curves, grading over 60 months",
        graded.current.curve_count()
    );

    // ── Load Products and Assumptions ────────────────────────────
    let tables_dir = data_dir.join("tables");
    let assumptions_dir = data_dir.join("assumptions");
    let assumptions_local_dir = data_dir.join("assumptions-local");

    let registry = RateTableRegistry::from_directory(tables_dir.to_str().unwrap())
        .expect("Failed to load rate tables");

    let mut product_config =
        ProductConfigFile::from_file(data_dir.join("products/ul_standard.toml").to_str().unwrap())
            .expect("Failed to load product config");
    let method_lib = flexible_engine::valuation_method::ValuationMethodLibrary::from_directory(
        data_dir.join("valuation-methods"),
    )
    .unwrap_or_else(|_| flexible_engine::valuation_method::ValuationMethodLibrary::empty());
    product_config
        .hydrate_with_library(&method_lib)
        .expect("Failed to resolve valuation methods");

    let assumption_registry = ValuationAssumptionRegistry::from_directories(
        assumptions_dir.to_str().unwrap(),
        assumptions_local_dir.to_str().unwrap(),
    )
    .expect("Failed to load assumptions");

    let outer_basis_cfg = product_config
        .valuation_bases
        .iter()
        .find(|b| b.name == "best_estimate")
        .expect("No best_estimate basis in product valuation_bases");
    let outer_bundle = assumption_registry
        .resolve_bundle(outer_basis_cfg.assumption_set_name(), projection_date)
        .expect("No best_estimate assumption bundle");

    let outer_mortality = flexible_engine::assumption_bundle::build_mortality_from_bundle(
        outer_bundle,
        &registry,
        &HashMap::new(),
    )
    .expect("Failed to build mortality");

    let credited_rate = outer_bundle.discount_rate();

    // ── Load Contracts (100K) ────────────────────────────────────
    let contract_path = data_dir.join("contracts/contracts_100k.csv");
    let contracts = load_contracts(&contract_path);
    println!("\nContracts: {} loaded", contracts.len());

    // ── Build Blocks ─────────────────────────────────────────────
    // Simple: one block with all policies, single product
    let product_key = "UL_M_NS_age35".to_string();
    let representative = &contracts[0];
    let product = product_config
        .build_with_registry(
            PolicyInputs {
                issue_age: representative.issue_age,
                face_amount: representative.face_amount,
                target_premium: representative.face_amount / 100.0,
                db_option: None,
                premium_mode: Some(12),
                characteristics: HashMap::from([
                    ("Gender".into(), representative.gender.clone()),
                    ("Risk_Class".into(), representative.risk_class.clone()),
                ]),
            },
            &registry,
        )
        .expect("Failed to build product");

    let coi_name = product
        .resolved_table("coi", ProjectionBasis::Current)
        .unwrap_or("coi");
    let coi_table = registry
        .resolve_with_characteristics(coi_name, &product.characteristics)
        .ok();

    let assumptions = FlexibleAssumptions::new(&outer_mortality, credited_rate)
        .with_coi_table(coi_table.unwrap())
        .with_projection_basis(ProjectionBasis::Current);

    let policies: Vec<PolicyStateEntry> = contracts
        .iter()
        .enumerate()
        .map(|(idx, c)| {
            let annual_premium = c.face_amount * 0.01;
            PolicyStateEntry {
                policy_id: format!("P{:05}", idx),
                state: PolicyState::with_details(annual_premium / 12.0, c.face_amount, c.issue_age),
                product_key: product_key.clone(),
                product_id: product_key.clone(),
                overrides: PolicyOverrides {
                    face_amount: c.face_amount,
                    annual_premium,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: projection_date,
                vul_returns: None,
                contract: insurance_core::alm::ContractState::None,
            }
        })
        .collect();

    let total_av: f64 = policies.iter().map(|p| p.state.account_value).sum();
    println!(
        "  Total AV: ${:.0}M across {} policies",
        total_av / 1e6,
        policies.len()
    );

    // ── Scale Portfolio to Match Liabilities ─────────────────────
    // For asset adequacy testing: assets = statutory reserve at time zero.
    // Since we don't have a pre-computed reserve here, use AV as a proxy
    // (in production, run a time-zero reserve calc first or use explicit amount).
    let scaling_method = AssetScalingMethod::StatutoryReserve;
    // Use AV as a proxy for statutory reserve in this demo
    let scaling_input = ScalingInput {
        statutory_reserve: Some(total_av), // proxy: reserve ≈ AV for this demo
        pv_best_estimate: None,
        total_account_value: total_av,
    };

    let scaling = compute_scaling(&scaling_method, &scaling_input, base_portfolio.market_value)
        .expect("Scaling computation failed");

    println!(
        "\nAsset scaling: {} → scale factor {:.6}x",
        scaling.description, scaling.scale_factor,
    );
    println!(
        "  Portfolio: ${:.0}M base → ${:.0}M target",
        base_portfolio.market_value / 1e6,
        scaling.target_assets / 1e6,
    );

    let scaled_portfolio = scale_portfolio(&base_portfolio, scaling.scale_factor);

    let block = BlockState {
        block_id: product_key.clone(),
        asset_portfolio: scaled_portfolio,
        policies,
        credited_rates: std::collections::BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: std::collections::BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    };

    let mut blocks = vec![block];

    // ── Build Economic Scenario ──────────────────────────────────
    let econ = build_economic_scenario(projection_months);

    let product_arc = Arc::new(product);

    // ── Build Product Registry ───────────────────────────────────
    let mut products = HashMap::new();
    products.insert(
        product_key.clone(),
        Arc::new(BlockProduct::from((*product_arc).clone())),
    );
    let product_ref = &*product_arc;

    let mut assumptions_map = HashMap::new();
    assumptions_map.insert(product_key.clone(), assumptions);

    // Asset model: bond portfolio with graded credit spreads
    let model = BondPortfolioAssetModel::new().with_credit_spreads(graded);
    let mut asset_models: HashMap<String, Box<dyn insurance_core::alm::AssetModel>> =
        HashMap::new();
    asset_models.insert(product_key.clone(), Box::new(model));

    // Credited rate: quarterly reset, trailing 12-month earned rate average
    let mut strategies: HashMap<String, Box<dyn insurance_core::alm::CreditedRateStrategy>> =
        HashMap::new();
    strategies.insert(
        product_key.clone(),
        Box::new(PeriodicReset {
            lookback_months: 12,
            reset_interval: 3,
        }),
    );

    // ── Build Inner Loop Configs (VM-20 style) ─────────────────
    //
    // VM-20 deterministic reserve components:
    //
    // 1. Net Premium Reserve (NPR): CRVM using 2017 CSO mortality,
    //    guaranteed COI, contract minimum credited rate, CRVM net premiums,
    //    no lapses. Prescribed discount rate.
    //
    // 2. Deterministic Reserve (DR): projection under moderately adverse
    //    conditions — guaranteed charges, no lapses, prescribed asset
    //    assumptions. Reserve = max(PV(benefits) - PV(net premiums), 0).
    //
    // 3. Best-estimate PV: current assumptions with premiums and lapses,
    //    discounted at a market-consistent rate. Not a VM-20 requirement
    //    but useful for economic valuation.
    //
    // For this demo we approximate:
    //  - "deterministic" basis: guaranteed charges, guaranteed minimum
    //    credited rate (contract floor), no lapses, net premium =
    //    level premium derived from guaranteed cost structure.
    //    Discount rate = prescribed (4.5% approximation).
    //  - "best_estimate" basis: current mortality/COI, current credited
    //    rate, actual premium schedule, with lapses (outer loop lapse
    //    table if available). Discount at risk-free.

    let guaranteed_coi_name = product_ref
        .resolved_table("coi", ProjectionBasis::Guaranteed)
        .or_else(|| product_ref.resolved_table("coi", ProjectionBasis::Current))
        .unwrap_or("coi");
    let guaranteed_coi = registry
        .resolve_with_characteristics(guaranteed_coi_name, &product_ref.characteristics)
        .ok();

    // -- Deterministic Reserve (VM-20 DR approximation) --
    // Guaranteed charges, contract minimum credited rate, no lapses
    let guaranteed_min_credited = 0.02; // typical contract floor: 2%
    let prescribed_discount = 0.045; // NAIC prescribed ~4.5%
    // Net premium: approximate as the level premium that funds the
    // guaranteed death benefit over the projection at the prescribed rate
    let representative_face = contracts[0].face_amount;
    let representative_premium = representative_face * 0.01; // 1% of face as proxy

    let det_assumptions = FlexibleAssumptions::new(&outer_mortality, guaranteed_min_credited)
        .with_max_months(600) // project to maturity (age 121)
        .with_projection_basis(ProjectionBasis::Guaranteed)
        .with_discount_rate(prescribed_discount);
    let det_assumptions = if let Some(coi) = guaranteed_coi {
        det_assumptions.with_coi_table(coi)
    } else {
        det_assumptions
    };
    // No lapse table → no lapses (VM-20 deterministic reserve requirement)

    // -- Best-Estimate PV --
    // Current assumptions, actual premiums, market-consistent discount
    let be_discount = 0.04; // risk-free proxy
    let be_assumptions = FlexibleAssumptions::new(&outer_mortality, credited_rate)
        .with_max_months(600)
        .with_projection_basis(ProjectionBasis::Current)
        .with_discount_rate(be_discount);
    let be_assumptions = if let Some(coi) = coi_table {
        be_assumptions.with_coi_table(coi)
    } else {
        be_assumptions
    };

    let inner_loop_configs: HashMap<String, InnerLoopConfig> = [(
        product_key.clone(),
        InnerLoopConfig {
            valuations: vec![
                InnerLoopValuation {
                    basis_name: "deterministic".to_string(),
                    assumptions: det_assumptions,
                    // DR = max(PV(benefits + charges) - PV(premiums), 0)
                    reserve_fn: Arc::new(|acc| {
                        (acc.pv_benefits + acc.pv_charges) - acc.pv_premiums
                    }),
                    // Net premium: level premium covering guaranteed costs
                    premium_per_payment: Some(representative_premium / 12.0),
                    floor_at_zero: true, // statutory reserves cannot be negative
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                },
                InnerLoopValuation {
                    basis_name: "best_estimate".to_string(),
                    assumptions: be_assumptions,
                    // PV of net liability = PV(benefits) - PV(premiums)
                    reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                    premium_per_payment: None, // actual premium from outer loop
                    floor_at_zero: false,      // can be negative (profitable)
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                },
            ],
            frequency: InnerLoopFrequency::Annual,
            stochastic: None,
        },
    )]
    .into_iter()
    .collect();

    println!("\nVM-20 style reserves:");
    println!(
        "  Deterministic: guaranteed charges, {:.1}% min credited, no lapses, {:.1}% prescribed discount",
        guaranteed_min_credited * 100.0,
        prescribed_discount * 100.0
    );
    println!(
        "  Best-estimate: current assumptions, actual premiums, {:.1}% discount",
        be_discount * 100.0
    );
    println!("  Frequency: annual");
    println!("  Derived: tax = max(92.81% × deterministic, net surrender value)");

    // ── Build Orchestrator ───────────────────────────────────────
    let mut orchestrator =
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::default());

    // Add derived reserves: tax = max(92.81% × deterministic, net surrender value)
    orchestrator.set_derived_reserves(vec![us_tax_reserve("deterministic")]);

    // Enable audit for the first policy
    let audit_policy = "P00000".to_string();
    orchestrator.set_audit_policies([audit_policy.clone()].into_iter().collect());
    println!("  Audit policy: {}", audit_policy);

    let config = AlmRunConfig {
        projection_months,
        seed_credited_rate: credited_rate,
        economic_scenario: econ,
        projection_start_date: projection_date,
    };

    // ── Run ──────────────────────────────────────────────────────
    println!(
        "\n--- Running {}-month ALM projection ---\n",
        projection_months
    );
    let run_start = Instant::now();

    let result = orchestrator.run(
        &mut blocks,
        &config,
        &asset_models,
        &strategies,
        &assumptions_map,
        Some(&inner_loop_configs),
        None,
    );

    let run_elapsed = run_start.elapsed();

    // ── Print Results ────────────────────────────────────────────
    println!("Run completed in {:.2}s\n", run_elapsed.as_secs_f64());

    for (block_id, monthly_results) in &result.block_results {
        println!("Block: {}", block_id);
        println!(
            "{:>5}  {:>12}  {:>12}  {:>12}  {:>10}  {:>10}  {:>12}  {:>12}  {:>12}  {:>8}",
            "Month",
            "Account Val",
            "Asset MV",
            "Net CF",
            "Credited",
            "Earned",
            "Det Rsv",
            "BE PV",
            "Tax Rsv",
            "Policies"
        );
        println!("{}", "-".repeat(130));

        for r in monthly_results {
            let det = r
                .total_reserves
                .get("deterministic")
                .copied()
                .unwrap_or(0.0);
            let be = r
                .total_reserves
                .get("best_estimate")
                .copied()
                .unwrap_or(0.0);
            let tax = r.total_reserves.get("tax").copied().unwrap_or(0.0);

            println!(
                "{:>5}  {:>12.0}  {:>12.0}  {:>12.0}  {:>9.2}%  {:>9.2}%  {:>12.0}  {:>12.0}  {:>12.0}  {:>8}",
                r.month,
                r.total_account_value,
                r.ending_asset_portfolio.market_value,
                r.cash_flows.net_cash_flow,
                r.credited_rate * 100.0,
                r.earned_rate * 100.0,
                det,
                be,
                tax,
                r.policy_count,
            );
        }

        // ── Portfolio Detail ───────────────────────────────────
        println!("\nPortfolio Detail:");
        println!(
            "{:>5}  {:>12}  {:>12}  {:>12}  {:>12}  {:>12}  {:>6}  {:>5}  {:>10}  {:>10}  {:>12}",
            "Month",
            "Cash",
            "Bond Par",
            "MBS Bal",
            "Book Value",
            "Market Val",
            "Bonds",
            "MBS",
            "Earned",
            "Credited",
            "Net CF"
        );
        println!("{}", "-".repeat(130));

        for r in monthly_results {
            let port = &r.ending_asset_portfolio;
            let bond_par: f64 = port.bonds.iter().map(|b| b.par_value).sum();
            let mbs_bal: f64 = port.mbs.iter().map(|m| m.current_balance).sum();

            println!(
                "{:>5}  {:>12.0}  {:>12.0}  {:>12.0}  {:>12.0}  {:>12.0}  {:>6}  {:>5}  {:>9.2}%  {:>9.2}%  {:>12.0}",
                r.month,
                port.cash,
                bond_par,
                mbs_bal,
                port.book_value,
                port.market_value,
                port.bonds.len(),
                port.mbs.len(),
                r.earned_rate * 100.0,
                r.credited_rate * 100.0,
                r.cash_flows.net_cash_flow,
            );
        }

        // Earned → Credited rate trace
        println!("\nEarned → Credited Rate Trace:");
        println!(
            "{:>5}  {:>10}  {:>10}  {:>30}",
            "Month", "Earned", "Credited", "Note"
        );
        println!("{}", "-".repeat(60));

        let mut last_credited = credited_rate;
        for r in monthly_results {
            let note = if r.month == 0 {
                "seed rate".to_string()
            } else if r.month % 3 == 0 {
                let history: Vec<f64> = monthly_results
                    .iter()
                    .take(r.month as usize)
                    .map(|m| m.earned_rate)
                    .collect();
                let n = history.len().min(12);
                if n > 0 {
                    let avg: f64 = history[history.len() - n..].iter().sum::<f64>() / n as f64;
                    format!("RESET: avg({n}mo) = {:.2}%", avg * 100.0)
                } else {
                    "RESET".to_string()
                }
            } else if (r.credited_rate - last_credited).abs() < 1e-8 {
                "hold".to_string()
            } else {
                "changed?".to_string()
            };

            println!(
                "{:>5}  {:>9.2}%  {:>9.2}%  {:>30}",
                r.month,
                r.earned_rate * 100.0,
                r.credited_rate * 100.0,
                note,
            );
            last_credited = r.credited_rate;
        }

        // Summary
        if let (Some(first), Some(last)) = (monthly_results.first(), monthly_results.last()) {
            println!("\nSummary:");
            println!(
                "  AV:      ${:.0}M → ${:.0}M",
                first.total_account_value / 1e6,
                last.total_account_value / 1e6,
            );
            println!(
                "  Assets:  ${:.0}M → ${:.0}M",
                first.ending_asset_portfolio.market_value / 1e6,
                last.ending_asset_portfolio.market_value / 1e6,
            );
            println!(
                "  MBS:     {} holdings",
                last.ending_asset_portfolio.mbs.len()
            );
            println!(
                "  Bonds:   {} holdings",
                last.ending_asset_portfolio.bonds.len()
            );
            println!("  Policies: {} → {}", first.policy_count, last.policy_count,);
        }
    }

    // ── Audit Detail: Single Policy Rollforward ────────────────
    let audit_periods = orchestrator.audit_periods.lock().unwrap();

    if let Some(periods) = audit_periods.get(&audit_policy) {
        println!("\n================================================================");
        println!("  AUDIT DETAIL: Policy {}", audit_policy);
        println!("================================================================\n");

        // Find the contract info
        let contract = &contracts[0];
        println!(
            "  Issue age: {}, Face: ${:.0}, Gender: {}, Risk class: {}",
            contract.issue_age, contract.face_amount, contract.gender, contract.risk_class
        );
        println!(
            "  Annual premium: ${:.2}, Monthly: ${:.2}",
            contract.face_amount * 0.01,
            contract.face_amount * 0.01 / 12.0
        );
        println!();

        println!(
            "{:>5}  {:>12}  {:>8}  {:>10}  {:>10}  {:>10}  {:>10}  {:>12}  {:>10}  {:>12}  {:>8}  {:>8}  {:>8}",
            "Month",
            "BOM AV",
            "Inforce",
            "Premium",
            "COI",
            "Expense",
            "Interest",
            "Death Claim",
            "Surr Ben",
            "EOM AV",
            "q(mort)",
            "q(lapse)",
            "SV"
        );
        println!("{}", "-".repeat(160));

        for p in periods.iter().take(24) {
            println!(
                "{:>5}  {:>12.2}  {:>8.6}  {:>10.2}  {:>10.2}  {:>10.2}  {:>10.2}  {:>12.2}  {:>10.2}  {:>12.2}  {:>8.6}  {:>8.6}  {:>8.2}",
                p.month,
                p.bom_account_value,
                p.bom_inforce,
                p.premium,
                p.coi_charge,
                p.expense_charges,
                p.interest_credited,
                p.death_claims,
                p.surrender_benefits,
                p.eom_account_value,
                p.mortality_rate,
                p.lapse_rate,
                p.surrender_value,
            );
        }

        // Rollforward check: BOM + premium - COI - expense + interest - death_av - lapse_av = EOM
        println!("\n  Rollforward verification (first 3 months):");
        for p in periods.iter().take(3) {
            let implied_eom = p.bom_account_value + p.premium - p.coi_charge - p.expense_charges
                + p.interest_credited
                - p.av_released_at_death
                - p.av_released_at_lapse;
            let diff = (implied_eom - p.eom_account_value).abs();
            println!(
                "    Month {}: BOM {:.2} + Prem {:.2} - COI {:.2} - Exp {:.2} + Int {:.2} - DeathAV {:.2} - LapseAV {:.2} = {:.2} (actual EOM {:.2}, diff {:.4})",
                p.month,
                p.bom_account_value,
                p.premium,
                p.coi_charge,
                p.expense_charges,
                p.interest_credited,
                p.av_released_at_death,
                p.av_released_at_lapse,
                implied_eom,
                p.eom_account_value,
                diff,
            );
        }

        if periods.len() > 24 {
            println!("\n  ... ({} total months, showing first 24)", periods.len());
        }
    } else {
        println!("\n  No audit detail collected for {}", audit_policy);
    }

    let total = start.elapsed();
    println!("\n================================================================");
    println!("  Total elapsed: {:.2}s", total.as_secs_f64());
    println!("  Diagnostics: {} total", result.diagnostics.len());
    println!("================================================================");
}

fn build_economic_scenario(months: u32) -> EconomicScenario {
    let base_tenors: Vec<(u32, f64)> = vec![
        (3, 0.0435),
        (12, 0.0410),
        (24, 0.0395),
        (60, 0.0385),
        (120, 0.0420),
        (360, 0.0465),
    ];

    let data: Vec<MonthlyEconomicData> = (0..months)
        .map(|m| {
            // Gentle rate drift: +0.5bp/month
            let drift = (m as f64) * 0.00005;
            let shifted: Vec<(u32, f64)> =
                base_tenors.iter().map(|&(t, r)| (t, r + drift)).collect();
            MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.0435 + drift,
                credit_spread: 0.01,
                yield_curve: Some(YieldCurve::new(shifted)),
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            }
        })
        .collect();
    EconomicScenario { months: data }
}
