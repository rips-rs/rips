//! aggregate-gpvad-reserve PR-3 — REQ-306 / REQ-307 on a clean-room synthetic
//! block (135 UL-like policies spanning issue ages 25..=70, faces $100k..$2M,
//! premiums $1,500..$24,000, issue years 2014..=2025) valued at 2026-01-01.
//! The block carries a modelled account value (premiums paid to date net of a
//! flat 15% load) and is projected on the simplified A/L model the aggregate
//! kernel implements (corridor DB, qx × NAR COI, expense rate).
//!
//! `cargo test -p insurance-core --test aggregate_gpvad_real_block -- --nocapture`
//! prints the REQ-306 decomposition.

use actuarial_math::gpu::al_rate_paths::{
    AlRatePathConfig, CreditedRateStrategyType, RollForwardPortfolio,
    generate_al_credited_rate_paths,
};
use actuarial_math::gpu::{
    AggregateReservePaths, GpuInnerLoopConfig, GpuPolicyInput, PairProjectionParams,
    aggregate_reserve_from_ncf, precompute_discount_factors, project_pair_reserve_f64,
    run_aggregate_reserve_cpu, vm20_sr_discount_table,
};
use actuarial_math::gpvad::{
    CashFlowTiming, DiscountPathSource, StartingAssets, aggregate_cte, deterministic_reserve_pv,
};
use actuarial_math::scenario::ScenarioGenerator;
use actuarial_math::scenario::generator::load_scenario_config;

const VALUATION: (i32, u32) = (2026, 1);
const MATURITY_AGE: u32 = 121;
const MAX_MONTHS: u32 = 600;
const NUM_SCENARIOS: u32 = 200;
const CTE_LEVEL: f64 = 0.70;
const FLAT_RATE: f64 = 0.045;

const VUL_INNER_TEMPLATE_TOML: &str = "\
correlation = [[1.0, -0.3, 0.0], [-0.3, 1.0, 0.1], [0.0, 0.1, 1.0]]
initial_factors = [0.03, 0.01, 0.005]
credit_spread = 0.01
projection_months = 360
num_scenarios = 16
seed = 20260530
tenors = [3, 12, 24, 60, 120, 360]
factors = [
  { kappa = 0.1, theta = 0.03, sigma = 0.02 },
  { kappa = 0.5, theta = 0.01, sigma = 0.01 },
  { kappa = 1.0, theta = 0.005, sigma = 0.005 },
]
[asset_classes]
class_correlations = [[1.0]]
[[asset_classes.classes]]
class = \"Equity\"
correlation_with_factors = [-0.2, 0.0, 0.0]
initial_value = 1.0
[asset_classes.classes.model.Gbm]
mu = 0.08
sigma = 0.16
[[asset_classes.classes]]
class = \"FixedIncome\"
correlation_with_factors = [0.0, 0.0, 0.0]
initial_value = 1.0
[asset_classes.classes.model.RateDerived.kind.Duration]
years = 5.0
";

/// Deterministic clean-room synthetic block of 135 policies as kernel inputs at valuation date.
fn real_block() -> Vec<GpuPolicyInput> {
    let policies: Vec<GpuPolicyInput> = (0..135u32)
        .map(|i| {
            let issue_age = 25 + (i * 7) % 46;
            let face_amount = 100_000.0 + ((i * 13) % 20) as f64 * 100_000.0;
            let annual_premium = 1_500.0 + ((i * 11) % 16) as f64 * 1_500.0;
            let year = 2014 + (i * 5) % 12;
            let month = 1 + (i * 3) % 12;
            let months_since_issue = ((VALUATION.0 - year as i32) * 12 + VALUATION.1 as i32
                - month as i32)
                .max(0) as u32;
            let attained = issue_age * 12 + months_since_issue;
            // Modelled state: premiums paid to date net of a 15% load.
            let account_value = annual_premium * months_since_issue as f64 / 12.0 * 0.85;
            GpuPolicyInput {
                account_value: account_value as f32,
                face_amount: face_amount as f32,
                premium_monthly: (annual_premium / 12.0) as f32,
                attained_age_months: attained,
                remaining_months: (MATURITY_AGE * 12).saturating_sub(attained),
                policy_month: months_since_issue,
                weight: 1.0,
                ..Default::default()
            }
        })
        .collect();
    assert!(policies.len() > 100, "expected the full synthetic block");
    policies
}

/// Gompertz-shaped monthly qx by attained age in months (1440 entries).
fn mortality() -> Vec<f32> {
    (0..1440u32)
        .map(|am| {
            let age = am as f64 / 12.0;
            let annual = (0.00008 * (0.09 * age).exp()).min(1.0);
            (1.0 - (1.0 - annual).powf(1.0 / 12.0)) as f32
        })
        .collect()
}

fn lapse() -> Vec<f32> {
    vec![(1.0 - (1.0 - 0.04_f64).powf(1.0 / 12.0)) as f32; 720]
}

struct Block {
    policies: Vec<GpuPolicyInput>,
    mortality: Vec<f32>,
    lapse: Vec<f32>,
    /// Scenario-major credited and earned rates from the A/L roll-forward.
    credited: Vec<f32>,
    earned: Vec<f32>,
    vm20_table: Vec<f64>,
    portfolio_value: f64,
}

fn block() -> Block {
    let policies = real_block();
    let total_av: f64 = policies.iter().map(|p| p.account_value as f64).sum();
    let tmp = tempfile::NamedTempFile::new().expect("temp scenario template");
    std::fs::write(tmp.path(), VUL_INNER_TEMPLATE_TOML).expect("write scenario template");
    let mut scenario_config =
        load_scenario_config(tmp.path()).expect("synthetic inner template loads");
    scenario_config.num_scenarios = NUM_SCENARIOS;
    scenario_config.projection_months = MAX_MONTHS;
    let scenarios = ScenarioGenerator::new(scenario_config)
        .expect("generator")
        .generate();
    let portfolio = RollForwardPortfolio {
        total_par: total_av * 0.95,
        weighted_avg_coupon: 0.045,
        weighted_avg_maturity: 84.0,
        cash: total_av * 0.05,
        mbs_fraction: 0.0,
        credit_spread: 0.01,
        cash_target_fraction: 0.05,
    };
    let portfolio_value = portfolio.total_value();
    let rate_paths = generate_al_credited_rate_paths(
        &scenarios,
        &AlRatePathConfig {
            portfolio,
            credited_rate_strategy: CreditedRateStrategyType::PriorMonthEarned,
            estimated_net_cash_flow: 0.0,
            runoff_factor: 0.998,
        },
        MAX_MONTHS,
        false,
    );
    Block {
        policies,
        mortality: mortality(),
        lapse: lapse(),
        credited: rate_paths.credited_rates,
        earned: rate_paths.earned_rates,
        vm20_table: vm20_sr_discount_table(&scenarios, MAX_MONTHS),
        portfolio_value,
    }
}

fn config(timing: CashFlowTiming, starting_assets: StartingAssets) -> GpuInnerLoopConfig {
    GpuInnerLoopConfig {
        num_scenarios: NUM_SCENARIOS,
        max_months: MAX_MONTHS,
        discount_rate: FLAT_RATE,
        cte_level: CTE_LEVEL,
        allow_cpu_fallback: true,
        cpu_threshold: u64::MAX,
        timing,
        starting_assets,
        ..Default::default()
    }
}

/// The pre-fix statistic: per (policy, scenario) `max(PV_flat(net outflow), 0)`,
/// CTE per policy, summed over the block.
fn pre_fix_sum_of_policy_ctes(b: &Block) -> f64 {
    let params = PairProjectionParams {
        mortality_table: &b.mortality,
        aux: actuarial_math::gpu::AuxTableRefs {
            lapse_table: &b.lapse,
            ..Default::default()
        },
        corridor_factor: 1.0,
        expense_rate_monthly: 0.001,
        ..Default::default()
    };
    let df = precompute_discount_factors(FLAT_RATE, MAX_MONTHS);
    let m = MAX_MONTHS as usize;
    b.policies
        .iter()
        .map(|p| {
            let per_scenario: Vec<f64> = (0..NUM_SCENARIOS as usize)
                .map(|s| {
                    project_pair_reserve_f64(p, &b.credited[s * m..(s + 1) * m], &df, &params)
                        .reserve
                })
                .collect();
            aggregate_cte(&per_scenario, CTE_LEVEL).cte
        })
        .sum()
}

#[test]
fn decomposition_and_subadditivity_on_the_sample_block() {
    let b = block();
    let s = NUM_SCENARIOS as usize;
    let m = MAX_MONTHS as usize;
    let flat_earned_monthly = ((1.0 + FLAT_RATE).powf(1.0 / 12.0) - 1.0) as f32;
    let flat_earned = vec![flat_earned_monthly; s * m];
    let years = AggregateReservePaths::num_years(MAX_MONTHS);

    // Path variants sharing the credited path (so the aggregate cash-flow
    // matrix is identical across every step) and differing only in what
    // the statistic reads.
    let flat =
        AggregateReservePaths::flat(&b.credited, NUM_SCENARIOS, MAX_MONTHS, FLAT_RATE, FLAT_RATE);
    let vm20_flat_earned = AggregateReservePaths::from_scenario_major(
        &b.credited,
        &flat_earned,
        b.vm20_table.clone(),
        DiscountPathSource::Vm20Treasury105,
        NUM_SCENARIOS,
        MAX_MONTHS,
    );
    let production = AggregateReservePaths::from_scenario_major(
        &b.credited,
        &b.earned,
        b.vm20_table.clone(),
        DiscountPathSource::Vm20Treasury105,
        NUM_SCENARIOS,
        MAX_MONTHS,
    );
    assert_eq!(b.vm20_table.len(), years * s);

    let zero = StartingAssets::explicit(0.0);
    let bom = CashFlowTiming::BeginningOfMonth;
    let eom = CashFlowTiming::EndOfMonth;

    // S0 — pre-fix: Σ_p CTE_p(max(PV_flat, 0)).
    let s0 = pre_fix_sum_of_policy_ctes(&b);

    // The block's aggregate cash flow, once.
    let base = run_aggregate_reserve_cpu(
        &b.policies,
        &flat,
        &b.mortality,
        &b.lapse,
        &config(bom, zero),
    )
    .unwrap();
    let ncf = &base.aggregate_ncf;

    // S1 — aggregation order: CTE over scenarios of the signed aggregate PV
    // at the same flat discount (terminal point, no per-pair floor).
    let flat_monthly = vec![flat_earned_monthly as f64; m];
    let mut series = Vec::new();
    let agg_pv: Vec<f64> = (0..s)
        .map(|scen| {
            ncf.scenario_series(scen, &mut series);
            deterministic_reserve_pv(&series, &flat_monthly, bom)
        })
        .collect();
    let s1 = aggregate_cte(&agg_pv, CTE_LEVEL).cte;

    // S2 — statistic: GPVAD (greatest PV of accumulated deficiency over the
    // year-end points) at the same flat earned/discount rate, A0 = 0.
    let s2 = base.stochastic_reserve;
    // S3 — D-1: prescribed VM-20 discount path (Treasury × 1.05).
    let s3 =
        aggregate_reserve_from_ncf(ncf, &vm20_flat_earned, &config(bom, zero)).stochastic_reserve;
    // S4 — D-2 sensitivity: end-of-month timing under the same paths.
    let s4 =
        aggregate_reserve_from_ncf(ncf, &vm20_flat_earned, &config(eom, zero)).stochastic_reserve;
    // S5 — starting assets: the block's portfolio statement value (D-1,
    // beginning-of-month).
    let a0 = StartingAssets::explicit(b.portfolio_value);
    let s5 =
        aggregate_reserve_from_ncf(ncf, &vm20_flat_earned, &config(bom, a0)).stochastic_reserve;
    // S6 — production: the A/L roll-forward's net earned rate.
    let s6 = aggregate_reserve_from_ncf(ncf, &production, &config(bom, a0)).stochastic_reserve;

    println!();
    println!(
        "REQ-306 decomposition — sample block, {} policies × {} scenarios × {} months, CTE({:.0})",
        b.policies.len(),
        s,
        m,
        CTE_LEVEL * 100.0
    );
    println!(
        "  A0 (portfolio statement value) = {:>16.2}",
        b.portfolio_value
    );
    println!("  {:<58} {:>16} {:>16}", "step", "reserve", "delta");
    let mut prev = s0;
    for (label, v) in [
        ("S0 pre-fix: Σ_p CTE_p(max(PV_flat, 0))", s0),
        (
            "S1 aggregation order: CTE_s(Σ_p PV_flat), signed, terminal",
            s1,
        ),
        ("S2 statistic: GPVAD at flat earned = discount, A0 = 0", s2),
        ("S3 D-1 discount path: VM-20 Treasury × 1.05", s3),
        (
            "S4 D-2 timing: end-of-month (sensitivity, not the default)",
            s4,
        ),
        (
            "S5 starting assets: A0 = portfolio value (BOM, VM-20 path)",
            s5,
        ),
        (
            "S6 production: A/L net earned rate (BOM, VM-20 path, A0)",
            s6,
        ),
    ] {
        println!("  {label:<58} {v:>16.2} {:>+16.2}", v - prev);
        prev = v;
    }
    println!("  Σ CTE(policy) − CTE(Σ) at the same statistic (D-6 gap): see below");

    // REQ-307 — subadditivity on the production statistic, with A0 = 0 and
    // with A0 allocated AV pro rata (the deficiency is linear in (A0, NCF),
    // so the inequality must hold for any additive split).
    for (label, a0) in [("A0 = 0", 0.0), ("A0 = portfolio", b.portfolio_value)] {
        let cfg = config(bom, StartingAssets::explicit(a0));
        let whole =
            run_aggregate_reserve_cpu(&b.policies, &production, &b.mortality, &b.lapse, &cfg)
                .unwrap();
        let sum_of_policy_ctes: f64 = b
            .policies
            .iter()
            .zip(&whole.allocated_starting_assets)
            .map(|(p, &a0_p)| {
                let one = GpuInnerLoopConfig {
                    starting_assets: StartingAssets::explicit(a0_p),
                    ..cfg.clone()
                };
                run_aggregate_reserve_cpu(
                    std::slice::from_ref(p),
                    &production,
                    &b.mortality,
                    &b.lapse,
                    &one,
                )
                .unwrap()
                .stochastic_reserve
            })
            .sum();
        let gap = sum_of_policy_ctes - whole.stochastic_reserve;
        println!(
            "  subadditivity ({label}): Σ CTE(policy) = {sum_of_policy_ctes:.2}  CTE(Σ) = {:.2}  gap = {gap:+.2} ({:.1}%)",
            whole.stochastic_reserve,
            100.0 * gap / sum_of_policy_ctes.abs().max(1.0)
        );
        assert!(
            sum_of_policy_ctes
                >= whole.stochastic_reserve - 1e-6 * whole.stochastic_reserve.abs().max(1.0),
            "{label}: Σ CTE(policy) {sum_of_policy_ctes} < CTE(Σ) {} — the aggregation is wrong",
            whole.stochastic_reserve
        );
        let allocated: f64 = whole.allocated_policy_reserves.iter().sum();
        assert!(
            (allocated - whole.stochastic_reserve).abs()
                < 1e-6 * whole.stochastic_reserve.abs().max(1.0)
        );
        let allocated_a0: f64 = whole.allocated_starting_assets.iter().sum();
        assert!((allocated_a0 - a0).abs() < 1e-6 * a0.max(1.0));
    }
    println!();
}
