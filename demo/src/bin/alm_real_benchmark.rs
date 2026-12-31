//! ALM Benchmark with Real Data
//!
//! Runs the ALM orchestrator using production-grade data files:
//! - Product definition: `data/products/ul_standard.toml`
//! - Mortality tables: `data/tables/mortality/2024_cso/` (set directory)
//! - COI tables: `data/tables/coi/` (rate-manual set directory)
//! - Valuation assumptions: bundles under `data/assumptions/use-cases/`
//! - Contracts: `data/contracts/contracts_10k.csv`
//!
//! Contracts are grouped by (issue_age, Gender, Risk_Class) into affinity
//! blocks, each with its own product and COI-aware assumptions. The benchmark
//! compares:
//! - SimpleAssetModel vs BondPortfolioAssetModel
//! - Sequential vs parallel
//! - No reserves vs annual vs monthly inner-loop reserves
//!
//! Run with:
//!   cargo run -p rips-demo --release --bin alm_real_benchmark

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use chrono::NaiveDate;

use actuarial_math::ProjectionBasis;
use actuarial_math::common::RateTableRegistry;
use actuarial_math::mortality::MortalityAssumptionSet;
use flexible_engine::assumption_bundle::build_mortality_from_bundle;
use flexible_engine::product_config::{PolicyInputs, ProductConfigFile};
use flexible_engine::valuation_assumptions::ValuationAssumptionRegistry;
use flexible_engine::{
    FlexibleAssumptions, InnerLoopConfig, InnerLoopFrequency, PolicyOverrides, PolicyState,
    UniversalLifeProduct,
};

use insurance_core::alm::BlockProduct;
use insurance_core::alm::{
    AlmOrchestrator, AlmParallelConfig, AlmRunConfig, AlmRunResult, AssetPortfolio, BlockState,
    BondPortfolioAssetModel, EconomicScenario, MonthlyEconomicData, PolicyStateEntry,
    PriorMonthEarned, ReinvestmentAllocation, SimpleAssetModel, YieldCurve,
};
use rips_demo::contracts::{Contract, load_contracts};

// ── Contract CSV ────────────────────────────────────────────────

// ── Affinity grouping ───────────────────────────────────────────

/// Key for grouping contracts that share the same product template.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AffinityKey {
    issue_age: u32,
    gender: String,
    risk_class: String,
}

impl AffinityKey {
    fn product_key(&self) -> String {
        format!(
            "UL_{}_{}_age{}",
            self.gender, self.risk_class, self.issue_age
        )
    }
}

struct AffinityGroup {
    key: AffinityKey,
    product: UniversalLifeProduct,
    contracts: Vec<(usize, f64)>, // (original index, face_amount)
}

/// Group contracts by affinity and build one product per group.
fn build_affinity_groups(
    contracts: &[Contract],
    product_config: &ProductConfigFile,
    registry: &RateTableRegistry,
) -> Vec<AffinityGroup> {
    let mut groups: HashMap<AffinityKey, Vec<(usize, f64)>> = HashMap::new();

    for (i, c) in contracts.iter().enumerate() {
        let key = AffinityKey {
            issue_age: c.issue_age,
            gender: c.gender.clone(),
            risk_class: c.risk_class.clone(),
        };
        groups.entry(key).or_default().push((i, c.face_amount));
    }

    let mut result: Vec<AffinityGroup> = groups
        .into_iter()
        .map(|(key, members)| {
            // Build product using representative face amount
            let representative_face = members[0].1;
            let product = product_config
                .build_with_registry(
                    PolicyInputs {
                        issue_age: key.issue_age,
                        face_amount: representative_face,
                        target_premium: representative_face / 100.0,
                        db_option: None,
                        premium_mode: Some(12), // monthly
                        characteristics: HashMap::from([
                            ("Gender".into(), key.gender.clone()),
                            ("Risk_Class".into(), key.risk_class.clone()),
                        ]),
                    },
                    registry,
                )
                .unwrap_or_else(|e| {
                    panic!("Failed to build product for {:?}: {}", key, e);
                });

            AffinityGroup {
                key,
                product,
                contracts: members,
            }
        })
        .collect();

    // Sort by group size descending for better load balancing
    result.sort_by_key(|group| std::cmp::Reverse(group.contracts.len()));
    result
}

// ── Build ALM infrastructure ────────────────────────────────────

struct AlmSetup<'a> {
    blocks: Vec<BlockState>,
    products: HashMap<String, Arc<BlockProduct>>,
    assumptions_by_product: HashMap<String, FlexibleAssumptions<'a>>,
}

fn build_alm_setup<'a>(
    groups: &[AffinityGroup],
    outer_mortality: &'a MortalityAssumptionSet,
    credited_rate: f64,
    registry: &'a RateTableRegistry,
    initial_premium_factor: f64, // annual_premium = face * this factor
) -> AlmSetup<'a> {
    let mut products = HashMap::new();
    let mut assumptions_by_product = HashMap::new();
    let mut blocks = Vec::new();

    let issue_date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();

    for group in groups {
        let product_key = group.key.product_key();

        // Build assumptions with the group-specific COI table
        let coi_name = group
            .product
            .resolved_table("coi", ProjectionBasis::Current)
            .unwrap_or("coi");
        let coi_table = registry
            .resolve_with_characteristics(coi_name, &group.product.characteristics)
            .unwrap_or_else(|e| {
                panic!("COI resolve for {}: {}", product_key, e);
            });

        let assumptions = FlexibleAssumptions::new(outer_mortality, credited_rate)
            .with_coi_table(coi_table)
            .with_projection_basis(ProjectionBasis::Current);

        products.insert(
            product_key.clone(),
            Arc::new(BlockProduct::from(group.product.clone())),
        );
        assumptions_by_product.insert(product_key.clone(), assumptions);

        // Build policies for this block
        let policies: Vec<PolicyStateEntry> = group
            .contracts
            .iter()
            .map(|&(idx, face)| {
                let annual_premium = face * initial_premium_factor;
                PolicyStateEntry {
                    policy_id: format!("P{:05}", idx),
                    state: PolicyState::with_details(
                        annual_premium / 12.0, // initial AV
                        face,
                        group.key.issue_age,
                    ),
                    product_key: product_key.clone(),
                    product_id: product_key.clone(),
                    overrides: PolicyOverrides {
                        face_amount: face,
                        annual_premium,
                        premium_mode: None,
                        minimum_monthly_premium: None,
                    },
                    issue_date,
                    vul_returns: None,
                    contract: insurance_core::alm::ContractState::None,
                }
            })
            .collect();

        let initial_av: f64 = policies.iter().map(|p| p.state.account_value).sum();

        blocks.push(BlockState {
            block_id: product_key,
            asset_portfolio: AssetPortfolio::new(initial_av * 1.05),
            policies,
            credited_rates: std::collections::BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: std::collections::BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        });
    }

    AlmSetup {
        blocks,
        products,
        assumptions_by_product,
    }
}

fn build_economic_scenario(months: u32, with_yield_curve: bool) -> EconomicScenario {
    let base_tenors: Vec<(u32, f64)> = vec![
        (3, 0.0357),
        (12, 0.0331),
        (24, 0.03475),
        (60, 0.03677),
        (120, 0.04163),
        (360, 0.0475),
    ];

    let data: Vec<MonthlyEconomicData> = (0..months)
        .map(|m| {
            let drift = (m as f64) * 0.00005;
            let yield_curve = if with_yield_curve {
                let shifted: Vec<(u32, f64)> =
                    base_tenors.iter().map(|&(t, r)| (t, r + drift)).collect();
                Some(YieldCurve::new(shifted))
            } else {
                None
            };
            MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.035 + drift,
                credit_spread: 0.01,
                yield_curve,
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            }
        })
        .collect();
    EconomicScenario { months: data }
}

fn build_inner_loop_configs<'a>(
    groups: &[AffinityGroup],
    product_config: &ProductConfigFile,
    assumption_registry: &'a flexible_engine::valuation_assumptions::ValuationAssumptionRegistry,
    issue_date: NaiveDate,
    registry: &'a RateTableRegistry,
    inner_mortalities: &'a HashMap<String, MortalityAssumptionSet>,
    frequency: InnerLoopFrequency,
) -> HashMap<String, InnerLoopConfig<'a>> {
    let inner_basis_configs: Vec<_> = product_config.inner_loop_bases().collect();

    let mut configs = HashMap::new();

    for group in groups {
        let product_key = group.key.product_key();

        let coi_name = group
            .product
            .resolved_table("coi", ProjectionBasis::Guaranteed)
            .or_else(|| {
                group
                    .product
                    .resolved_table("coi", ProjectionBasis::Current)
            })
            .unwrap_or("coi");
        let guaranteed_coi = registry
            .resolve_with_characteristics(coi_name, &group.product.characteristics)
            .ok();
        let current_coi_name = group
            .product
            .resolved_table("coi", ProjectionBasis::Current)
            .unwrap_or("coi");
        let current_coi = registry
            .resolve_with_characteristics(current_coi_name, &group.product.characteristics)
            .ok();

        let valuations: Vec<_> = inner_basis_configs
            .iter()
            .filter_map(|basis_cfg| {
                let ba = assumption_registry
                    .resolve_bundle(basis_cfg.assumption_set_name(), issue_date)?;
                let mort = inner_mortalities.get(&basis_cfg.name)?;

                let proj_basis = match basis_cfg.projection_basis_resolved() {
                    flexible_engine::product_config::InnerLoopBasis::Guaranteed => {
                        ProjectionBasis::Guaranteed
                    }
                    flexible_engine::product_config::InnerLoopBasis::Current => {
                        ProjectionBasis::Current
                    }
                };

                let cr = ba.discount_rate();
                let mut assumptions = FlexibleAssumptions::new(mort, cr)
                    .with_max_months(360)
                    .with_projection_basis(proj_basis)
                    .with_discount_rate(ba.discount_rate());

                // Apply COI table based on projection basis
                match proj_basis {
                    ProjectionBasis::Guaranteed => {
                        if let Some(coi) = guaranteed_coi {
                            assumptions = assumptions.with_coi_table(coi);
                        }
                    }
                    ProjectionBasis::Current => {
                        if let Some(coi) = current_coi {
                            assumptions = assumptions.with_coi_table(coi);
                        }
                    }
                }

                basis_cfg.to_inner_loop_valuation(assumptions)
            })
            .collect();

        if !valuations.is_empty() {
            configs.insert(
                product_key,
                InnerLoopConfig {
                    valuations,
                    frequency: frequency.clone(),
                    stochastic: None,
                },
            );
        }
    }

    configs
}

// ── Run helpers ─────────────────────────────────────────────────

#[expect(clippy::too_many_arguments)]
fn run_alm<'a>(
    label: &str,
    orchestrator: &AlmOrchestrator,
    blocks: &mut [BlockState],
    config: &AlmRunConfig,
    asset_models: &HashMap<String, Box<dyn insurance_core::alm::AssetModel>>,
    strategies: &HashMap<String, Box<dyn insurance_core::alm::CreditedRateStrategy>>,
    assumptions: &HashMap<String, FlexibleAssumptions<'a>>,
    inner_loops: Option<&HashMap<String, InnerLoopConfig<'a>>>,
) -> (AlmRunResult, std::time::Duration) {
    let now = Instant::now();
    let result = orchestrator.run(
        blocks,
        config,
        asset_models,
        strategies,
        assumptions,
        inner_loops,
        None,
    );
    let elapsed = now.elapsed();

    let total_policies: usize = result
        .block_results
        .values()
        .flat_map(|v| v.first())
        .map(|r| r.policy_count)
        .sum();
    let total_pm = total_policies as u64 * config.projection_months as u64;

    println!("{}", label);
    println!(
        "  {} blocks, {} policies, {} months = {} policy-months",
        result.block_results.len(),
        total_policies,
        config.projection_months,
        total_pm,
    );
    println!("  Total time: {:.3?}", elapsed);
    if total_pm > 0 {
        println!(
            "  Per policy-month: {:.0}ns",
            elapsed.as_nanos() as f64 / total_pm as f64
        );
        println!(
            "  Throughput: {:.2}M policy-months/sec",
            total_pm as f64 / elapsed.as_secs_f64() / 1_000_000.0
        );
    }
    println!();

    (result, elapsed)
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
    println!("  RIPS -- ALM Benchmark (Real Data, 10K Contracts)");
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

    let issue_date = NaiveDate::from_ymd_opt(2025, 3, 1).unwrap();

    let outer_basis_name = "best_estimate";
    let outer_basis_cfg = product_config
        .valuation_bases
        .iter()
        .find(|b| b.name == outer_basis_name)
        .unwrap_or_else(|| panic!("No '{}' basis in product valuation_bases", outer_basis_name));
    let outer_bundle = assumption_registry
        .resolve_bundle(outer_basis_cfg.assumption_set_name(), issue_date)
        .unwrap_or_else(|| panic!("No '{}' assumption bundle", outer_basis_name));
    let outer_mortality =
        build_mortality_from_bundle(outer_bundle, &registry, &demo_characteristics())
            .expect("Failed to build outer mortality");
    let credited_rate = outer_bundle.discount_rate();

    // Build inner loop mortalities (one per basis), resolving each
    // basis through its own assumption bundle.
    let inner_basis_configs: Vec<_> = product_config.inner_loop_bases().collect();
    let mut inner_mortalities: HashMap<String, MortalityAssumptionSet> = HashMap::new();
    for basis_cfg in &inner_basis_configs {
        if let Some(bundle) =
            assumption_registry.resolve_bundle(basis_cfg.assumption_set_name(), issue_date)
            && let Ok(mort) =
                build_mortality_from_bundle(bundle, &registry, &demo_characteristics())
        {
            inner_mortalities.insert(basis_cfg.name.clone(), mort);
        }
    }

    // Build affinity groups
    let groups = build_affinity_groups(&contracts, &product_config, &registry);

    let load_elapsed = t0.elapsed();
    println!(
        "Loaded {} contracts → {} affinity groups",
        contracts.len(),
        groups.len()
    );
    println!(
        "Outer loop: '{}' mortality, credited={:.2}%",
        outer_bundle.mortality.table,
        credited_rate * 100.0,
    );
    println!(
        "Inner loop bases: {:?}",
        inner_basis_configs
            .iter()
            .map(|b| &b.name)
            .collect::<Vec<_>>()
    );
    println!(
        "Largest group: {} policies, smallest: {}",
        groups.iter().map(|g| g.contracts.len()).max().unwrap_or(0),
        groups.iter().map(|g| g.contracts.len()).min().unwrap_or(0),
    );
    println!("Load time: {:.3?}", load_elapsed);
    println!();
    println!("Rayon threads: {}", rayon::current_num_threads());
    println!();

    // ── Build asset models and strategies ────────────────────────

    let build_simple_models =
        |groups: &[AffinityGroup]| -> HashMap<String, Box<dyn insurance_core::alm::AssetModel>> {
            groups
                .iter()
                .map(|g| {
                    (
                        g.key.product_key(),
                        Box::new(SimpleAssetModel) as Box<dyn insurance_core::alm::AssetModel>,
                    )
                })
                .collect()
        };

    let build_bond_models =
        |groups: &[AffinityGroup]| -> HashMap<String, Box<dyn insurance_core::alm::AssetModel>> {
            groups
                .iter()
                .map(|g| {
                    (
                        g.key.product_key(),
                        Box::new(BondPortfolioAssetModel::new())
                            as Box<dyn insurance_core::alm::AssetModel>,
                    )
                })
                .collect()
        };

    let build_strategies = |groups: &[AffinityGroup]| -> HashMap<
        String,
        Box<dyn insurance_core::alm::CreditedRateStrategy>,
    > {
        groups
            .iter()
            .map(|g| {
                (
                    g.key.product_key(),
                    Box::new(PriorMonthEarned)
                        as Box<dyn insurance_core::alm::CreditedRateStrategy>,
                )
            })
            .collect()
    };

    let projection_months: u32 = 120; // 10 years for reserve benchmarks
    let start_date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();

    // ══════════════════════════════════════════════════════════════
    // Part 1: Outer Loop Only (no reserves)
    // ══════════════════════════════════════════════════════════════
    println!("===============================================================");
    println!(
        "  Part 1: Outer Loop Only (SimpleAssetModel, {} months)",
        projection_months
    );
    println!("===============================================================");
    println!();

    let simple_models = build_simple_models(&groups);
    let strategies = build_strategies(&groups);
    let config = AlmRunConfig {
        projection_months,
        seed_credited_rate: credited_rate,
        economic_scenario: build_economic_scenario(projection_months, false),
        projection_start_date: start_date,
    };

    // Sequential
    let setup_seq = build_alm_setup(&groups, &outer_mortality, credited_rate, &registry, 0.01);
    let seq_orch =
        AlmOrchestrator::with_parallel_config(setup_seq.products, AlmParallelConfig::sequential());
    let mut blocks_seq = setup_seq.blocks;
    let (_, elapsed_seq) = run_alm(
        "Sequential",
        &seq_orch,
        &mut blocks_seq,
        &config,
        &simple_models,
        &strategies,
        &setup_seq.assumptions_by_product,
        None,
    );

    // Parallel
    let setup_par = build_alm_setup(&groups, &outer_mortality, credited_rate, &registry, 0.01);
    let par_orch = AlmOrchestrator::new(setup_par.products);
    let mut blocks_par = setup_par.blocks;
    let (_, elapsed_par) = run_alm(
        "Parallel",
        &par_orch,
        &mut blocks_par,
        &config,
        &simple_models,
        &strategies,
        &setup_par.assumptions_by_product,
        None,
    );

    println!(
        "  Speedup: {:.2}x ({:.3?} → {:.3?})",
        elapsed_seq.as_secs_f64() / elapsed_par.as_secs_f64(),
        elapsed_seq,
        elapsed_par,
    );
    println!();

    // ══════════════════════════════════════════════════════════════
    // Part 2: With Bond Portfolio
    // ══════════════════════════════════════════════════════════════
    println!("===============================================================");
    println!(
        "  Part 2: Outer Loop (BondPortfolioAssetModel, {} months)",
        projection_months
    );
    println!("===============================================================");
    println!();

    let bond_models = build_bond_models(&groups);
    let config_yc = AlmRunConfig {
        projection_months,
        seed_credited_rate: credited_rate,
        economic_scenario: build_economic_scenario(projection_months, true),
        projection_start_date: start_date,
    };

    // Build initial bond portfolios
    let build_bond_setup = || {
        let mut setup = build_alm_setup(&groups, &outer_mortality, credited_rate, &registry, 0.01);
        let curve = YieldCurve::treasury_20251231();
        let allocation = ReinvestmentAllocation::default();
        for block in &mut setup.blocks {
            let invest = block.asset_portfolio.cash * 0.95;
            let bonds =
                BondPortfolioAssetModel::build_initial_portfolio(invest, &allocation, &curve);
            block.asset_portfolio =
                AssetPortfolio::with_bonds(block.asset_portfolio.cash - invest, bonds);
        }
        setup
    };

    let setup_bond_par = build_bond_setup();
    let bond_orch = AlmOrchestrator::new(setup_bond_par.products);
    let mut blocks_bond = setup_bond_par.blocks;
    let (result_bond, _) = run_alm(
        "Parallel (Bond Portfolio)",
        &bond_orch,
        &mut blocks_bond,
        &config_yc,
        &bond_models,
        &strategies,
        &setup_bond_par.assumptions_by_product,
        None,
    );

    // Show MV vs BV divergence
    let total_mv: f64 = result_bond
        .block_results
        .values()
        .flat_map(|v| v.last())
        .map(|r| r.ending_asset_portfolio.market_value)
        .sum();
    let total_bv: f64 = result_bond
        .block_results
        .values()
        .flat_map(|v| v.last())
        .map(|r| r.ending_asset_portfolio.book_value)
        .sum();
    println!(
        "  Final: BV={:.0}, MV={:.0}, MV-BV={:.0} ({:+.2}%)",
        total_bv,
        total_mv,
        total_mv - total_bv,
        (total_mv - total_bv) / total_bv * 100.0,
    );
    println!();

    // ══════════════════════════════════════════════════════════════
    // Part 3: Annual Reserves
    // ══════════════════════════════════════════════════════════════
    println!("===============================================================");
    println!(
        "  Part 3: Annual Inner-Loop Reserves ({} months)",
        projection_months
    );
    println!("===============================================================");
    println!();

    let annual_configs = build_inner_loop_configs(
        &groups,
        &product_config,
        &assumption_registry,
        issue_date,
        &registry,
        &inner_mortalities,
        InnerLoopFrequency::Annual,
    );

    // Sequential
    let setup_seq = build_alm_setup(&groups, &outer_mortality, credited_rate, &registry, 0.01);
    let seq_orch =
        AlmOrchestrator::with_parallel_config(setup_seq.products, AlmParallelConfig::sequential());
    let mut blocks_seq = setup_seq.blocks;
    let (result_seq, elapsed_seq) = run_alm(
        "Sequential (Annual reserves)",
        &seq_orch,
        &mut blocks_seq,
        &config,
        &simple_models,
        &strategies,
        &setup_seq.assumptions_by_product,
        Some(&annual_configs),
    );

    // Parallel
    let setup_par = build_alm_setup(&groups, &outer_mortality, credited_rate, &registry, 0.01);
    let par_orch = AlmOrchestrator::new(setup_par.products);
    let mut blocks_par = setup_par.blocks;
    let (result_par, elapsed_par) = run_alm(
        "Parallel (Annual reserves)",
        &par_orch,
        &mut blocks_par,
        &config,
        &simple_models,
        &strategies,
        &setup_par.assumptions_by_product,
        Some(&annual_configs),
    );

    println!(
        "  Speedup: {:.2}x ({:.3?} → {:.3?})",
        elapsed_seq.as_secs_f64() / elapsed_par.as_secs_f64(),
        elapsed_seq,
        elapsed_par,
    );

    // Reserve spot-check
    let first_block_id = result_par
        .block_results
        .keys()
        .min()
        .cloned()
        .unwrap_or_default();
    if let Some(results) = result_par.block_results.get(&first_block_id)
        && let Some(m12) = results.get(12)
    {
        println!("  Reserve spot-check (month 12, {}):", first_block_id);
        for (basis, reserve) in &m12.total_reserves {
            println!("    {}: {:.2}", basis, reserve);
        }
    }
    println!();

    // Cross-validate seq vs par
    let mut reserve_mismatches = 0;
    for (block_id, seq_results) in &result_seq.block_results {
        if let Some(par_results) = result_par.block_results.get(block_id) {
            for (s, p) in seq_results.iter().zip(par_results.iter()) {
                for (basis, s_val) in &s.total_reserves {
                    let p_val = p.total_reserves.get(basis).unwrap_or(&0.0);
                    if (s_val - p_val).abs() > 0.01 {
                        reserve_mismatches += 1;
                    }
                }
            }
        }
    }
    if reserve_mismatches == 0 {
        println!("  PASS: Sequential/parallel annual reserve cross-validation");
    } else {
        println!("  FAIL: {} reserve mismatches", reserve_mismatches);
    }
    println!();

    // ══════════════════════════════════════════════════════════════
    // Part 4: Monthly Reserves
    // ══════════════════════════════════════════════════════════════
    println!("===============================================================");
    println!(
        "  Part 4: Monthly Inner-Loop Reserves ({} months)",
        projection_months
    );
    println!("===============================================================");
    println!();

    let monthly_configs = build_inner_loop_configs(
        &groups,
        &product_config,
        &assumption_registry,
        issue_date,
        &registry,
        &inner_mortalities,
        InnerLoopFrequency::Monthly,
    );

    // Sequential
    let setup_seq = build_alm_setup(&groups, &outer_mortality, credited_rate, &registry, 0.01);
    let seq_orch =
        AlmOrchestrator::with_parallel_config(setup_seq.products, AlmParallelConfig::sequential());
    let mut blocks_seq = setup_seq.blocks;
    let (_, elapsed_seq) = run_alm(
        "Sequential (Monthly reserves)",
        &seq_orch,
        &mut blocks_seq,
        &config,
        &simple_models,
        &strategies,
        &setup_seq.assumptions_by_product,
        Some(&monthly_configs),
    );

    // Parallel
    let setup_par = build_alm_setup(&groups, &outer_mortality, credited_rate, &registry, 0.01);
    let par_orch = AlmOrchestrator::new(setup_par.products);
    let mut blocks_par = setup_par.blocks;
    let (result_monthly_par, elapsed_par) = run_alm(
        "Parallel (Monthly reserves)",
        &par_orch,
        &mut blocks_par,
        &config,
        &simple_models,
        &strategies,
        &setup_par.assumptions_by_product,
        Some(&monthly_configs),
    );

    println!(
        "  Speedup: {:.2}x ({:.3?} → {:.3?})",
        elapsed_seq.as_secs_f64() / elapsed_par.as_secs_f64(),
        elapsed_seq,
        elapsed_par,
    );
    println!();

    // ── Summary ─────────────────────────────────────────────────
    println!("===============================================================");
    println!("  Summary");
    println!("===============================================================");
    let total_elapsed = t0.elapsed();
    println!("Total wall time: {:.3?}", total_elapsed);
    println!(
        "Contracts: {}, Affinity groups: {}, Projection: {} months",
        contracts.len(),
        groups.len(),
        projection_months,
    );
    println!();

    // ── Write run manifest ──────────────────────────────────────
    write_run_manifest(
        &data_dir,
        &result_monthly_par,
        &contracts,
        &groups,
        projection_months,
        start_date,
        total_elapsed,
    );
}

fn write_run_manifest(
    data_dir: &Path,
    result: &AlmRunResult,
    contracts: &[Contract],
    groups: &[AffinityGroup],
    _projection_months: u32,
    start_date: NaiveDate,
    elapsed: std::time::Duration,
) {
    use actuarial_math::common::manifest::{RunManifest, write_manifest, write_monthly_results};

    let output_dir = Path::new("output");

    let manifest_inputs = match flexible_engine::manifest_inputs::build_manifest_inputs(data_dir) {
        Ok(inputs) => inputs,
        Err(e) => {
            println!("WARNING: Failed to build manifest inputs: {}", e);
            return;
        }
    };

    let run_id = uuid::Uuid::new_v4().to_string();
    let total_policies = contracts.len();
    let mut manifest = RunManifest::new_completed(
        run_id.clone(),
        start_date,
        data_dir.to_string_lossy().to_string(),
    );
    manifest.run_name = Some("ALM Real Benchmark".to_string());
    manifest.product_hashes = manifest_inputs.product_hashes;
    manifest.assumption_hashes = manifest_inputs.assumption_hashes;
    manifest.rate_table_hashes = manifest_inputs.rate_table_hashes;
    manifest.lineage_fingerprints = manifest_inputs.lineage_fingerprints;
    manifest.total_policies = total_policies;
    manifest.successful_policies = total_policies;
    manifest.blocks_processed = groups.len();
    manifest.elapsed_ms = elapsed.as_millis() as u64;

    match write_manifest(&manifest, output_dir) {
        Ok(()) => println!("Manifest written: output/runs/{}.json", run_id),
        Err(e) => println!("WARNING: Failed to write manifest: {}", e),
    }

    match write_monthly_results(&run_id, &result.block_results, output_dir) {
        Ok(()) => println!(
            "Monthly results written: output/runs/{}_monthly.json",
            run_id
        ),
        Err(e) => println!("WARNING: Failed to write monthly results: {}", e),
    }
}
