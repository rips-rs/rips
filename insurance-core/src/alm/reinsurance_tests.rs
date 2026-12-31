//! Core ALM reinsurance cash-flow, retention, and guard verification tests
//! (`spec/reinsurance-engine-wiring` T-203, #447).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use actuarial_math::annuity::{DeferredAnnuityTemplate, FixedAnnuityTemplate};
use actuarial_math::fixed::{FixedProductTemplate, NetLevelReserves};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::fund::CoiMode;
use actuarial_math::policy_month::iswl::CoiRateBasis;
use actuarial_math::policy_month::iswl_template::{IswlCell, IswlTemplate, LoadDesign};
use actuarial_math::policy_month::par_wl_template::ParWlTemplate;
use actuarial_math::reinsurance::{
    CededMonthFlows, CoinsuranceTreaty, ReinsuranceConfig, Treaty, TreatyAssignment, YrtTreaty,
};
use chrono::NaiveDate;
use flexible_engine::types::DeathBenefitOption;
use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState, UniversalLifeProduct};

use crate::alm::bond_portfolio::BondPortfolioAssetModel;
use crate::alm::credited_rate::{CreditedRateStrategy, PriorMonthEarned};
use crate::alm::reinvestment::DynamicStrategyConfig;
use crate::alm::scenario_runner::ScenarioSummary;
use crate::alm::types::{
    AlmRunConfig, AlmRunResult, AssetPortfolio, BlockState, ContractState, EconomicScenario,
    MonthlyEconomicData, PolicyStateEntry,
};
use crate::alm::{
    AlmOrchestrator, AlmParallelConfig, AssetModel, BlockProduct, DeferredAnnuityBlockProduct,
    FixedBlockProduct, FixedReserveSchedule, IswlBlockProduct, ParWlBlockProduct, SimpleAssetModel,
};
use crate::diagnostics::{DiagnosticCategory, DiagnosticCollector, Severity};

type Prods = HashMap<String, Arc<BlockProduct>>;
type Models = HashMap<String, Box<dyn AssetModel>>;

fn ymd(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn start_date() -> NaiveDate {
    ymd(2025, 1, 1)
}

fn flat_mort(qx: f64) -> MortalityAssumptionSet {
    let table = MortalityTable::new(vec![qx; 66 * 101], 20, 85, 101, 0);
    let pre = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    MortalityAssumptionSet::new(pre)
}

fn econ(months: u32) -> AlmRunConfig {
    let mk = |m| MonthlyEconomicData {
        month: m,
        risk_free_rate: 0.04,
        credit_spread: 0.01,
        yield_curve: None,
        factor_values: None,
        derived: Vec::new(),
        equity_return: None,
    };
    AlmRunConfig {
        projection_months: months,
        seed_credited_rate: 0.04,
        economic_scenario: EconomicScenario {
            months: (0..=months).map(mk).collect(),
        },
        projection_start_date: start_date(),
    }
}

fn term_prod(code: &str, age: u32, term_years: u32) -> Arc<BlockProduct> {
    Arc::new(BlockProduct::Fixed(FixedBlockProduct {
        product_code: code.into(),
        issue_age: age,
        template: FixedProductTemplate::Term {
            term_years,
            premium_term: None,
            is_decreasing: false,
        },
        characteristics: HashMap::new(),
        loan_utilization: 0.0,
    }))
}

fn wl_prod(code: &str, age: u32) -> Arc<BlockProduct> {
    Arc::new(BlockProduct::Fixed(FixedBlockProduct {
        product_code: code.into(),
        issue_age: age,
        template: FixedProductTemplate::WholeLife {
            premium_years: 20,
            cash_value_factors: None,
            loan: None,
        },
        characteristics: HashMap::new(),
        loan_utilization: 0.0,
    }))
}

fn pol(id: &str, code: &str, age: u32, face: f64, prem: f64, av: f64, m: u32) -> PolicyStateEntry {
    PolicyStateEntry {
        policy_id: id.into(),
        state: PolicyState::with_details(av, face, age),
        product_key: code.into(),
        product_id: code.into(),
        overrides: PolicyOverrides {
            face_amount: face,
            annual_premium: prem,
            premium_mode: Some(m),
            minimum_monthly_premium: None,
        },
        issue_date: start_date(),
        vul_returns: None,
        contract: ContractState::None,
    }
}

fn blk(id: &str, cash: f64, policies: Vec<PolicyStateEntry>) -> BlockState {
    BlockState {
        block_id: id.into(),
        asset_portfolio: AssetPortfolio::new(cash),
        policies,
        credited_rates: BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: BTreeMap::new(),
        dividend_scales: Default::default(),
        month_results: Vec::new(),
    }
}

fn simple_am(ids: &[&str]) -> Models {
    ids.iter()
        .map(|&id| (id.into(), Box::new(SimpleAssetModel) as Box<dyn AssetModel>))
        .collect()
}

fn run_alm(orch: &AlmOrchestrator, blocks: &[BlockState], months: u32, qx: f64) -> AlmRunResult {
    let ids: Vec<&str> = blocks.iter().map(|b| b.block_id.as_str()).collect();
    run_with_am(orch, blocks, months, qx, &simple_am(&ids))
}

fn run_with_am(
    orch: &AlmOrchestrator,
    blocks: &[BlockState],
    months: u32,
    qx: f64,
    am: &Models,
) -> AlmRunResult {
    let mort = flat_mort(qx);
    let st: HashMap<String, Box<dyn CreditedRateStrategy>> = blocks
        .iter()
        .map(|b| (b.block_id.clone(), Box::new(PriorMonthEarned) as _))
        .collect();
    let assump: HashMap<String, FlexibleAssumptions<'_>> = orch
        .products
        .keys()
        .map(|k| (k.clone(), FlexibleAssumptions::new(&mort, 0.04)))
        .collect();
    let col = DiagnosticCollector::new();
    let mut b = blocks.to_vec();
    orch.run_with_diagnostics(&mut b, &econ(months), am, &st, &assump, None, None, &col)
}

fn seq_orch(prods: Prods, reins: Option<ReinsuranceConfig>) -> AlmOrchestrator {
    let o = AlmOrchestrator::with_parallel_config(prods, AlmParallelConfig::sequential());
    match reins {
        Some(r) => o.with_reinsurance(r).unwrap(),
        None => o,
    }
}

fn single_treaty(t: Treaty, codes: &[&str]) -> ReinsuranceConfig {
    let a = TreatyAssignment {
        treaty_id: t.id().into(),
        product_codes: codes.iter().map(|s| (*s).into()).collect(),
    };
    ReinsuranceConfig {
        treaties: vec![t],
        assignments: vec![a],
    }
}

fn with_dates(
    mut c: ReinsuranceConfig,
    eff: NaiveDate,
    exp: Option<NaiveDate>,
) -> ReinsuranceConfig {
    match &mut c.treaties[0] {
        Treaty::Coinsurance(t) => {
            t.effective_date = eff;
            t.expiry_date = exp;
        }
        Treaty::Yrt(t) => {
            t.effective_date = eff;
            t.expiry_date = exp;
        }
    }
    c
}

fn yrt(id: &str, codes: &[&str], ret: f64, min_age: u32, rates: Vec<f64>) -> ReinsuranceConfig {
    let t = YrtTreaty {
        treaty_id: id.into(),
        retention: ret,
        yrt_rates: rates,
        min_age,
        effective_date: start_date(),
        expiry_date: None,
    };
    single_treaty(Treaty::Yrt(t), codes)
}

fn coins(id: &str, code: &str, pct: f64, comm: Option<f64>) -> ReinsuranceConfig {
    let t = CoinsuranceTreaty {
        treaty_id: id.into(),
        ceded_percentage: pct,
        commission_rate: comm,
        effective_date: start_date(),
        expiry_date: None,
    };
    single_treaty(Treaty::Coinsurance(t), &[code])
}

fn ceded(res: &AlmRunResult, b: &str, m: usize, tid: &str) -> CededMonthFlows {
    res.block_results[b][m]
        .reinsurance
        .as_ref()
        .unwrap()
        .by_treaty[tid]
        .flows
}

#[test]
fn hand_computed_single_policy_yrt_month_exact_in_orchestrator() {
    let prods = HashMap::from([("TERM20".into(), term_prod("TERM20", 45, 20))]);
    let p = pol("P1", "TERM20", 45, 250_000.0, 1_200.0, 0.0, 12);
    let blocks = [blk("BLK_TERM", 50_000.0, vec![p])];

    let base = run_alm(&seq_orch(prods.clone(), None), &blocks, 2, 0.012);
    let cfg_r = yrt("YRT-T", &["TERM20"], 100_000.0, 40, vec![0.006; 30]);
    let orch = seq_orch(prods, Some(cfg_r));

    let am = simple_am(&["BLK_TERM"]);
    let rep = orch.validate_reinsurance(&blocks, &econ(2), &am).unwrap();
    assert_eq!(rep.yrt_term_unscheduled_blocks, vec!["BLK_TERM"]);

    let res = run_alm(&orch, &blocks, 2, 0.012);
    let b1 = &base.block_results["BLK_TERM"][1];
    let b2 = &base.block_results["BLK_TERM"][2];
    let r1 = &res.block_results["BLK_TERM"][1];

    // Month 1: bom_inforce=1.0, NAAR=250k, ret=100k -> ceded_aar=150k, prem=75.0.
    let f1 = ceded(&res, "BLK_TERM", 1, "YRT-T");
    let exp_p1 = 150_000.0 * (0.006 / 12.0);
    let exp_c1 = b1.cash_flows.death_claims_paid * 0.6;
    let exp_net1 = exp_c1 - exp_p1;
    assert!((f1.yrt_premium - exp_p1).abs() < 1e-10);
    assert!((f1.ceded_death_claim - exp_c1).abs() < 1e-10);
    assert!((r1.reinsurance.as_ref().unwrap().net_ceded_cash_flow - exp_net1).abs() < 1e-10);
    let cash_d = r1.ending_asset_portfolio.cash - b1.ending_asset_portfolio.cash;
    assert!((cash_d - exp_net1).abs() < 1e-10);

    // Month 2: fractional bom_inforce -> retention applied per-unit BEFORE scaling.
    let inf2 = b1.total_eom_inforce;
    assert!(inf2 < 1.0 && inf2 > 0.99);
    let f2 = ceded(&res, "BLK_TERM", 2, "YRT-T");
    assert!((f2.yrt_premium - exp_p1 * inf2).abs() < 1e-10);
    assert!((f2.ceded_death_claim - b2.cash_flows.death_claims_paid * 0.6).abs() < 1e-10);

    // Term YRT without schedule emits 1 Warning; ClickHouse persists Warning, skips Applied.
    let warns = res.diagnostics.iter().filter(|d| {
        d.category == DiagnosticCategory::ReinsuranceWarning
            && d.severity == Severity::Warning
            && d.message.contains("yrt_term_reserve_absent_using_face")
    });
    assert_eq!(warns.count(), 1);
    let ch = crate::clickhouse_client::ClickhouseBlockDiagnosticCount::aggregate(
        uuid::Uuid::nil(),
        &res.diagnostics,
    );
    assert!(ch.iter().any(|r| r.category == "ReinsuranceWarning"));
    assert!(!ch.iter().any(|r| r.category == "ReinsuranceApplied"));
}

#[test]
fn multi_policy_yrt_retention_ul_option_b_and_parallel_bit_identity() {
    // (A) Ten $80k policies under $100k retention -> cede $0.
    let prods_t = HashMap::from([("TERM".into(), term_prod("TERM", 40, 20))]);
    let orch_t = seq_orch(
        prods_t,
        Some(yrt("YRT-100K", &["TERM"], 100_000.0, 35, vec![0.004; 40])),
    );
    let ten: Vec<_> = (0..10)
        .map(|i| pol(&format!("S{i}"), "TERM", 40, 80_000.0, 400.0, 0.0, 12))
        .collect();
    let r_small = run_alm(&orch_t, &[blk("B", 10_000.0, ten)], 3, 0.012);
    assert_eq!(r_small.reinsurance_summary["B"].total_yrt_premium, 0.0);
    assert_eq!(
        r_small.reinsurance_summary["B"].total_ceded_death_claims,
        0.0
    );

    // (B) Mixed $80k + $250k == single $250k alone.
    let p_big = pol("L0", "TERM", 40, 250_000.0, 1_200.0, 0.0, 12);
    let mix = vec![
        pol("S0", "TERM", 40, 80_000.0, 400.0, 0.0, 12),
        p_big.clone(),
    ];
    let r_mix = run_alm(&orch_t, &[blk("B", 10_000.0, mix)], 3, 0.012);
    let r_big = run_alm(&orch_t, &[blk("B", 10_000.0, vec![p_big])], 3, 0.012);
    let sm = &r_mix.reinsurance_summary["B"];
    let sb = &r_big.reinsurance_summary["B"];
    assert!((sm.total_yrt_premium - sb.total_yrt_premium).abs() < 1e-10);
    assert!((sm.total_ceded_death_claims - sb.total_ceded_death_claims).abs() < 1e-10);

    // (C) UL Option A vs Option B (unweighted unit BOM AV drives NAAR).
    let ul_b = UniversalLifeProduct::new("UL_B", 35, 150_000.0, 3_600.0)
        .with_db_option(DeathBenefitOption::IncreasingB);
    let ul_a = UniversalLifeProduct::new("UL_A", 35, 150_000.0, 3_600.0)
        .with_db_option(DeathBenefitOption::LevelA);
    let prods_ul = HashMap::from([
        ("UL_B".into(), Arc::new(BlockProduct::UniversalLife(ul_b))),
        ("UL_A".into(), Arc::new(BlockProduct::UniversalLife(ul_a))),
    ]);
    let yrt_ul = yrt("YRT-UL", &["UL_B", "UL_A"], 100_000.0, 30, vec![0.006; 50]);
    let orch_seq = seq_orch(prods_ul.clone(), Some(yrt_ul.clone()));

    let pa = pol("PA", "UL_A", 35, 150_000.0, 3_600.0, 40_000.0, 12);
    let pb = pol("PB", "UL_B", 35, 150_000.0, 3_600.0, 40_000.0, 12);
    let ra = run_alm(&orch_seq, &[blk("B", 100_000.0, vec![pa])], 3, 0.012);
    let rb = run_alm(&orch_seq, &[blk("B", 100_000.0, vec![pb])], 3, 0.012);
    // Option A: NAAR=110k -> ceded=10k -> prem=5.0. Option B: DB=150k+AV -> prem>25.0.
    assert!((ceded(&ra, "B", 1, "YRT-UL").yrt_premium - 5.0).abs() < 1e-10);
    assert!(ceded(&rb, "B", 1, "YRT-UL").yrt_premium > 25.0);

    // (D) Sequential vs parallel 0-ULP bit-identity across 80 policies (> 64 chunk size).
    let eighty: Vec<_> = (0..80)
        .map(|i| {
            let code = if i % 2 == 0 { "UL_A" } else { "UL_B" };
            let f = 120_000.0 + i as f64 * 2_500.0;
            let av = 15_000.0 + i as f64 * 500.0;
            pol(&format!("P{i}"), code, 35, f, 3_000.0, av, 12)
        })
        .collect();
    let par = AlmParallelConfig {
        policy_parallel_threshold: 1,
        block_parallel_threshold: usize::MAX,
    };
    let orch_par = AlmOrchestrator::with_parallel_config(prods_ul, par)
        .with_reinsurance(yrt_ul)
        .unwrap();
    let blk80 = [blk("B", 500_000.0, eighty)];
    let rs = run_alm(&orch_seq, &blk80, 6, 0.012);
    let rp = run_alm(&orch_par, &blk80, 6, 0.012);
    for m in 1..=6 {
        let (fs, fp) = (ceded(&rs, "B", m, "YRT-UL"), ceded(&rp, "B", m, "YRT-UL"));
        assert_eq!(fs.yrt_premium.to_bits(), fp.yrt_premium.to_bits());
        assert_eq!(
            fs.ceded_death_claim.to_bits(),
            fp.ceded_death_claim.to_bits()
        );
        let cs = rs.block_results["B"][m].ending_asset_portfolio.cash;
        let cp = rp.block_results["B"][m].ending_asset_portfolio.cash;
        assert_eq!(cs.to_bits(), cp.to_bits());
    }
}

#[test]
fn ul_and_term_coinsurance_cash_flows_and_scenario_summary() {
    let ul = UniversalLifeProduct::new("UL_CO", 35, 200_000.0, 2_400.0);
    let prods = HashMap::from([
        ("UL_CO".into(), Arc::new(BlockProduct::UniversalLife(ul))),
        ("TM_CO".into(), term_prod("TM_CO", 40, 20)),
    ]);
    let mut cfg_r = coins("COINS-UL-30", "UL_CO", 0.30, Some(0.25));
    let tm_c = coins("COINS-TM-40", "TM_CO", 0.40, None);
    cfg_r.treaties.extend(tm_c.treaties);
    cfg_r.assignments.extend(tm_c.assignments);

    let u1 = pol("U1", "UL_CO", 35, 200_000.0, 2_400.0, 5_000.0, 12);
    let t1 = pol("T1", "TM_CO", 40, 150_000.0, 1_200.0, 0.0, 1);
    let blocks = [
        blk("BLK_UL", 20_000.0, vec![u1]),
        blk("BLK_TM", 10_000.0, vec![t1]),
    ];
    let res = run_alm(&seq_orch(prods, Some(cfg_r)), &blocks, 18, 0.012);

    // 18 months spans both first-year (1..=12) and renewal (13..=18) premiums.
    for m in [1usize, 13usize] {
        let cf = &res.block_results["BLK_UL"][m].cash_flows;
        let f = ceded(&res, "BLK_UL", m, "COINS-UL-30");
        assert!(cf.premiums_received > 0.0);
        assert!((f.ceded_premium - 0.30 * cf.premiums_received).abs() < 1e-10);
        assert!((f.ceding_commission - 0.25 * f.ceded_premium).abs() < 1e-10);
        assert!((f.ceded_death_claim - 0.30 * cf.death_claims_paid).abs() < 1e-10);
        assert!((f.ceded_surrender - 0.30 * cf.surrender_benefits_paid).abs() < 1e-10);
    }

    let tm = &res.reinsurance_summary["BLK_TM"];
    assert_eq!(tm.total_ceding_commission, 0.0);
    assert!(tm.total_ceded_premium > 0.0 && tm.total_ceded_death_claims > 0.0);
    assert_eq!(tm.active_months, 18);
    let applied = res
        .diagnostics
        .iter()
        .filter(|d| d.category == DiagnosticCategory::ReinsuranceApplied)
        .count();
    assert_eq!(applied, 2);
    let exp = res.reinsurance_summary.clone();
    assert_eq!(
        ScenarioSummary::from_alm_result(0, res).reinsurance_summary,
        exp
    );
}

#[test]
fn null_case_and_unconfigured_zero_ulp_bit_identity() {
    let ul = UniversalLifeProduct::new("UL_N", 35, 150_000.0, 2_400.0);
    let prods = HashMap::from([("UL_N".into(), Arc::new(BlockProduct::UniversalLife(ul)))]);
    let p1 = pol("P1", "UL_N", 35, 150_000.0, 2_400.0, 10_000.0, 12);
    let blocks = [blk("B", 25_000.0, vec![p1])];

    let base = run_alm(&seq_orch(prods.clone(), None), &blocks, 6, 0.01);
    assert!(base.reinsurance_summary.is_empty());
    assert!(
        base.block_results["B"]
            .iter()
            .all(|r| r.reinsurance.is_none())
    );

    let c0 = coins("C0", "UL_N", 0.0, Some(0.2));
    let y0 = yrt("Y0", &["UL_N"], 10_000_000.0, 20, vec![0.005; 70]);
    let bs = |r: &crate::alm::MonthlyBlockResult| {
        [
            r.cash_flows.net_cash_flow,
            r.ending_asset_portfolio.cash,
            r.ending_asset_portfolio.market_value,
            r.total_account_value,
        ]
        .map(f64::to_bits)
    };
    for r_cfg in [c0, y0] {
        let other = run_alm(&seq_orch(prods.clone(), Some(r_cfg)), &blocks, 6, 0.01);
        for m in 0..=6 {
            assert_eq!(
                bs(&base.block_results["B"][m]),
                bs(&other.block_results["B"][m])
            );
        }
    }
}

#[test]
fn refusal_guards_and_warnings_enforced() {
    let prods_tm = HashMap::from([("TM".into(), term_prod("TM", 40, 20))]);
    let am_s = simple_am(&["B"]);
    let cfg = econ(6);
    let p1 = pol("P1", "TM", 40, 200_000.0, 800.0, 0.0, 12);
    let tm_b = [blk("B", 10_000.0, vec![p1])];
    let c1 = coins("C1", "TM", 0.3, None);

    // 1. #450 conflict (both builder orders).
    let vg = crate::alm::VaGreeksConfig {
        enabled: true,
        delta_mode: Some(actuarial_math::gpu::DeltaSeedMode::EquityOnly),
        ..Default::default()
    };
    let hc = actuarial_math::hedging::DynamicHedgeConfig {
        enabled: true,
        error_factor_e: Some(0.05),
        greek_target: Some(actuarial_math::hedging::HedgeGreekTarget::Cte70),
        ..Default::default()
    };
    let o1 = AlmOrchestrator::new(prods_tm.clone())
        .with_va_greeks(vg.clone())
        .unwrap();
    assert!(
        o1.with_dynamic_hedging(hc.clone())
            .unwrap()
            .with_reinsurance(c1.clone())
            .is_err()
    );
    let o2 = AlmOrchestrator::new(prods_tm.clone())
        .with_va_greeks(vg)
        .unwrap();
    assert!(
        o2.with_reinsurance(c1.clone())
            .unwrap()
            .with_dynamic_hedging(hc)
            .is_err()
    );

    // 2. #449 conflicts: krd_immunization and duration_targeting.
    let bond_dyn = |s: &str| -> Models {
        let mut m = BondPortfolioAssetModel::new();
        m.dynamic = Some(toml::from_str::<DynamicStrategyConfig>(s).unwrap());
        HashMap::from([("B".into(), Box::new(m) as Box<dyn AssetModel>)])
    };
    let am_krd = bond_dyn(
        "[krd_immunization]\ncandidates = [{ tenor_months = 24 }, { tenor_months = 120 }]",
    );
    let orch_c = seq_orch(prods_tm.clone(), Some(c1));
    assert!(orch_c.validate_reinsurance(&tm_b, &cfg, &am_krd).is_err());
    let krd_run = run_with_am(&orch_c, &tm_b, 6, 0.01, &am_krd);
    assert!(krd_run.block_results.is_empty());
    assert!(krd_run.diagnostics.iter().any(|d| {
        d.category == DiagnosticCategory::ValidationFailed && d.message.contains("krd_immunization")
    }));
    let am_dt = bond_dyn(
        "[duration_targeting]\nband = 0.5\n\
         lengthen = [{ tenor_months = 240, weight = 1.0 }]\n\
         shorten = [{ tenor_months = 24, weight = 1.0 }]",
    );
    assert!(orch_c.validate_reinsurance(&tm_b, &cfg, &am_dt).is_err());

    // 3. Product-kind gate (REQ-403): refuse DeferredAnnuity, ISWL, ParWL.
    let fa_tpl = FixedAnnuityTemplate {
        product_code: "FA1".into(),
        declared_rate: 0.04,
        gmir: 0.01,
        guarantee_years: 5,
        nonforfeiture_rate: 0.01,
        surrender_charge: vec![0.05; 5],
        free_withdrawal_pct: 0.10,
    };
    let fa = DeferredAnnuityBlockProduct::new(
        "FA1".into(),
        55,
        DeferredAnnuityTemplate::Fixed(fa_tpl),
        HashMap::new(),
    );
    let iswl = IswlBlockProduct {
        product_code: "ISWL1".into(),
        issue_age: 45,
        template: IswlTemplate {
            premium_years: 100,
            cash_value_factors: vec![0.0; 75],
            guaranteed_rate: 0.03,
            coi_rates: "u".into(),
            coi_rate_basis: CoiRateBasis::Monthly,
            coi_mode: CoiMode::Monthly,
            load_design: LoadDesign::NetPremium {
                net_premium_per_unit_table: "u".into(),
            },
            loan: None,
        },
        cell: IswlCell {
            coi_rates_monthly_per_1000: vec![0.08; 75],
            net_premium_per_unit: 15.0,
        },
        characteristics: HashMap::new(),
        loan_utilization: 0.0,
    };
    let par = ParWlBlockProduct {
        product_code: "PAR1".into(),
        issue_age: 45,
        template: ParWlTemplate {
            premium_years: 100,
            cash_value_factors: vec![0.0; 75],
            minimum_accumulation_rate: 0.03,
            loan: None,
        },
        characteristics: HashMap::new(),
        loan_utilization: 0.0,
    };
    let bad_prods = [
        ("FA1", Arc::new(BlockProduct::DeferredAnnuity(fa))),
        ("ISWL1", Arc::new(BlockProduct::Iswl(iswl))),
        ("PAR1", Arc::new(BlockProduct::ParWl(par))),
    ];
    for (code, prod) in bad_prods {
        let o = seq_orch(
            HashMap::from([(code.into(), prod)]),
            Some(coins("CB", code, 0.25, None)),
        );
        let b = [blk(
            "B",
            10_000.0,
            vec![pol("P1", code, 45, 100_000.0, 1_000.0, 0.0, 1)],
        )];
        assert!(o.validate_reinsurance(&b, &cfg, &am_s).unwrap_err()[0].contains("REQ-403"));
    }

    // 4. Mid-run coinsurance start / expiry refused (REQ-401); mid-run YRT allowed.
    let (late, early) = (ymd(2025, 3, 1), ymd(2025, 4, 1));
    for bad in [
        with_dates(coins("CL", "TM", 0.3, None), late, None),
        with_dates(coins("CE", "TM", 0.3, None), start_date(), Some(early)),
    ] {
        let o = seq_orch(prods_tm.clone(), Some(bad));
        assert!(o.validate_reinsurance(&tm_b, &cfg, &am_s).unwrap_err()[0].contains("REQ-401"));
    }
    let yw = with_dates(
        yrt("YRT-W", &["TM"], 100_000.0, 35, vec![0.006; 30]),
        late,
        Some(early),
    );
    let mid = run_alm(&seq_orch(prods_tm.clone(), Some(yw)), &tm_b, 6, 0.01);
    assert_eq!(ceded(&mid, "B", 1, "YRT-W").yrt_premium, 0.0);
    assert!(ceded(&mid, "B", 2, "YRT-W").yrt_premium > 0.0);
    assert!(ceded(&mid, "B", 3, "YRT-W").yrt_premium > 0.0);
    assert_eq!(ceded(&mid, "B", 4, "YRT-W").yrt_premium, 0.0);

    // 5. Whole Life YRT: missing schedule refused (REQ-203); with schedule subtracts V_bom.
    let prods_wl = HashMap::from([("WL".into(), wl_prod("WL", 45))]);
    let mut wp = pol("W1", "WL", 45, 250_000.0, 4_000.0, 0.0, 12);
    wp.state.policy_month = 13;
    wp.state.attained_age_months = 46 * 12;
    let wl_b = [blk("B", 10_000.0, vec![wp])];
    let y_wl = yrt("YRT-WL", &["WL"], 100_000.0, 40, vec![0.006; 30]);
    let mut o_wl = seq_orch(prods_wl, Some(y_wl));
    assert!(o_wl.validate_reinsurance(&wl_b, &cfg, &am_s).is_err());

    let res_sched = NetLevelReserves {
        net_premium: 0.02,
        terminal: vec![0.0, 0.20, 0.40],
    };
    o_wl.fixed_reserves.insert(
        "WL".into(),
        Arc::new(FixedReserveSchedule {
            basis: "statutory".into(),
            reserves: res_sched,
        }),
    );
    let wl_res = run_alm(&o_wl, &wl_b, 1, 0.01);
    assert!((ceded(&wl_res, "B", 1, "YRT-WL").yrt_premium - 50.0).abs() < 1e-10);

    // 6. YRT attained-age out-of-range refused at validation (REQ-404).
    let ys = yrt("YS", &["TM"], 100_000.0, 40, vec![0.005; 1]);
    let o_s = seq_orch(prods_tm.clone(), Some(ys));
    assert!(
        o_s.validate_reinsurance(&tm_b, &econ(13), &am_s)
            .unwrap_err()[0]
            .contains("REQ-404")
    );

    // 7. Unmatched reinsurance config emits Warning (REQ-405).
    let o_unm = seq_orch(prods_tm, Some(coins("CO", "OTHER", 0.25, None)));
    let unm = run_alm(&o_unm, &tm_b, 2, 0.01);
    assert!(unm.reinsurance_summary.is_empty());
    assert!(unm.diagnostics.iter().any(|d| {
        d.category == DiagnosticCategory::ReinsuranceWarning
            && d.severity == Severity::Warning
            && d.message.contains("unmatched_reinsurance_config")
    }));
}

fn ul_inner_loop_statutory(
    mort: &MortalityAssumptionSet,
    max_months: u32,
) -> flexible_engine::InnerLoopConfig<'_> {
    use flexible_engine::{InnerLoopConfig, InnerLoopFrequency, InnerLoopValuation};
    InnerLoopConfig {
        valuations: vec![InnerLoopValuation {
            basis_name: "statutory".to_string(),
            assumptions: FlexibleAssumptions::new(mort, 0.04).with_max_months(max_months),
            reserve_fn: Arc::new(|acc| (acc.pv_benefits - acc.pv_premiums).max(0.0)),
            premium_per_payment: None,
            floor_at_zero: true,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        }],
        frequency: InnerLoopFrequency::Monthly,
        stochastic: None,
    }
}

fn run_with_reserves<'a>(
    orch: &AlmOrchestrator,
    blocks: &[BlockState],
    months: u32,
    mort: &'a MortalityAssumptionSet,
    am: &Models,
    inner: Option<&HashMap<String, flexible_engine::InnerLoopConfig<'a>>>,
) -> AlmRunResult {
    let st: HashMap<String, Box<dyn CreditedRateStrategy>> = blocks
        .iter()
        .map(|b| (b.block_id.clone(), Box::new(PriorMonthEarned) as _))
        .collect();
    let assump: HashMap<String, FlexibleAssumptions<'_>> = orch
        .products
        .keys()
        .map(|k| (k.clone(), FlexibleAssumptions::new(mort, 0.04)))
        .collect();
    let col = DiagnosticCollector::new();
    let mut b = blocks.to_vec();
    orch.run_with_diagnostics(&mut b, &econ(months), am, &st, &assump, inner, None, &col)
}

fn build_reinsurance_ledger_mappings(
    chart: &crate::ChartOfAccounts,
) -> actuarial_math::integration::transaction_generator::ExtensibleAccountMappings {
    use actuarial_math::integration::transaction_generator::{
        AccountMapping, ExtensibleAccountMappings,
    };
    use actuarial_math::product::mappings::ProductMappingConfig;
    use actuarial_math::product::{CashFlowCategory, ProjectionItem};

    let raw = include_str!("../../../config/product_mappings.toml");
    let parsed: ProductMappingConfig = toml::from_str(raw).expect("product_mappings.toml parses");
    let alm = &parsed.alm.accounts;
    let code_id = |k: &str| {
        let code = alm
            .get(k)
            .unwrap_or_else(|| panic!("missing [alm.accounts] key '{k}'"));
        chart
            .get_by_code(code)
            .unwrap_or_else(|| panic!("account '{code}' for '{k}' missing from chart"))
            .id
    };

    let cash = code_id("cash");
    let res_exp = code_id("reserve_expense");
    let mut m = ExtensibleAccountMappings::new(cash)
        .with_suspense(code_id("suspense"))
        .with_counterpart(
            actuarial_math::product::Counterpart::PolicyLiability,
            code_id("policy_liability"),
        )
        .with_counterpart(
            actuarial_math::product::Counterpart::PolicyLoan,
            code_id("policy_loan"),
        );
    // Booked statutory reserve + every [[items]] default.
    m.category_accounts.insert(
        CashFlowCategory::ReserveChange,
        AccountMapping {
            account: chart.get_by_code("00214000").unwrap().id,
            counterpart: Some(res_exp),
        },
    );
    for item_cfg in &parsed.items {
        if item_cfg.account == actuarial_math::product::mappings::UNASSIGNED {
            m = m.with_unassigned(
                ProjectionItem::from_field_name(&item_cfg.name)
                    .unwrap()
                    .category(),
            );
            continue;
        }
        if let Some(pi) = ProjectionItem::from_field_name(&item_cfg.name) {
            let acc = chart.get_by_code(&item_cfg.account).unwrap().id;
            m.category_accounts.insert(
                pi.category(),
                AccountMapping {
                    account: acc,
                    counterpart: None,
                },
            );
            if let Some(tag) = &item_cfg.sub_account {
                m = m.with_sub_account(pi.category(), tag.clone());
            }
        }
    }
    // Apply UL_BASIC item overrides so UL items (e.g. coi_charge, interest_credited,
    // av_released_at_death, expense_charges) post cleanly to their UL accounts.
    if let Some(ul_cfg) = parsed.products.get("UL_BASIC") {
        for (k, code) in &ul_cfg.accounts {
            if let Some(pi) = ProjectionItem::from_field_name(k)
                && let Some(acct) = chart.get_by_code(code)
            {
                m.category_accounts.insert(
                    pi.category(),
                    AccountMapping {
                        account: acct.id,
                        counterpart: None,
                    },
                );
            }
        }
    }
    for key in [
        "ceded_premium",
        "yrt_premium",
        "ceded_death_claim",
        "ceded_surrender",
        "ceded_maturity_benefit",
        "ceding_commission",
        "ceded_reserve_change",
        "reinsurance_recoverable",
    ] {
        let cat = CashFlowCategory::Custom(key.to_string());
        let acc = code_id(key);
        let mapping = if cat.is_reserve_movement() {
            AccountMapping {
                account: acc,
                counterpart: Some(res_exp),
            }
        } else {
            AccountMapping {
                account: acc,
                counterpart: None,
            }
        };
        m.category_accounts.insert(cat, mapping);
    }
    crate::alm::transaction_generator::apply_reinsurance_sub_accounts(&mut m);
    m
}

/// REQ-202, REQ-603: On a seasoned in-force block with opening reserve R_0 > 0,
/// Month-0 net surplus delta equals `initial_commission` (`0.0` when `commission_rate`
/// is `None`), proving zero phantom surplus gain.
#[test]
fn inception_surplus_invariance_zero_phantom_gain() {
    let mort = flat_mort(0.012);
    let prods = HashMap::from([("WL".into(), wl_prod("WL", 45))]);
    let am = simple_am(&["B"]);

    // Seasoned WL policy at start of policy year 3 (24 months completed -> V_2 = 0.20 -> R_0 = $50k).
    let mut wp = pol("W1", "WL", 45, 250_000.0, 4_000.0, 0.0, 12);
    wp.state.policy_month = 25;
    wp.state.attained_age_months = 47 * 12;
    let blocks = [blk("B", 100_000.0, vec![wp])];
    let sched = Arc::new(FixedReserveSchedule {
        basis: "statutory".into(),
        reserves: NetLevelReserves {
            net_premium: 0.02,
            terminal: vec![0.0, 0.10, 0.20, 0.30],
        },
    });

    let mut base_orch = seq_orch(prods.clone(), None);
    base_orch.fixed_reserves.insert("WL".into(), sched.clone());
    let base = run_with_reserves(&base_orch, &blocks, 3, &mort, &am, None);
    let b0 = &base.block_results["B"][0];
    let r0 = b0.total_reserves["statutory"];
    assert!(
        (r0 - 50_000.0).abs() < 1e-10,
        "expected R_0 = 50_000, got {r0}"
    );
    let base_surplus0 = b0.ending_asset_portfolio.market_value - r0;

    // Case 1: 30% coinsurance, commission_rate = None -> exact 0.0 surplus delta.
    let mut no_comm = seq_orch(prods.clone(), Some(coins("C-NC", "WL", 0.30, None)));
    no_comm.fixed_reserves.insert("WL".into(), sched.clone());
    let res_nc = run_with_reserves(&no_comm, &blocks, 3, &mort, &am, None);
    let m0_nc = &res_nc.block_results["B"][0];
    let reins_nc = m0_nc
        .reinsurance
        .as_ref()
        .expect("Month 0 opening transfer");
    let c0 = reins_nc.reserve_credit["statutory"];
    assert!((c0 - 0.30 * r0).abs() < 1e-10);
    assert!((reins_nc.by_treaty["C-NC"].initial_consideration - c0).abs() < 1e-10);
    assert_eq!(reins_nc.by_treaty["C-NC"].initial_commission, 0.0);
    assert!(
        ((m0_nc.ending_asset_portfolio.cash - b0.ending_asset_portfolio.cash) + c0).abs() < 1e-10
    );
    let net_res_nc = m0_nc.total_reserves["statutory"] - c0;
    let surplus_nc = m0_nc.ending_asset_portfolio.market_value - net_res_nc;
    assert!(
        (surplus_nc - base_surplus0).abs() < 1e-10,
        "Month-0 surplus delta without commission must be 0.0, got {}",
        surplus_nc - base_surplus0
    );

    // Case 2: 30% coinsurance, commission_rate = Some(0.15) -> surplus delta == initial_commission.
    let mut with_comm = seq_orch(prods, Some(coins("C-WC", "WL", 0.30, Some(0.15))));
    with_comm.fixed_reserves.insert("WL".into(), sched);
    let res_wc = run_with_reserves(&with_comm, &blocks, 3, &mort, &am, None);
    let m0_wc = &res_wc.block_results["B"][0];
    let reins_wc = m0_wc.reinsurance.as_ref().unwrap();
    let exp_comm = 0.15 * c0;
    assert!((reins_wc.by_treaty["C-WC"].initial_commission - exp_comm).abs() < 1e-10);
    let net_res_wc = m0_wc.total_reserves["statutory"] - reins_wc.reserve_credit["statutory"];
    let surplus_wc = m0_wc.ending_asset_portfolio.market_value - net_res_wc;
    assert!(
        ((surplus_wc - base_surplus0) - exp_comm).abs() < 1e-10,
        "Month-0 surplus delta must equal initial_commission ({exp_comm}), got {}",
        surplus_wc - base_surplus0
    );
    let sum = &res_wc.reinsurance_summary["B"];
    assert!((sum.total_initial_consideration - c0).abs() < 1e-10);
    assert!((sum.total_initial_commission - exp_comm).abs() < 1e-10);
}

/// REQ-604: Asset-coupled `PriorMonthEarned` UL coinsurance moves gross reserves
/// coherently with the post-reinsurance earned-rate path, keeps
/// `net_reserve == gross - reserve_credit`, and reconciles `AssetPortfolio.cash == GL Cash 00110100`.
#[test]
fn asset_coupled_ul_coinsurance_reserve_credit_and_cash_reconciliation() {
    use crate::alm::bond_portfolio::BondHolding;

    let mort = flat_mort(0.02);
    let ul = UniversalLifeProduct::new("UL_AC", 45, 250_000.0, 1_200.0)
        .with_db_option(DeathBenefitOption::IncreasingB);
    let prods = HashMap::from([("UL_AC".into(), Arc::new(BlockProduct::UniversalLife(ul)))]);
    let inner = HashMap::from([("UL_AC".into(), ul_inner_loop_statutory(&mort, 60))]);

    // Portfolio holding a high-coupon bond (8%) + cash so ceded cash outflow changes
    // how much cash is reinvested at the 3% market curve, shifting earned rate and
    // gross Option-B UL reserves on PriorMonthEarned.
    let mut b_state = blk(
        "B",
        10_000.0,
        vec![pol("U1", "UL_AC", 45, 250_000.0, 1_200.0, 20_000.0, 12)],
    );
    b_state.asset_portfolio.bonds.push(BondHolding {
        holding_id: "BOND1".into(),
        par_value: 20_000.0,
        purchase_yield: 0.08,
        coupon_rate: 0.08,
        remaining_months: 120,
        rating: "1".into(),
        asset_class: "Corporate".into(),
        purchase_spread: 0.0,
        purchase_month: 0,
        default_charge: 0.0,
        expense_charge: 0.0,
        reset_interval_months: None,
        pik_fraction: 0.0,
        pik_rate_trigger: None,
    });
    b_state.asset_portfolio.book_value = 30_000.0;
    b_state.asset_portfolio.market_value = 30_000.0;
    let blocks = [b_state];

    // SimpleAssetModel for exact cash-vs-GL-Cash reconciliation (no bond coupons/purchases),
    // plus BondPortfolioAssetModel to verify asset-coupled earned-rate feedback.
    let mut bond_model = BondPortfolioAssetModel::new();
    bond_model.reinvestment_threshold = 100.0;
    let am_bond: Models =
        HashMap::from([("B".into(), Box::new(bond_model) as Box<dyn AssetModel>)]);
    let mut run_cfg = econ(6);
    for m in &mut run_cfg.economic_scenario.months {
        m.yield_curve = Some(crate::alm::yield_curve::YieldCurve::new(vec![
            (12, 0.03),
            (60, 0.03),
            (120, 0.03),
            (360, 0.03),
        ]));
    }
    let run_bond = |orch: &AlmOrchestrator| {
        let st: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::from([(
            "B".into(),
            Box::new(PriorMonthEarned) as Box<dyn CreditedRateStrategy>,
        )]);
        let assump: HashMap<String, FlexibleAssumptions<'_>> =
            HashMap::from([("UL_AC".into(), FlexibleAssumptions::new(&mort, 0.04))]);
        let col = DiagnosticCollector::new();
        let mut b = blocks.to_vec();
        orch.run_with_diagnostics(
            &mut b,
            &run_cfg,
            &am_bond,
            &st,
            &assump,
            Some(&inner),
            None,
            &col,
        )
    };
    let base_bond = run_bond(&seq_orch(prods.clone(), None));
    let coins_orch = seq_orch(
        prods.clone(),
        Some(coins("C-UL", "UL_AC", 0.30, Some(0.20))),
    );
    let coins_bond = run_bond(&coins_orch);

    // Earned rate AND gross UL reserve both shift coherently because ceded cash
    // changes the reinvested bond mix, feeding PriorMonthEarned on Option B AV/DB.
    assert!(
        (coins_bond.block_results["B"][3].earned_rate
            - base_bond.block_results["B"][3].earned_rate)
            .abs()
            > 1e-6,
        "expected asset-coupled earned rate to reflect ceded cash flow"
    );
    assert!(
        (coins_bond.block_results["B"][6].total_reserves["statutory"]
            - base_bond.block_results["B"][6].total_reserves["statutory"])
            .abs()
            > 1e-4,
        "expected asset-coupled gross reserve to move with post-reinsurance earned rate"
    );
    for (m, r) in coins_bond.block_results["B"][..=6].iter().enumerate() {
        let gross = r.total_reserves["statutory"];
        assert!(
            gross > 1_000.0,
            "m={m}: expected strictly positive gross UL reserve, got {gross}"
        );
        let credit = r.reinsurance.as_ref().unwrap().reserve_credit["statutory"];
        assert!(
            (credit - 0.30 * gross).abs() < 1e-9,
            "m={m}: credit={credit}, gross={gross}"
        );
        assert!(((gross - credit) - 0.70 * gross).abs() < 1e-9);
    }

    // Cash-only model: verify AssetPortfolio.cash == opening_cash + Σ GL Cash (00110100).
    let am_simple = simple_am(&["B"]);
    let cash_blocks = [blk(
        "B",
        50_000.0,
        vec![pol("U1", "UL_AC", 45, 250_000.0, 1_200.0, 20_000.0, 12)],
    )];
    let res_cash = run_with_reserves(
        &coins_orch,
        &cash_blocks,
        6,
        &mort,
        &am_simple,
        Some(&inner),
    );
    let chart = crate::ChartOfAccounts::from_standard_accounts();
    let mappings = build_reinsurance_ledger_mappings(&chart);
    let txns = crate::alm::generate_alm_transactions(
        &res_cash.block_results["B"],
        &crate::alm::AlmTransactionConfig {
            block_id: uuid::Uuid::new_v4(),
            projection_run_id: None,
            projection_start_date: start_date(),
            account_mappings: mappings,
        },
        &chart,
    )
    .expect("generate_alm_transactions succeeds");

    let mut gl_cash_delta = rust_decimal::Decimal::ZERO;
    for t in &txns {
        for e in &t.entries {
            assert_ne!(e.account_code, "00110190", "zero Suspense allowed");
            if e.account_code == "00110100" {
                gl_cash_delta += e.debit - e.credit;
            }
        }
    }
    let portfolio_cash_delta =
        res_cash.block_results["B"][6].ending_asset_portfolio.cash - 50_000.0;
    let gl_cash_f64: f64 = gl_cash_delta.to_string().parse().unwrap();
    assert!(
        (portfolio_cash_delta - gl_cash_f64).abs() < 0.05,
        "AssetPortfolio cash delta ({portfolio_cash_delta:.4}) must match GL Cash 00110100 ({gl_cash_f64:.4})"
    );
}

/// REQ-301, REQ-604: Multi-product block mixing coinsured UL, unceded UL, YRT Term,
/// and coinsured Whole Life isolates reserve credit strictly to the coinsured shares
/// across both sequential and parallel reserve evaluation.
#[test]
fn multi_product_mixed_block_isolates_coinsurance_reserve_credits() {
    let mort = flat_mort(0.02);
    let ul_co = UniversalLifeProduct::new("UL_CO", 40, 200_000.0, 1_200.0);
    let ul_un = UniversalLifeProduct::new("UL_UN", 40, 200_000.0, 1_200.0);
    let prods = HashMap::from([
        ("UL_CO".into(), Arc::new(BlockProduct::UniversalLife(ul_co))),
        ("UL_UN".into(), Arc::new(BlockProduct::UniversalLife(ul_un))),
        ("TM_YRT".into(), term_prod("TM_YRT", 40, 20)),
        ("WL_CO".into(), wl_prod("WL_CO", 45)),
    ]);
    let inner = HashMap::from([
        ("UL_CO".into(), ul_inner_loop_statutory(&mort, 60)),
        ("UL_UN".into(), ul_inner_loop_statutory(&mort, 60)),
    ]);

    let mut cfg_r = coins("C-UL-30", "UL_CO", 0.30, None);
    let c_wl = coins("C-WL-50", "WL_CO", 0.50, None);
    let y_tm = yrt("Y-TM", &["TM_YRT"], 100_000.0, 35, vec![0.005; 30]);
    cfg_r.treaties.extend(c_wl.treaties);
    cfg_r.assignments.extend(c_wl.assignments);
    cfg_r.treaties.extend(y_tm.treaties);
    cfg_r.assignments.extend(y_tm.assignments);

    let mut wp = pol("W1", "WL_CO", 45, 200_000.0, 3_600.0, 0.0, 12);
    wp.state.policy_month = 13;
    wp.state.attained_age_months = 46 * 12;
    let policies = vec![
        pol("U_CO", "UL_CO", 40, 200_000.0, 1_200.0, 15_000.0, 12),
        pol("U_UN", "UL_UN", 40, 200_000.0, 1_200.0, 15_000.0, 12),
        pol("T_YRT", "TM_YRT", 40, 250_000.0, 1_200.0, 0.0, 12),
        wp,
    ];
    let blocks = [blk("MIX", 200_000.0, policies)];
    let am = simple_am(&["MIX"]);

    let wl_sched = Arc::new(FixedReserveSchedule {
        basis: "statutory".into(),
        reserves: NetLevelReserves {
            net_premium: 0.02,
            terminal: vec![0.0, 0.15, 0.25],
        },
    });
    let tm_sched = Arc::new(FixedReserveSchedule {
        basis: "statutory".into(),
        reserves: NetLevelReserves {
            net_premium: 0.005,
            terminal: vec![0.0, 0.01, 0.02],
        },
    });

    // Measure standalone gross reserves for UL_CO and WL_CO to check exact isolation.
    let mut seq = seq_orch(prods.clone(), Some(cfg_r.clone()));
    seq.fixed_reserves.insert("WL_CO".into(), wl_sched.clone());
    seq.fixed_reserves.insert("TM_YRT".into(), tm_sched.clone());

    let mut par = AlmOrchestrator::with_parallel_config(
        prods.clone(),
        AlmParallelConfig {
            policy_parallel_threshold: 1,
            block_parallel_threshold: usize::MAX,
        },
    )
    .with_reinsurance(cfg_r)
    .unwrap();
    par.fixed_reserves.insert("WL_CO".into(), wl_sched.clone());
    par.fixed_reserves.insert("TM_YRT".into(), tm_sched);

    let r_seq = run_with_reserves(&seq, &blocks, 3, &mort, &am, Some(&inner));
    let r_par = run_with_reserves(&par, &blocks, 3, &mort, &am, Some(&inner));

    // Solo UL_CO + solo WL_CO gross statutory reserves at Month 0:
    // UL_CO == UL_UN identically -> gross UL_CO = (gross_total - WL_0) / 2.
    let wl_r0 = 0.15 * 200_000.0; // V_1 = 0.15 on $200k face = $30,000 (TM_YRT at pm=1 has V_0=0)
    let m0 = &r_seq.block_results["MIX"][0];
    let ul_each_r0 = (m0.total_reserves["statutory"] - wl_r0) / 2.0;
    assert!(
        ul_each_r0 > 1_000.0,
        "expected strictly positive UL gross reserve so isolation is non-vacuous, got {ul_each_r0}"
    );
    let exp_credit_0 = 0.30 * ul_each_r0 + 0.50 * wl_r0;
    let got_credit_0 = m0.reinsurance.as_ref().unwrap().reserve_credit["statutory"];
    assert!(
        (got_credit_0 - exp_credit_0).abs() < 1e-9,
        "mixed block credit_0 ({got_credit_0}) must isolate UL_CO (30%) + WL_CO (50%) = {exp_credit_0}"
    );
    for m in 0..=3 {
        let cs = r_seq.block_results["MIX"][m]
            .reinsurance
            .as_ref()
            .unwrap()
            .reserve_credit["statutory"];
        let cp = r_par.block_results["MIX"][m]
            .reinsurance
            .as_ref()
            .unwrap()
            .reserve_credit["statutory"];
        assert!((cs - cp).abs() < 1e-10, "m={m}: seq={cs} vs par={cp}");
    }
}

/// REQ-302, REQ-303, REQ-605: Double-entry balance, zero Suspense (`00110190`),
/// `00219000` posts against `reserve_expense` (never Cash), and `00519000` carries
/// `"coinsurance"` and `"yrt"` `sub_account` tags with `EmitterKind::Reinsurance`.
#[test]
fn double_entry_ledger_balanced_zero_suspense_and_sub_accounts() {
    use actuarial_math::product::{Emitter, EmitterKind};
    use rust_decimal::Decimal;

    let mort = flat_mort(0.015);
    let prods = HashMap::from([
        ("WL".into(), wl_prod("WL", 45)),
        ("TM".into(), term_prod("TM", 40, 20)),
    ]);
    let mut cfg_r = coins("COINS-WL", "WL", 0.30, Some(0.20));
    let y = yrt("YRT-TM", &["TM"], 100_000.0, 35, vec![0.006; 30]);
    cfg_r.treaties.extend(y.treaties);
    cfg_r.assignments.extend(y.assignments);

    let mut wp = pol("W1", "WL", 45, 250_000.0, 4_000.0, 0.0, 12);
    wp.state.policy_month = 13;
    wp.state.attained_age_months = 46 * 12;
    let tp = pol("T1", "TM", 40, 250_000.0, 1_200.0, 0.0, 12);
    let blocks = [blk("B", 100_000.0, vec![wp, tp])];
    let am = simple_am(&["B"]);

    let mut orch = seq_orch(prods, Some(cfg_r));
    orch.fixed_reserves.insert(
        "WL".into(),
        Arc::new(FixedReserveSchedule {
            basis: "statutory".into(),
            reserves: NetLevelReserves {
                net_premium: 0.02,
                terminal: vec![0.0, 0.20, 0.28],
            },
        }),
    );
    let res = run_with_reserves(&orch, &blocks, 6, &mort, &am, None);
    let months = &res.block_results["B"];

    let chart = crate::ChartOfAccounts::from_standard_accounts();
    let mappings = build_reinsurance_ledger_mappings(&chart);
    let block_uuid = uuid::Uuid::new_v4();

    // 1. Direct + reinsurance cash-settled transactions via `generate_alm_transactions`.
    let txns = crate::alm::generate_alm_transactions(
        months,
        &crate::alm::AlmTransactionConfig {
            block_id: block_uuid,
            projection_run_id: None,
            projection_start_date: start_date(),
            account_mappings: mappings.clone(),
        },
        &chart,
    )
    .expect("generate_alm_transactions succeeds");

    let mut gl_cash_net = Decimal::ZERO;
    let mut saw_00519000 = false;
    let mut saw_recovery_death = false;
    let mut saw_commission = false;
    for t in &txns {
        let dr: Decimal = t.entries.iter().map(|e| e.debit).sum();
        let cr: Decimal = t.entries.iter().map(|e| e.credit).sum();
        assert_eq!(
            dr, cr,
            "transaction '{:?}' unbalanced: dr={dr} cr={cr}",
            t.description
        );
        for e in &t.entries {
            assert_ne!(e.account_code, "00110190", "zero Suspense entries allowed");
            if e.account_code == "00110100" {
                gl_cash_net += e.debit - e.credit;
            }
            if e.account_code == "00519000" {
                saw_00519000 = true;
            }
            if e.account_code == "00419020" && e.credit > Decimal::ZERO {
                saw_recovery_death = true;
            }
            if e.account_code == "00419042" && e.credit > Decimal::ZERO {
                saw_commission = true;
            }
        }
    }
    assert!(saw_00519000, "expected 00519000 ceded/YRT premium entries");
    assert!(saw_recovery_death, "expected 00419020 death claim recovery");
    assert!(saw_commission, "expected 00419042 ceding commission income");

    // 1b. Verify domain-level `GeneratedJournalEntry` carries `EmitterKind::Reinsurance`
    // and `sub_account` tags ("coinsurance" / "yrt") on shared account 00519000.
    let reins_periods: Vec<_> = months
        .iter()
        .filter_map(|r| {
            crate::alm::transaction_generator::reinsurance_period_cash_flows(
                r,
                start_date() + chrono::Duration::days(i64::from(r.month) * 30),
            )
        })
        .collect();
    let reins_gen =
        actuarial_math::integration::transaction_generator::generate_transactions_from_cash_flows(
            block_uuid,
            None,
            &reins_periods,
            &mappings,
            "reinsurance_test",
            None,
        )
        .expect("reinsurance generated transactions succeed");
    let prem_ceded_id = chart.get_by_code("00519000").unwrap().id;
    let rec_death_id = chart.get_by_code("00419020").unwrap().id;
    let comm_id = chart.get_by_code("00419042").unwrap().id;
    let mut saw_coins_tag = false;
    let mut saw_yrt_tag = false;
    let mut saw_gen_death = false;
    let mut saw_gen_comm = false;
    for tx in &reins_gen {
        for e in &tx.entries {
            if e.account_id == prem_ceded_id {
                assert_eq!(
                    e.emitter.as_ref().map(|em| em.kind),
                    Some(EmitterKind::Reinsurance)
                );
                if e.sub_account.as_deref() == Some("coinsurance") {
                    saw_coins_tag = true;
                }
                if e.sub_account.as_deref() == Some("yrt") {
                    saw_yrt_tag = true;
                }
            }
            if e.account_id == rec_death_id && e.credit > Decimal::ZERO {
                assert_eq!(
                    e.emitter.as_ref().map(|em| em.kind),
                    Some(EmitterKind::Reinsurance)
                );
                saw_gen_death = true;
            }
            if e.account_id == comm_id && e.credit > Decimal::ZERO {
                assert_eq!(
                    e.emitter.as_ref().map(|em| em.kind),
                    Some(EmitterKind::Reinsurance)
                );
                saw_gen_comm = true;
            }
        }
    }
    assert!(saw_coins_tag, "expected 00519000 sub_account='coinsurance'");
    assert!(saw_yrt_tag, "expected 00519000 sub_account='yrt'");
    assert!(saw_gen_death, "expected 00419020 EmitterKind::Reinsurance");
    assert!(saw_gen_comm, "expected 00419042 EmitterKind::Reinsurance");

    let cash_delta = months[6].ending_asset_portfolio.cash - 100_000.0;
    let sum_ncf: f64 = months.iter().map(|r| r.cash_flows.net_cash_flow).sum();
    assert!(
        (cash_delta - sum_ncf).abs() < 1e-9,
        "AssetPortfolio cash delta ({cash_delta:.6}) must exactly equal Σ net_cash_flow ({sum_ncf:.6})"
    );
    // Reconcile GL Cash 00110100 to `net_cash_flow` per month (within per-leg cent rounding)
    // and cumulatively across the 7-month horizon.
    let mut gl_by_date: BTreeMap<NaiveDate, Decimal> = BTreeMap::new();
    for t in &txns {
        let entry = gl_by_date.entry(t.projection_date).or_insert(Decimal::ZERO);
        for e in &t.entries {
            if e.account_code == "00110100" {
                *entry += e.debit - e.credit;
            }
        }
    }
    for r in months {
        let dt = start_date()
            .checked_add_months(chrono::Months::new(r.month))
            .unwrap();
        let m_gl: f64 = gl_by_date
            .get(&dt)
            .copied()
            .unwrap_or(Decimal::ZERO)
            .to_string()
            .parse()
            .unwrap();
        // Up to 8 cash-settled legs per month × $0.005 half-cent rounding = $0.04 theoretical bound.
        assert!(
            (r.cash_flows.net_cash_flow - m_gl).abs() < 0.04,
            "month {} net_cash_flow ({:.4}) vs GL Cash 00110100 ({:.4}) exceeded cent-rounding bound",
            r.month,
            r.cash_flows.net_cash_flow,
            m_gl
        );
    }
    let gl_cash_f64: f64 = gl_cash_net.to_string().parse().unwrap();
    assert!(
        (cash_delta - gl_cash_f64).abs() < 0.10,
        "AssetPortfolio cash delta ({cash_delta:.4}) != GL Cash 00110100 ({gl_cash_f64:.4})"
    );

    // 2. Non-cash reserve & ceded reserve credit entries (`00219000` vs `reserve_expense`, never Cash).
    let cash_id = chart.get_by_code("00110100").unwrap().id;
    let ceded_res_id = chart.get_by_code("00219000").unwrap().id;
    let res_exp_id = chart.get_by_code("00514050").unwrap().id;
    let emitter = Emitter::new(EmitterKind::AlmBlock, "B");
    let mut ceded_credit_balance = Decimal::ZERO;
    for (i, r) in months.iter().enumerate() {
        let prev = i.checked_sub(1).and_then(|p| months.get(p));
        let entries =
            crate::alm::transaction_generator::reserve_entries(r, prev, &mappings, &emitter)
                .expect("reserve_entries succeeds");
        let dr: Decimal = entries.iter().map(|e| e.debit).sum();
        let cr: Decimal = entries.iter().map(|e| e.credit).sum();
        assert_eq!(dr, cr, "month {i} reserve entries unbalanced");
        for e in &entries {
            assert_ne!(
                e.account_id, cash_id,
                "reserve entries must never post to Cash"
            );
            if e.account_id == ceded_res_id {
                assert_eq!(
                    e.emitter.as_ref().map(|em| em.kind),
                    Some(EmitterKind::Reinsurance)
                );
                ceded_credit_balance += e.debit - e.credit;
            }
        }
        // Verify 00219000 entries pair against reserve_expense.
        let ceded_net: Decimal = entries
            .iter()
            .filter(|e| e.account_id == ceded_res_id)
            .map(|e| e.debit - e.credit)
            .sum();
        if !ceded_net.is_zero() {
            assert!(
                entries.iter().any(|e| {
                    e.account_id == res_exp_id
                        && e.emitter.as_ref().map(|em| em.kind) == Some(EmitterKind::Reinsurance)
                }),
                "00219000 must pair with reserve_expense (00514050)"
            );
        }
    }
    let expected_ending_credit =
        months[6].reinsurance.as_ref().unwrap().reserve_credit["statutory"];
    let gl_credit_f64: f64 = ceded_credit_balance.to_string().parse().unwrap();
    assert!(
        (gl_credit_f64 - expected_ending_credit).abs() < 0.05,
        "cumulative 00219000 balance ({gl_credit_f64:.2}) must match ending reserve_credit ({expected_ending_credit:.2})"
    );
}

// =========================================================================
// #768 (762-C): Pinned AlmOrchestrator reserve & treaty execution evidence
// =========================================================================

const PIN_768_BASELINE: &str = "6865f43ba3934cac80ff23b07f9c0c8037748655";
// Owner-approved `#774` triage / `#808`: sequential Phase-5 reserve reduction now
// runs the exact same `POLICY_CHUNK = 64` chunked fold and trailing `pre_reserves`
// / `pre_reins_credits` merge as parallel mode, collapsing sequential onto the
// unchanged `6865f43b` parallel digests across all four evidence artifacts.
const PINS_768: [(&str, &str); 4] = [
    (
        "reserve_movements",
        "d5655ab7936129b09c1040d2fce6091921f094ceb29dd1f2804791bcc47858b1",
    ),
    (
        "source_months",
        "9c0d5e72a99898c76ad0ef6d3e0e8898b6bf9cddcb6f3ce968204382bbb0ba83",
    ),
    (
        "derived_adjustments",
        "3ad18353eb3ad75dd1336132fbc82fcd0752e9f8f9a718d0f650a4e2fe3f7904",
    ),
    (
        "treaty_reserve_credit",
        "cfa815bab321873cb5d424b553cee9b973a01d6f5a00e555f545febe2f069347",
    ),
];

const POLICY_COUNT_768: usize = 66;
const BLOCK_ID_768: &str = "B768";
const TREATY_ID_768: &str = "C-768";
const PRODUCT_CODE_768: &str = "UL_768";
const CEDED_PCT_768: f64 = 0.30;
const OVERHEAD_768: f64 = 125.0;

#[derive(serde::Serialize)]
struct ReserveMovementEvidence768 {
    release: f64,
    accrual: f64,
    true_up: f64,
    fired: usize,
    carried: usize,
    carried_flat: usize,
    model_tier: actuarial_math::gpvad::ReserveModelTier,
}

#[derive(serde::Serialize)]
struct ReserveMonthEvidence768 {
    month: u32,
    total_reserves: BTreeMap<String, f64>,
    reserve_movements: BTreeMap<String, ReserveMovementEvidence768>,
}

#[derive(serde::Serialize)]
struct ReserveEvidence768 {
    domain: &'static str,
    scenario_id: usize,
    block_id: String,
    months: Vec<ReserveMonthEvidence768>,
}

#[derive(serde::Serialize)]
struct SourceMonthObsEvidence768 {
    scenario_id: usize,
    block_id: String,
    month: u32,
    policy_id: String,
    basis: String,
    produced_kind: actuarial_math::common::ProducedReserveKind,
    amount: f64,
    source_month: Option<u32>,
    source_date: Option<String>,
    method: String,
    edition: String,
    execution_path: String,
}

#[derive(serde::Serialize)]
struct SourceMonthEvidence768 {
    domain: &'static str,
    observations: Vec<SourceMonthObsEvidence768>,
}

#[derive(serde::Serialize)]
struct DerivedObsEvidence768 {
    scenario_id: usize,
    block_id: String,
    month: u32,
    policy_id: String,
    basis: String,
    amount: f64,
    source_month: Option<u32>,
    source_date: Option<String>,
    method: String,
    edition: String,
    execution_path: String,
}

#[derive(serde::Serialize)]
struct DerivedAdjMonthEvidence768 {
    month: u32,
    tax_total: Option<f64>,
    aat_addon_total: Option<f64>,
    expenses_paid: f64,
    net_cash_flow: f64,
    derived_observations: Vec<DerivedObsEvidence768>,
}

#[derive(serde::Serialize)]
struct DerivedAdjustmentEvidence768 {
    domain: &'static str,
    scenario_id: usize,
    block_id: String,
    months: Vec<DerivedAdjMonthEvidence768>,
}

#[derive(serde::Serialize)]
struct TreatyReserveCreditLineEvidence768 {
    scenario_id: usize,
    block_id: String,
    month: u32,
    policy_id: String,
    product_id: String,
    treaty_id: String,
    treaty_kind: String,
    treaty_order: u32,
    expected_applicable: bool,
    active_on_date: bool,
    coverage_id: String,
    basis: Option<String>,
    gross: f64,
    ceded: f64,
    net: f64,
    expected_share: Option<f64>,
    ceded_limit: Option<f64>,
}

#[derive(serde::Serialize)]
struct BlockMonthTreatyCreditEvidence768 {
    scenario_id: usize,
    block_id: String,
    month: u32,
    reserve_credit: BTreeMap<String, f64>,
}

#[derive(serde::Serialize)]
struct TreatyEvidence768 {
    domain: &'static str,
    reserve_credit_lines: Vec<TreatyReserveCreditLineEvidence768>,
    block_reserve_credits: Vec<BlockMonthTreatyCreditEvidence768>,
}

fn require_finite_768(label: &str, value: f64) -> f64 {
    assert!(
        value.is_finite(),
        "nonfinite monetary evidence rejected before serialization: {label} = {value}"
    );
    value
}

fn evidence_sha256_768<T: serde::Serialize>(value: &T) -> String {
    let bytes = serde_json::to_vec(value).expect("serialize canonical evidence to compact JSON");
    actuarial_math::common::sha256_hex(&bytes)
}

fn fixture_policies_768() -> Vec<PolicyStateEntry> {
    const AGES: [u32; 6] = [35, 45, 55, 40, 60, 50];
    const FACES: [f64; 6] = [
        200_000.0, 250_000.0, 300_000.0, 220_000.0, 180_000.0, 275_000.0,
    ];
    const PREMS: [f64; 6] = [1_000.0, 1_200.0, 1_800.0, 1_100.0, 1_500.0, 1_400.0];
    (0..POLICY_COUNT_768)
        .map(|i| {
            let k = i % 6;
            let av = 5_000.0 + ((i % 8) as f64) * 5_000.0;
            pol(
                &format!("P{:03}", i + 1),
                PRODUCT_CODE_768,
                AGES[k],
                FACES[k],
                PREMS[k],
                av,
                12,
            )
        })
        .collect()
}

fn run_orchestrator_reserve_treaty_evidence_768(
    parallel: bool,
    with_overhead: bool,
) -> (
    AlmRunResult,
    Vec<actuarial_math::common::ProducedReserveObservation>,
    Vec<crate::diagnostics::Diagnostic>,
) {
    use crate::alm::block_adjustments::{
        BlockAdjustments, ExpenseAdjustment, ReserveAdjustment, ScheduleEntry,
    };
    use crate::alm::derived_reserve::us_tax_reserve;
    use flexible_engine::InnerLoopFrequency;

    let mort = flat_mort(0.015);
    let ul = UniversalLifeProduct::new(PRODUCT_CODE_768, 45, 250_000.0, 1_200.0);
    let prods: Prods = HashMap::from([(
        PRODUCT_CODE_768.into(),
        Arc::new(BlockProduct::UniversalLife(ul)),
    )]);
    let cfg = if parallel {
        AlmParallelConfig {
            policy_parallel_threshold: 1,
            block_parallel_threshold: 1,
        }
    } else {
        AlmParallelConfig::sequential()
    };
    let mut orch = AlmOrchestrator::with_parallel_config(prods, cfg)
        .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit)
        .with_reinsurance(coins(
            TREATY_ID_768,
            PRODUCT_CODE_768,
            CEDED_PCT_768,
            Some(0.20),
        ))
        .unwrap();
    orch.set_derived_reserves(vec![us_tax_reserve("statutory")]);

    let expense_adjustments = if with_overhead {
        vec![ExpenseAdjustment {
            name: "overhead_768".to_string(),
            amount: OVERHEAD_768,
            schedule: Vec::new(),
        }]
    } else {
        Vec::new()
    };
    orch.set_block_adjustments(HashMap::from([(
        BLOCK_ID_768.to_string(),
        BlockAdjustments {
            expense_adjustments,
            reserve_adjustments: vec![ReserveAdjustment {
                name: "aat_addon".to_string(),
                schedule: vec![
                    ScheduleEntry {
                        month: 0,
                        amount: 5_000.0,
                    },
                    ScheduleEntry {
                        month: 6,
                        amount: 0.0,
                    },
                ],
            }],
        },
    )]));

    let mut il = ul_inner_loop_statutory(&mort, 60);
    il.frequency = InnerLoopFrequency::EveryN(3);
    il.valuations[0].assumptions = FlexibleAssumptions::new(&mort, 0.04)
        .with_max_months(60)
        .with_carry_path();
    let inner = HashMap::from([(PRODUCT_CODE_768.to_string(), il)]);

    let mut blocks = vec![blk(BLOCK_ID_768, 50_000.0, fixture_policies_768())];
    let am = simple_am(&[BLOCK_ID_768]);
    let st: HashMap<String, Box<dyn CreditedRateStrategy>> =
        HashMap::from([(BLOCK_ID_768.to_string(), Box::new(PriorMonthEarned) as _)]);
    let assump: HashMap<String, FlexibleAssumptions<'_>> = HashMap::from([(
        PRODUCT_CODE_768.to_string(),
        FlexibleAssumptions::new(&mort, 0.04),
    )]);
    let col = DiagnosticCollector::new();
    let res = orch.run_with_diagnostics(
        &mut blocks,
        &econ(7),
        &am,
        &st,
        &assump,
        Some(&inner),
        None,
        &col,
    );
    let produced = orch.retained_produced_reserve_observations();
    let diags = col.snapshot();
    (res, produced, diags)
}

fn orchestrator_reserve_treaty_evidence_768(
    parallel: bool,
) -> (
    AlmRunResult,
    Vec<actuarial_math::common::ProducedReserveObservation>,
    Vec<crate::diagnostics::Diagnostic>,
) {
    if parallel {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("build >=2-worker Rayon pool for parallel #768 test");
        pool.install(|| {
            assert!(
                rayon::current_num_threads() >= 2,
                "parallel #768 run must use at least 2 Rayon workers"
            );
            run_orchestrator_reserve_treaty_evidence_768(true, true)
        })
    } else {
        run_orchestrator_reserve_treaty_evidence_768(false, true)
    }
}

fn assert_evidence_and_compute_digests_768(
    parallel: bool,
    mode: &str,
) -> Vec<(&'static str, String)> {
    use actuarial_math::common::{ProducedReserveKind, ReinsuranceFlowKind};
    use std::collections::BTreeSet;

    let (res, produced, diags) = orchestrator_reserve_treaty_evidence_768(parallel);
    let (ctrl_res, _ctrl_produced, ctrl_diags) = if parallel {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("build >=2-worker Rayon pool for control #768 test");
        pool.install(|| run_orchestrator_reserve_treaty_evidence_768(true, false))
    } else {
        run_orchestrator_reserve_treaty_evidence_768(false, false)
    };

    // 1. Run health.
    let bad_diags: Vec<_> = diags
        .iter()
        .filter(|d| matches!(d.severity, Severity::Error | Severity::Critical))
        .collect();
    assert!(
        bad_diags.is_empty(),
        "{mode}: unexpected Error/Critical diagnostics: {bad_diags:?}"
    );
    let bad_ctrl: Vec<_> = ctrl_diags
        .iter()
        .filter(|d| matches!(d.severity, Severity::Error | Severity::Critical))
        .collect();
    assert!(
        bad_ctrl.is_empty(),
        "{mode} control: unexpected Error/Critical diagnostics: {bad_ctrl:?}"
    );
    let rsv_ver = res
        .reserve_coverage_verification
        .as_ref()
        .expect("reserve_coverage_verification must be present");
    assert!(
        rsv_ver.all_passed(),
        "{mode}: reserve coverage verification failed: {:?}",
        rsv_ver.first_differing_event
    );
    let reins_ver = res
        .reinsurance_verification
        .as_ref()
        .expect("reinsurance_verification must be present");
    assert!(
        reins_ver.all_passed(),
        "{mode}: reinsurance verification failed: {:?}",
        reins_ver.first_differing_event
    );
    let months = &res.block_results[BLOCK_ID_768];
    let ctrl_months = &ctrl_res.block_results[BLOCK_ID_768];
    assert_eq!(
        months.len(),
        8,
        "{mode}: expected 8 monthly results (0..=7)"
    );
    assert_eq!(
        ctrl_months.len(),
        8,
        "{mode}: expected 8 control monthly results"
    );

    let expected_policies: BTreeSet<String> = (0..POLICY_COUNT_768)
        .map(|i| format!("P{:03}", i + 1))
        .collect();

    // 2. Scheduled firing & genuine quarterly carry using actual source_month.
    let mut stat_by_month: BTreeMap<u32, Vec<&actuarial_math::common::ProducedReserveObservation>> =
        BTreeMap::new();
    let mut derived_by_month: BTreeMap<
        u32,
        Vec<&actuarial_math::common::ProducedReserveObservation>,
    > = BTreeMap::new();
    let mut stat_m0_by_policy: BTreeMap<String, f64> = BTreeMap::new();
    let mut carried_moved_from_m0 = false;

    for obs in &produced {
        require_finite_768(
            &format!(
                "produced[{}:{}:{}:{}]",
                obs.block_id, obs.month, obs.policy_id, obs.basis
            ),
            obs.amount,
        );
        if obs.block_id == BLOCK_ID_768 && obs.basis == "statutory" {
            stat_by_month.entry(obs.month).or_default().push(obs);
        }
        if obs.block_id == BLOCK_ID_768
            && obs.basis == "tax"
            && obs.produced_kind == ProducedReserveKind::Derived
        {
            derived_by_month.entry(obs.month).or_default().push(obs);
        }
    }

    let mut eligible_gross_stat_by_month: BTreeMap<u32, f64> = BTreeMap::new();
    for m in 0u32..=7 {
        let mr = &months[m as usize];
        let mov = mr
            .reserve_movements
            .get("statutory")
            .unwrap_or_else(|| panic!("{mode}: missing statutory reserve_movement at month {m}"));
        let obs_list = stat_by_month
            .get(&m)
            .unwrap_or_else(|| panic!("{mode}: missing statutory observations at month {m}"));
        let mut seen_policies = BTreeSet::new();
        let mut gross_stat_sum = 0.0;

        let expected_src = match m {
            0..=2 => 0,
            3..=5 => 3,
            6 | 7 => 6,
            _ => unreachable!(),
        };
        let expected_src_date = start_date()
            .checked_add_months(chrono::Months::new(expected_src))
            .unwrap();

        let is_firing = matches!(m, 0 | 3 | 6);
        for obs in obs_list {
            assert!(
                seen_policies.insert(obs.policy_id.clone()),
                "{mode}: duplicate statutory observation for {} at month {m}",
                obs.policy_id
            );
            assert!(
                obs.amount > 0.0,
                "{mode}: expected positive statutory reserve for {} at month {m}, got {}",
                obs.policy_id,
                obs.amount
            );
            assert_eq!(
                obs.source_month,
                Some(expected_src),
                "{mode}: unexpected source_month for {} at month {m}",
                obs.policy_id
            );
            assert_eq!(
                obs.source_date,
                Some(expected_src_date),
                "{mode}: unexpected source_date for {} at month {m}",
                obs.policy_id
            );
            if is_firing {
                assert_eq!(
                    obs.produced_kind,
                    ProducedReserveKind::FreshValuation,
                    "{mode}: expected FreshValuation at firing month {m} for {}",
                    obs.policy_id
                );
                if m == 0 {
                    stat_m0_by_policy.insert(obs.policy_id.clone(), obs.amount);
                }
            } else {
                assert!(
                    matches!(
                        obs.produced_kind,
                        ProducedReserveKind::Carried | ProducedReserveKind::CarriedFlat
                    ),
                    "{mode}: expected Carried/CarriedFlat at carry month {m} for {}, got {:?}",
                    obs.policy_id,
                    obs.produced_kind
                );
                if matches!(m, 1 | 2) && obs.produced_kind == ProducedReserveKind::Carried {
                    let fired0 = stat_m0_by_policy[&obs.policy_id];
                    if (obs.amount - fired0).abs() > 1e-6 {
                        carried_moved_from_m0 = true;
                    }
                }
            }
            gross_stat_sum += obs.amount;
        }
        assert_eq!(
            seen_policies, expected_policies,
            "{mode}: incomplete/mismatched statutory policy population at month {m}"
        );
        eligible_gross_stat_by_month.insert(m, gross_stat_sum);

        if is_firing {
            assert_eq!(mov.fired, POLICY_COUNT_768, "{mode}: month {m} fired count");
            assert_eq!(
                mov.carried + mov.carried_flat,
                0,
                "{mode}: month {m} unexpected carried count"
            );
        } else {
            assert_eq!(mov.fired, 0, "{mode}: month {m} expected fired == 0");
            assert!(
                mov.carried >= 1,
                "{mode}: month {m} expected at least one path carry"
            );
            assert_eq!(
                mov.carried + mov.carried_flat,
                POLICY_COUNT_768,
                "{mode}: month {m} carry total must reconcile to policy count"
            );
        }

        // 3. Derived tax reserve on both firing and carry months.
        let tax_total = *mr
            .total_reserves
            .get("tax")
            .unwrap_or_else(|| panic!("{mode}: missing total_reserves['tax'] at month {m}"));
        require_finite_768(&format!("total_reserves[tax][m={m}]"), tax_total);
        assert!(
            tax_total > 0.0,
            "{mode}: expected positive tax reserve at month {m}, got {tax_total}"
        );
        let derived_obs = derived_by_month
            .get(&m)
            .unwrap_or_else(|| panic!("{mode}: missing Derived tax observations at month {m}"));
        assert!(
            !derived_obs.is_empty(),
            "{mode}: expected Derived tax observations at month {m}"
        );

        // 4. Block adjustments: aat_addon linear run-off m=0..=5, absent m=6..=7; $125 overhead.
        if m <= 5 {
            let expected_addon = 5_000.0 * (1.0 - f64::from(m) / 6.0);
            let actual_addon = *mr
                .total_reserves
                .get("aat_addon")
                .unwrap_or_else(|| panic!("{mode}: missing aat_addon at month {m}"));
            assert!(
                (actual_addon - expected_addon).abs() < 1e-9,
                "{mode}: month {m} aat_addon expected {expected_addon}, got {actual_addon}"
            );
        } else {
            assert!(
                !mr.total_reserves.contains_key("aat_addon"),
                "{mode}: month {m} expected aat_addon absent, got {:?}",
                mr.total_reserves.get("aat_addon")
            );
        }
        let exp_delta =
            mr.cash_flows.expenses_paid - ctrl_months[m as usize].cash_flows.expenses_paid;
        let ncf_delta =
            mr.cash_flows.net_cash_flow - ctrl_months[m as usize].cash_flows.net_cash_flow;
        if m == 0 {
            assert!(
                exp_delta.abs() < 1e-12,
                "{mode}: month 0 opening snapshot should have zero expenses_paid delta, got {exp_delta}"
            );
            assert!(
                ncf_delta.abs() < 1e-12,
                "{mode}: month 0 opening snapshot should have zero net_cash_flow delta, got {ncf_delta}"
            );
        } else {
            assert!(
                (exp_delta - OVERHEAD_768).abs() < 1e-9,
                "{mode}: month {m} expenses_paid overhead delta expected {OVERHEAD_768}, got {exp_delta}"
            );
            assert!(
                (ncf_delta + OVERHEAD_768).abs() < 1e-9,
                "{mode}: month {m} net_cash_flow overhead delta expected -{OVERHEAD_768}, got {ncf_delta}"
            );
        }
    }
    assert!(
        carried_moved_from_m0,
        "{mode}: expected at least one Carried statutory observation at m=1/2 to differ from its m=0 fired value"
    );

    // 5. Treaty C-768 statutory ReserveCredit observations and independent reconciliation.
    let mut observed_credit_by_month: BTreeMap<u32, f64> = BTreeMap::new();
    let mut reserve_credit_lines: Vec<TreatyReserveCreditLineEvidence768> = Vec::new();
    for obs in &res.reinsurance_observations {
        for line in &obs.lines {
            if line.flow_kind == ReinsuranceFlowKind::ReserveCredit {
                require_finite_768("reins.gross", line.gross);
                require_finite_768("reins.ceded", line.ceded);
                require_finite_768("reins.net", line.net);
                if obs.block_id == BLOCK_ID_768
                    && obs.treaty_id == TREATY_ID_768
                    && obs.expected_applicable
                    && line.basis.as_deref() == Some("statutory")
                {
                    assert!(
                        line.ceded > 0.0,
                        "{mode}: expected positive ReserveCredit ceded at month {}",
                        obs.month
                    );
                    *observed_credit_by_month.entry(obs.month).or_insert(0.0) += line.ceded;
                }
                reserve_credit_lines.push(TreatyReserveCreditLineEvidence768 {
                    scenario_id: obs.scenario_id,
                    block_id: obs.block_id.clone(),
                    month: obs.month,
                    policy_id: obs.policy_id.clone(),
                    product_id: obs.product_id.clone(),
                    treaty_id: obs.treaty_id.clone(),
                    treaty_kind: obs.treaty_kind.clone(),
                    treaty_order: obs.treaty_order,
                    expected_applicable: obs.expected_applicable,
                    active_on_date: obs.active_on_date,
                    coverage_id: line.coverage_id.clone(),
                    basis: line.basis.clone(),
                    gross: line.gross,
                    ceded: line.ceded,
                    net: line.net,
                    expected_share: line.expected_share,
                    ceded_limit: line.ceded_limit,
                });
            }
        }
    }
    reserve_credit_lines.sort_by(|a, b| {
        (
            a.scenario_id,
            &a.block_id,
            a.month,
            &a.treaty_id,
            &a.policy_id,
            &a.coverage_id,
            &a.basis,
        )
            .cmp(&(
                b.scenario_id,
                &b.block_id,
                b.month,
                &b.treaty_id,
                &b.policy_id,
                &b.coverage_id,
                &b.basis,
            ))
    });

    let mut block_reserve_credits = Vec::new();
    for m in 0u32..=7 {
        let obs_credit = *observed_credit_by_month.get(&m).unwrap_or_else(|| {
            panic!("{mode}: missing C-768 ReserveCredit observation at month {m}")
        });
        let reported_map = &months[m as usize]
            .reinsurance
            .as_ref()
            .unwrap_or_else(|| panic!("{mode}: missing block reinsurance summary at month {m}"))
            .reserve_credit;
        let reported_credit = *reported_map.get("statutory").unwrap_or_else(|| {
            panic!("{mode}: missing reported reserve_credit['statutory'] at month {m}")
        });
        assert!(
            reported_credit > 0.0,
            "{mode}: expected positive reported reserve_credit['statutory'] at month {m}"
        );
        assert!(
            (obs_credit - reported_credit).abs() < 1e-9,
            "{mode}: month {m} observed ReserveCredit ({obs_credit}) != reported ({reported_credit})"
        );
        let independent_expected = CEDED_PCT_768 * eligible_gross_stat_by_month[&m];
        assert!(
            (obs_credit - independent_expected).abs() < 1e-8,
            "{mode}: month {m} observed ReserveCredit ({obs_credit}) != 0.30 * eligible gross statutory ({independent_expected})"
        );
        let sorted_credit: BTreeMap<String, f64> = reported_map
            .iter()
            .map(|(k, &v)| {
                (
                    k.clone(),
                    require_finite_768(&format!("reserve_credit[{k}][m={m}]"), v),
                )
            })
            .collect();
        block_reserve_credits.push(BlockMonthTreatyCreditEvidence768 {
            scenario_id: 0,
            block_id: BLOCK_ID_768.to_string(),
            month: m,
            reserve_credit: sorted_credit,
        });
    }

    // 6. Build all 4 canonical domain-separated evidence structs.
    let reserve_ev = ReserveEvidence768 {
        domain: "alm_768_reserve_movements_v1",
        scenario_id: 0,
        block_id: BLOCK_ID_768.to_string(),
        months: months
            .iter()
            .map(|mr| ReserveMonthEvidence768 {
                month: mr.month,
                total_reserves: mr
                    .total_reserves
                    .iter()
                    .map(|(k, &v)| {
                        (
                            k.clone(),
                            require_finite_768(&format!("total_reserves[{k}][m={}]", mr.month), v),
                        )
                    })
                    .collect(),
                reserve_movements: mr
                    .reserve_movements
                    .iter()
                    .map(|(k, mov)| {
                        (
                            k.clone(),
                            ReserveMovementEvidence768 {
                                release: require_finite_768(
                                    &format!("mov.release[{k}][m={}]", mr.month),
                                    mov.release,
                                ),
                                accrual: require_finite_768(
                                    &format!("mov.accrual[{k}][m={}]", mr.month),
                                    mov.accrual,
                                ),
                                true_up: require_finite_768(
                                    &format!("mov.true_up[{k}][m={}]", mr.month),
                                    mov.true_up,
                                ),
                                fired: mov.fired,
                                carried: mov.carried,
                                carried_flat: mov.carried_flat,
                                model_tier: mov.model_tier,
                            },
                        )
                    })
                    .collect(),
            })
            .collect(),
    };

    let mut source_obs: Vec<SourceMonthObsEvidence768> = produced
        .iter()
        .map(|o| SourceMonthObsEvidence768 {
            scenario_id: o.scenario_id,
            block_id: o.block_id.clone(),
            month: o.month,
            policy_id: o.policy_id.clone(),
            basis: o.basis.clone(),
            produced_kind: o.produced_kind,
            amount: require_finite_768(
                &format!(
                    "source_obs[{}:{}:{}:{}]",
                    o.block_id, o.month, o.policy_id, o.basis
                ),
                o.amount,
            ),
            source_month: o.source_month,
            source_date: o.source_date.map(|d| d.to_string()),
            method: o.method.clone(),
            edition: o.edition.clone(),
            execution_path: o.execution_path.clone(),
        })
        .collect();
    source_obs.sort_by(|a, b| {
        (
            a.scenario_id,
            &a.block_id,
            a.month,
            &a.policy_id,
            &a.basis,
            a.produced_kind,
            &a.execution_path,
            &a.method,
            &a.edition,
        )
            .cmp(&(
                b.scenario_id,
                &b.block_id,
                b.month,
                &b.policy_id,
                &b.basis,
                b.produced_kind,
                &b.execution_path,
                &b.method,
                &b.edition,
            ))
    });
    let source_ev = SourceMonthEvidence768 {
        domain: "alm_768_source_months_v1",
        observations: source_obs,
    };

    let derived_ev = DerivedAdjustmentEvidence768 {
        domain: "alm_768_derived_adjustments_v1",
        scenario_id: 0,
        block_id: BLOCK_ID_768.to_string(),
        months: months
            .iter()
            .map(|mr| {
                let mut derived_observations: Vec<DerivedObsEvidence768> = derived_by_month
                    .get(&mr.month)
                    .into_iter()
                    .flat_map(|v| v.iter())
                    .map(|o| DerivedObsEvidence768 {
                        scenario_id: o.scenario_id,
                        block_id: o.block_id.clone(),
                        month: o.month,
                        policy_id: o.policy_id.clone(),
                        basis: o.basis.clone(),
                        amount: o.amount,
                        source_month: o.source_month,
                        source_date: o.source_date.map(|d| d.to_string()),
                        method: o.method.clone(),
                        edition: o.edition.clone(),
                        execution_path: o.execution_path.clone(),
                    })
                    .collect();
                derived_observations.sort_by(|a, b| {
                    (a.scenario_id, &a.block_id, a.month, &a.policy_id, &a.basis).cmp(&(
                        b.scenario_id,
                        &b.block_id,
                        b.month,
                        &b.policy_id,
                        &b.basis,
                    ))
                });
                DerivedAdjMonthEvidence768 {
                    month: mr.month,
                    tax_total: mr
                        .total_reserves
                        .get("tax")
                        .copied()
                        .map(|v| require_finite_768(&format!("tax[m={}]", mr.month), v)),
                    aat_addon_total: mr
                        .total_reserves
                        .get("aat_addon")
                        .copied()
                        .map(|v| require_finite_768(&format!("aat_addon[m={}]", mr.month), v)),
                    expenses_paid: require_finite_768(
                        &format!("expenses_paid[m={}]", mr.month),
                        mr.cash_flows.expenses_paid,
                    ),
                    net_cash_flow: require_finite_768(
                        &format!("net_cash_flow[m={}]", mr.month),
                        mr.cash_flows.net_cash_flow,
                    ),
                    derived_observations,
                }
            })
            .collect(),
    };

    let treaty_ev = TreatyEvidence768 {
        domain: "alm_768_treaty_reserve_credit_v1",
        reserve_credit_lines,
        block_reserve_credits,
    };

    vec![
        ("reserve_movements", evidence_sha256_768(&reserve_ev)),
        ("source_months", evidence_sha256_768(&source_ev)),
        ("derived_adjustments", evidence_sha256_768(&derived_ev)),
        ("treaty_reserve_credit", evidence_sha256_768(&treaty_ev)),
    ]
}

fn check_768_pins(parallel: bool, mode: &str, expected: &[(&str, &str); 4]) {
    let actual = assert_evidence_and_compute_digests_768(parallel, mode);
    println!("=== #768 baseline={PIN_768_BASELINE} mode={mode} ===");
    for (name, digest) in &actual {
        println!("  {name}: {digest}");
    }
    let mut mismatches = Vec::new();
    for ((exp_name, exp_digest), (act_name, act_digest)) in expected.iter().zip(actual.iter()) {
        assert_eq!(exp_name, act_name, "pin ordering mismatch");
        if exp_digest != act_digest {
            mismatches.push((*exp_name, *exp_digest, act_digest.as_str()));
        }
    }
    assert!(
        mismatches.is_empty(),
        "PIN_768 mismatch ({mode} vs baseline {PIN_768_BASELINE}):\n{}",
        mismatches
            .iter()
            .map(|(n, e, a)| format!("  {n}: expected={e} actual={a}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn alm_reserve_treaty_evidence_sequential_matches_6865f43b_pins() {
    check_768_pins(false, "sequential", &PINS_768);
}

#[test]
fn alm_reserve_treaty_evidence_parallel_matches_6865f43b_pins() {
    check_768_pins(true, "parallel", &PINS_768);
}

#[test]
fn alm_reserve_treaty_evidence_seq_and_par_match_bit_identically() {
    let seq = assert_evidence_and_compute_digests_768(false, "sequential_parity");
    let par = assert_evidence_and_compute_digests_768(true, "parallel_parity");
    assert_eq!(
        seq, par,
        "all four #768 evidence digests must match bit-identically across seq and par"
    );
}
