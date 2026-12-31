//! Integration tests for discrete stochastic outer-loop decrements (`#451`, PR 2).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use actuarial_math::annuity::{DeferredAnnuityTemplate, FixedAnnuityTemplate};
use actuarial_math::common::ReconciliationMode;
use actuarial_math::fixed::{
    FixedProductTemplate, NetLevelReserves, crvm_whole_life_reserves, whole_life_values,
};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::DecrementMode;
use actuarial_math::policy_month::conventions::monthly_rate;
use actuarial_math::policy_month::fund::{CoiMode, Fund};
use actuarial_math::policy_month::iswl::CoiRateBasis;
use actuarial_math::policy_month::iswl_template::{IswlCell, IswlTemplate, LoadDesign};
use actuarial_math::policy_month::par_wl::{Election, ParWlCell, ParWlState};
use actuarial_math::policy_month::par_wl_template::ParWlTemplate;
use actuarial_math::reinsurance::{
    CoinsuranceTreaty, ReinsuranceConfig, Treaty, TreatyAssignment, YrtTreaty,
};
use actuarial_math::scenario::generator::{GeneratedMonth, GeneratedScenario};
use chrono::NaiveDate;
use flexible_engine::assumption_bundle::{Frequency, InflationConfig, InflationMode};
use flexible_engine::assumptions::resolved::ResolvedExpenses;
use flexible_engine::expense_category::{DurationRow, ExpenseCategory};
use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState, UniversalLifeProduct};

use crate::ChartOfAccounts;
use crate::alm::credited_rate::{CreditedRateStrategy, PriorMonthEarned};
use crate::alm::scenario_runner::{ScenarioRunConfig, ScenarioRunner};
use crate::alm::types::{
    AlmRunConfig, AlmRunResult, AlmValidationError, AssetPortfolio, BlockState, ContractState,
    DividendScaleBook, DividendScaleOpening, EconomicScenario, MonthlyEconomicData,
    PolicyStateEntry,
};
use crate::alm::{
    AlmOrchestrator, AlmParallelConfig, AlmTransactionConfig, AssetModel, BlockProduct,
    DeferredAnnuityBlockProduct, FixedBlockProduct, FixedReserveSchedule, IswlBlockProduct,
    IswlReserveSchedule, ParWlBlockProduct, ParWlReserveSchedule, SimpleAssetModel,
    build_mappings_from_product_config, generate_alm_transactions,
    validate_alm_run_with_decrement_mode,
};
use crate::diagnostics::{DiagnosticCollector, Severity};

fn start() -> NaiveDate {
    NaiveDate::from_ymd_opt(2025, 1, 1).unwrap()
}

fn mort(q: f64) -> MortalityAssumptionSet {
    let tbl = MortalityTable::new(vec![q; 21 * 80], 40, 60, 80, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &tbl,
        &[],
    ))
}

fn econ(months: u32) -> EconomicScenario {
    EconomicScenario {
        months: (0..=months)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: None,
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            })
            .collect(),
    }
}

fn cfg(months: u32) -> AlmRunConfig {
    AlmRunConfig {
        projection_months: months,
        seed_credited_rate: 0.04,
        economic_scenario: econ(months),
        projection_start_date: start(),
    }
}

fn asset_models(bid: &str) -> HashMap<String, Box<dyn AssetModel>> {
    HashMap::from([(
        bid.into(),
        Box::new(SimpleAssetModel) as Box<dyn AssetModel>,
    )])
}

fn strategies(bid: &str) -> HashMap<String, Box<dyn CreditedRateStrategy>> {
    HashMap::from([(
        bid.into(),
        Box::new(PriorMonthEarned) as Box<dyn CreditedRateStrategy>,
    )])
}

fn empty_block(bid: &str, policies: Vec<PolicyStateEntry>) -> BlockState {
    BlockState {
        block_id: bid.into(),
        asset_portfolio: AssetPortfolio::new(100_000.0),
        policies,
        credited_rates: BTreeMap::new(),
        earned_rate_history: Vec::new(),
        credited_rate_history: Vec::new(),
        credited_rate_histories: BTreeMap::new(),
        dividend_scales: BTreeMap::new(),
        month_results: Vec::new(),
    }
}

fn fixed_term_product(code: &str) -> Arc<BlockProduct> {
    Arc::new(BlockProduct::Fixed(FixedBlockProduct {
        product_code: code.into(),
        issue_age: 45,
        template: FixedProductTemplate::Term {
            term_years: 20,
            is_decreasing: false,
            premium_term: None,
        },
        characteristics: HashMap::new(),
        loan_utilization: 0.0,
    }))
}

fn term_entry(id: &str, pk: &str, pid: &str, face: f64, inforce: f64) -> PolicyStateEntry {
    let mut state = PolicyState::with_details(0.0, face, 45);
    state.inforce = inforce;
    PolicyStateEntry {
        policy_id: id.into(),
        state,
        product_key: pk.into(),
        product_id: pid.into(),
        overrides: PolicyOverrides {
            face_amount: face,
            annual_premium: face * 0.01,
            premium_mode: Some(12),
            minimum_monthly_premium: None,
        },
        issue_date: start(),
        vul_returns: None,
        contract: ContractState::None,
    }
}

fn zero_expenses() -> ResolvedExpenses {
    ResolvedExpenses::new(
        "zero".into(),
        InflationConfig {
            mode: InflationMode::Flat,
            base_date: None,
            rate: Some(0.0),
            vector: None,
            vector_frequency: Frequency::default(),
            scenario_index: None,
            real_rate: None,
            margin: None,
            rationale: String::new(),
        },
        vec![ExpenseCategory {
            name: "maint".into(),
            deferrable: false,
            durations: vec![DurationRow {
                from: 1,
                per_policy: 0.0,
                ..Default::default()
            }],
            ..Default::default()
        }],
    )
}

fn assert_reconciled(label: &str, res: &AlmRunResult) {
    assert!(
        !res.diagnostics
            .iter()
            .any(|d| d.severity == Severity::Critical),
        "{label} critical diagnostics: {:?}",
        res.diagnostics
    );
    let pop = res
        .population_verification
        .as_ref()
        .expect("population_verification");
    assert!(pop.all_passed(), "{label} POP: {:?}", pop.exceptions);
    let cv = res
        .contract_value_verification
        .as_ref()
        .expect("contract_value_verification");
    assert!(cv.all_passed(), "{label} AV: {:?}", cv.exceptions);
    let rsv = res
        .reserve_coverage_verification
        .as_ref()
        .expect("reserve_coverage_verification");
    assert!(rsv.all_passed(), "{label} RSV: {:?}", rsv.exceptions);
    let ast = res.asset_verification.as_ref().expect("asset_verification");
    assert!(ast.all_passed(), "{label} AST: {:?}", ast.exceptions);
}

#[test]
fn validate_alm_run_with_decrement_mode_rejects_non_binary_initial_inforce() {
    let m = mort(0.05);
    let pk = "TERM";
    let prods = HashMap::from([(pk.into(), fixed_term_product("TERM"))]);
    let am = asset_models("B");
    let st = strategies("B");
    let assump = HashMap::from([(pk.into(), FlexibleAssumptions::new(&m, 0.04))]);
    let run_cfg = cfg(3);

    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.5, 0.5, 1.5] {
        let blocks = vec![empty_block(
            "B",
            vec![term_entry("P_BAD", pk, "TERM", 100_000.0, bad)],
        )];
        let err = validate_alm_run_with_decrement_mode(
            &blocks,
            &run_cfg,
            &am,
            &st,
            &prods,
            &assump,
            None,
            None,
            DecrementMode::DiscreteStochastic { seed: 7 },
        )
        .unwrap_err();
        assert!(
            err.iter().any(|e| matches!(
                e,
                AlmValidationError::NonBinaryInitialInforce {
                    block_id,
                    policy_id,
                    inforce,
                } if block_id == "B"
                    && policy_id == "P_BAD"
                    && (inforce.to_bits() == bad.to_bits() || (inforce.is_nan() && bad.is_nan()))
            )),
            "expected NonBinaryInitialInforce for {bad}: {err:?}"
        );
    }

    // 0.0 and 1.0 are accepted under DiscreteStochastic; 0.5 is accepted under ExpectedFractional.
    let binary_blocks = vec![empty_block(
        "B",
        vec![
            term_entry("P0", pk, "TERM", 100_000.0, 0.0),
            term_entry("P1", pk, "TERM", 100_000.0, 1.0),
        ],
    )];
    assert!(
        validate_alm_run_with_decrement_mode(
            &binary_blocks,
            &run_cfg,
            &am,
            &st,
            &prods,
            &assump,
            None,
            None,
            DecrementMode::DiscreteStochastic { seed: 7 },
        )
        .is_ok()
    );
    let frac_blocks = vec![empty_block(
        "B",
        vec![term_entry("PF", pk, "TERM", 100_000.0, 0.5)],
    )];
    assert!(
        validate_alm_run_with_decrement_mode(
            &frac_blocks,
            &run_cfg,
            &am,
            &st,
            &prods,
            &assump,
            None,
            None,
            DecrementMode::ExpectedFractional,
        )
        .is_ok()
    );
}

#[test]
fn all_five_product_families_reconcile_under_full_audit_and_inline() {
    let m = mort(0.25);
    let exp = zero_expenses();
    let factors: Vec<f64> = (0..75).map(|y| (0.02 * y as f64).min(0.9)).collect();
    let crvm = crvm_whole_life_reserves(45, None, 100, &m, 0.04).unwrap();
    let mode = DecrementMode::DiscreteStochastic { seed: 451 };
    let chart = ChartOfAccounts::from_standard_accounts();
    let mappings = build_mappings_from_product_config(
        &toml::from_str(include_str!("../../../config/product_mappings.toml")).unwrap(),
        &chart,
        None,
    )
    .unwrap();

    // Helper runs a family under both FullAudit and InlineInvariants and checks 0-ULP agreement.
    let check_family = |name: &str,
                        mut orch: AlmOrchestrator,
                        mut blocks: Vec<BlockState>,
                        fa: FlexibleAssumptions<'_>,
                        pk: &str,
                        check_acc: bool| {
        let bid = blocks[0].block_id.clone();
        let am = asset_models(&bid);
        let st = strategies(&bid);
        let assump = HashMap::from([(pk.into(), fa)]);
        let run_cfg = cfg(6);
        let mut results = Vec::new();
        for rm in [
            ReconciliationMode::FullAudit,
            ReconciliationMode::InlineInvariants,
        ] {
            let mut b = blocks.clone();
            orch = orch.with_decrement_mode(mode).with_reconciliation_mode(rm);
            let res = orch.run_with_diagnostics(
                &mut b,
                &run_cfg,
                &am,
                &st,
                &assump,
                None,
                None,
                &DiagnosticCollector::new(),
            );
            assert_reconciled(&format!("{name}/{rm:?}"), &res);
            for p in &b[0].policies {
                assert!(p.state.inforce == 0.0 || p.state.inforce == 1.0, "{name}");
            }
            if check_acc {
                let txns = generate_alm_transactions(
                    &res.block_results[&bid],
                    &AlmTransactionConfig {
                        block_id: uuid::Uuid::new_v4(),
                        projection_run_id: None,
                        projection_start_date: start(),
                        account_mappings: mappings.clone(),
                    },
                    &chart,
                )
                .unwrap();
                for t in &txns {
                    let dr: rust_decimal::Decimal = t.entries.iter().map(|e| e.debit).sum();
                    let cr: rust_decimal::Decimal = t.entries.iter().map(|e| e.credit).sum();
                    assert_eq!(dr, cr, "{name} unbalanced txn");
                }
            }
            results.push(res);
        }
        for (a, b) in results[0].block_results[&bid]
            .iter()
            .zip(&results[1].block_results[&bid])
        {
            assert_eq!(a.total_eom_inforce.to_bits(), b.total_eom_inforce.to_bits());
            assert_eq!(
                a.cash_flows.death_claims_paid.to_bits(),
                b.cash_flows.death_claims_paid.to_bits()
            );
        }
        blocks.clear();
    };

    // 1. UniversalLife
    let ul = UniversalLifeProduct::new("UL", 45, 100_000.0, 2_400.0);
    let ul_pols: Vec<_> = (0..8)
        .map(|i| PolicyStateEntry {
            policy_id: format!("U{i}"),
            state: PolicyState::with_details(10_000.0, 100_000.0, 45),
            product_key: "UL".into(),
            product_id: "UL".into(),
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 2_400.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            issue_date: start(),
            vul_returns: None,
            contract: ContractState::None,
        })
        .collect();
    check_family(
        "ul",
        AlmOrchestrator::new(HashMap::from([(
            "UL".into(),
            Arc::new(BlockProduct::UniversalLife(ul)),
        )])),
        vec![empty_block("UL", ul_pols)],
        FlexibleAssumptions::new(&m, 0.04),
        "UL",
        true,
    );

    // 2. Fixed (Term with FixedReserveSchedule)
    let mut fixed_orch =
        AlmOrchestrator::new(HashMap::from([("TERM".into(), fixed_term_product("TERM"))]));
    fixed_orch.fixed_reserves.insert(
        "TERM".into(),
        Arc::new(FixedReserveSchedule {
            basis: "statutory".into(),
            reserves: NetLevelReserves {
                net_premium: 0.01,
                terminal: vec![0.02; 25],
            },
        }),
    );
    let fixed_pols: Vec<_> = (0..8)
        .map(|i| term_entry(&format!("F{i}"), "TERM", "TERM", 100_000.0, 1.0))
        .collect();
    check_family(
        "fixed",
        fixed_orch,
        vec![empty_block("TERM", fixed_pols)],
        FlexibleAssumptions::new(&m, 0.04),
        "TERM",
        true,
    );

    // 3. DeferredAnnuity (FixedAnnuityTemplate)
    let da = DeferredAnnuityBlockProduct::new(
        "MYGA".into(),
        55,
        DeferredAnnuityTemplate::Fixed(FixedAnnuityTemplate {
            product_code: "MYGA".into(),
            declared_rate: 0.04,
            gmir: 0.01,
            guarantee_years: 5,
            nonforfeiture_rate: 0.02,
            surrender_charge: vec![0.05],
            free_withdrawal_pct: 0.10,
        }),
        HashMap::new(),
    );
    let da_pols: Vec<_> = (0..8)
        .map(|i| PolicyStateEntry {
            policy_id: format!("D{i}"),
            state: PolicyState::with_details(25_000.0, 0.0, 55),
            product_key: "MYGA".into(),
            product_id: "MYGA".into(),
            overrides: PolicyOverrides {
                face_amount: 0.0,
                annual_premium: 25_000.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: start(),
            vul_returns: None,
            contract: ContractState::DeferredAnnuity {
                state: actuarial_math::policy_month::deferred_annuity::DeferredAnnuityState {
                    account_value: 25_000.0,
                    ..Default::default()
                },
            },
        })
        .collect();
    check_family(
        "da",
        AlmOrchestrator::new(HashMap::from([(
            "MYGA".into(),
            Arc::new(BlockProduct::DeferredAnnuity(da)),
        )])),
        vec![empty_block("MYGA", da_pols)],
        FlexibleAssumptions::new(&m, 0.04),
        "MYGA",
        false,
    );

    // 4. ISWL
    let iswl = IswlBlockProduct {
        product_code: "ISWL".into(),
        issue_age: 45,
        template: IswlTemplate {
            premium_years: 100,
            cash_value_factors: factors.clone(),
            guaranteed_rate: 0.03,
            coi_rates: "unused".into(),
            coi_rate_basis: CoiRateBasis::Monthly,
            coi_mode: CoiMode::Monthly,
            load_design: LoadDesign::NetPremium {
                net_premium_per_unit_table: "unused".into(),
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
    let mut iswl_orch = AlmOrchestrator::new(HashMap::from([(
        "ISWL".into(),
        Arc::new(BlockProduct::Iswl(iswl)),
    )]));
    iswl_orch.iswl_reserves.insert(
        "ISWL".into(),
        Arc::new(IswlReserveSchedule {
            basis: "statutory".into(),
            crvm_terminal: crvm.terminal.clone(),
            cash_value_factors: factors.clone(),
        }),
    );
    let iswl_pols: Vec<_> = (0..8)
        .map(|i| PolicyStateEntry {
            policy_id: format!("I{i}"),
            state: PolicyState::with_details(0.0, 100_000.0, 45),
            product_key: "ISWL".into(),
            product_id: "ISWL".into(),
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 2_400.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            issue_date: start(),
            vul_returns: None,
            contract: ContractState::Iswl {
                fund: Fund { value: 5_000.0 },
                charge_excess_total: 0.0,
                offset_elected: false,
                loan: None,
            },
        })
        .collect();
    check_family(
        "iswl",
        iswl_orch,
        vec![empty_block("ISWL", iswl_pols)],
        FlexibleAssumptions::new(&m, 0.04),
        "ISWL",
        false,
    );

    // 5. Par WL
    let par = ParWlBlockProduct {
        product_code: "PAR".into(),
        issue_age: 45,
        template: ParWlTemplate {
            premium_years: 100,
            cash_value_factors: factors.clone(),
            minimum_accumulation_rate: 0.03,
            loan: None,
        },
        characteristics: HashMap::new(),
        loan_utilization: 0.0,
    };
    let mut par_orch = AlmOrchestrator::new(HashMap::from([(
        "PAR".into(),
        Arc::new(BlockProduct::ParWl(par)),
    )]));
    par_orch.par_wl_reserves.insert(
        "PAR".into(),
        Arc::new(ParWlReserveSchedule {
            basis: "statutory".into(),
            crvm_terminal: crvm.terminal.clone(),
            cash_value_factors: factors.clone(),
            cell: Arc::new(ParWlCell {
                base_reserve: ParWlCell::base_reserve_by_year(&crvm.terminal, &factors),
                dividend_bundle: "div".into(),
                expected_interest: 0.04,
                expected_mortality: Arc::new(m.clone()),
                guaranteed: whole_life_values(45, None, &m, 0.03).unwrap(),
                valuation: whole_life_values(45, None, &m, 0.04).unwrap(),
            }),
            expected_expenses: Arc::new(exp.clone()),
        }),
    );
    let par_pols: Vec<_> = (0..8)
        .map(|i| PolicyStateEntry {
            policy_id: format!("W{i}"),
            state: PolicyState::with_details(0.0, 100_000.0, 45),
            product_key: "PAR".into(),
            product_id: "PAR".into(),
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 2_400.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            issue_date: start(),
            vul_returns: None,
            contract: ContractState::ParWl {
                state: ParWlState::default(),
                election: Election {
                    accumulate: 1.0,
                    ..Election::default()
                },
                loan: None,
            },
        })
        .collect();
    let mut par_block = empty_block("PAR", par_pols);
    par_block.dividend_scales.insert(
        "PAR".into(),
        DividendScaleBook::open(
            &DividendScaleOpening {
                interest_rate: 0.05,
                expense_per_unit: 0.0,
                deposit_rate: 0.04,
                ytd_income: 0.0,
                ytd_base: 0.0,
                ytd_expected_expense: 0.0,
                ytd_actual_expense: 0.0,
            },
            0.0,
            0.0,
        ),
    );
    check_family(
        "par_wl",
        par_orch,
        vec![par_block],
        FlexibleAssumptions::new(&m, 0.04).with_expenses(&exp),
        "PAR",
        false,
    );
}

#[test]
fn seq_rayon_parity_and_policy_order_shuffle_invariance() {
    let m = mort(0.20);
    let pk = "TERM";
    let prods = HashMap::from([(pk.into(), fixed_term_product("TERM"))]);
    let assump = HashMap::from([(pk.into(), FlexibleAssumptions::new(&m, 0.04))]);
    let pols: Vec<_> = (0..128)
        .map(|i| term_entry(&format!("P{i:03}"), pk, "TERM", 100_000.0, 1.0))
        .collect();
    let mut rev_pols = pols.clone();
    rev_pols.reverse();
    let mode = DecrementMode::DiscreteStochastic { seed: 99 };
    let run_cfg = cfg(6);

    let run_one = |par: bool, p: Vec<PolicyStateEntry>| {
        let mut b = vec![empty_block("B", p)];
        let orch = AlmOrchestrator::with_parallel_config(
            prods.clone(),
            AlmParallelConfig {
                policy_parallel_threshold: if par { 16 } else { usize::MAX },
                ..AlmParallelConfig::sequential()
            },
        )
        .with_decrement_mode(mode);
        let res = orch.run_with_diagnostics(
            &mut b,
            &run_cfg,
            &asset_models("B"),
            &strategies("B"),
            &assump,
            None,
            None,
            &DiagnosticCollector::new(),
        );
        assert_reconciled("parity", &res);
        let states: BTreeMap<_, _> = b[0]
            .policies
            .iter()
            .map(|e| (e.policy_id.clone(), e.state.inforce.to_bits()))
            .collect();
        (res, states)
    };

    let (seq, seq_s) = run_one(false, pols.clone());
    let (par, par_s) = run_one(true, pols);
    let (shuf, shuf_s) = run_one(true, rev_pols);
    assert_eq!(seq_s, par_s);
    assert_eq!(seq_s, shuf_s);
    for m_idx in 0..seq.block_results["B"].len() {
        let a = &seq.block_results["B"][m_idx];
        let b = &par.block_results["B"][m_idx];
        let c = &shuf.block_results["B"][m_idx];
        assert_eq!(
            a.cash_flows.death_claims_paid.to_bits(),
            b.cash_flows.death_claims_paid.to_bits()
        );
        assert_eq!(a.total_eom_inforce.to_bits(), b.total_eom_inforce.to_bits());
        assert_eq!(
            a.cash_flows.death_claims_paid,
            c.cash_flows.death_claims_paid
        );
        assert_eq!(a.total_eom_inforce, c.total_eom_inforce);
    }
}

fn quantile(sorted: &[f64], q: f64) -> f64 {
    let idx = ((sorted.len() as f64 - 1.0) * q).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[test]
fn scenario_runner_lln_concentration_variance_and_yrt_tail() {
    let q_ann = 0.70;
    let p_m = monthly_rate(q_ann);
    let m = mort(q_ann);
    let pk = "TERM";
    let prods = HashMap::from([(pk.into(), fixed_term_product("TERM"))]);
    let assump = HashMap::from([(pk.into(), FlexibleAssumptions::new(&m, 0.04))]);
    let n = 240_usize;
    let scenarios: Vec<_> = (0..n as u32)
        .map(|i| GeneratedScenario {
            scenario_index: i,
            months: (0..=1)
                .map(|mo| GeneratedMonth {
                    month: mo,
                    risk_free_rate: 0.04,
                    credit_spread: 0.01,
                    yield_curve: vec![(3, 0.04), (120, 0.045)],
                    equity_return: None,
                    asset_class_returns: None,
                    factor_values: [0.02, 0.01, 0.005],
                    derived: Vec::new(),
                })
                .collect(),
        })
        .collect();
    let sc_cfg = ScenarioRunConfig {
        projection_months: 1,
        seed_credited_rate: 0.04,
        projection_start_date: start(),
    };
    let am = asset_models("B");
    let st = strategies("B");

    let run_mc = |faces: &[f64], reins: Option<ReinsuranceConfig>| {
        let pols: Vec<_> = faces
            .iter()
            .enumerate()
            .map(|(i, &f)| term_entry(&format!("P{i:02}"), pk, "TERM", f, 1.0))
            .collect();
        let initial = vec![empty_block("B", pols)];
        let mut orch = AlmOrchestrator::new(prods.clone())
            .with_decrement_mode(DecrementMode::DiscreteStochastic { seed: 451 });
        if let Some(rc) = reins.clone() {
            orch = orch.with_reinsurance(rc).unwrap();
        }
        let mc = ScenarioRunner::run(
            &scenarios, &sc_cfg, &initial, &orch, &am, &st, &assump, None, None,
        );
        let mut frac_orch = AlmOrchestrator::new(prods.clone());
        if let Some(rc) = reins {
            frac_orch = frac_orch.with_reinsurance(rc).unwrap();
        }
        let mut frac_b = initial.clone();
        let frac = frac_orch.run_with_diagnostics(
            &mut frac_b,
            &cfg(1),
            &am,
            &st,
            &assump,
            None,
            None,
            &DiagnosticCollector::new(),
        );
        (mc, frac)
    };

    let homo_faces = vec![100_000.0; 20];
    let mut top_faces = vec![2_000_000.0 / 38.0; 19]; // exact sum = 1,000,000
    top_faces.push(1_000_000.0);

    let check_moments = |label: &str, faces: &[f64], claims: &[f64]| {
        let mean_cf: f64 = faces.iter().map(|f| f * p_m).sum();
        let var_cf: f64 = faces.iter().map(|f| f * f * p_m * (1.0 - p_m)).sum();
        let se = |k: usize| (var_cf / k as f64).sqrt();
        let mean60 = claims[..60].iter().sum::<f64>() / 60.0;
        let mean240 = claims.iter().sum::<f64>() / claims.len() as f64;
        assert!(se(240) < se(60));
        assert!((mean60 - mean_cf).abs() <= 4.0 * se(60), "{label} N=60");
        assert!((mean240 - mean_cf).abs() <= 4.0 * se(240), "{label} N=240");
        let emp_var =
            claims.iter().map(|c| (c - mean240).powi(2)).sum::<f64>() / (claims.len() - 1) as f64;
        assert!(
            emp_var >= 0.50 * var_cf && emp_var <= 1.60 * var_cf,
            "{label} emp_var={emp_var} var_cf={var_cf}"
        );
        emp_var
    };

    let (homo_mc, _) = run_mc(&homo_faces, None);
    let homo_claims: Vec<f64> = homo_mc
        .scenario_results
        .iter()
        .map(|(_, r)| r.block_results["B"][1].cash_flows.death_claims_paid)
        .collect();
    let v_homo = check_moments("homo", &homo_faces, &homo_claims);

    let (top_mc, _) = run_mc(&top_faces, None);
    let top_gross: Vec<f64> = top_mc
        .scenario_results
        .iter()
        .map(|(_, r)| r.block_results["B"][1].cash_flows.death_claims_paid)
        .collect();
    let v_top = check_moments("top", &top_faces, &top_gross);
    assert!(v_top > 3.0 * v_homo, "v_top={v_top} v_homo={v_homo}");

    // Coinsurance pairing (#447 + #451).
    let coins_cfg = ReinsuranceConfig {
        treaties: vec![Treaty::Coinsurance(CoinsuranceTreaty {
            treaty_id: "C1".into(),
            ceded_percentage: 0.30,
            commission_rate: Some(0.10),
            effective_date: start(),
            expiry_date: None,
        })],
        assignments: vec![TreatyAssignment {
            treaty_id: "C1".into(),
            product_codes: vec!["TERM".into()],
        }],
    };
    let (coins_mc, _) = run_mc(&top_faces, Some(coins_cfg));
    for (_, r) in &coins_mc.scenario_results {
        let rv = r.reinsurance_verification.as_ref().unwrap();
        assert!(rv.all_passed(), "{:?}", rv.exceptions);
        let m1 = &r.block_results["B"][1];
        let ceded = m1.reinsurance.as_ref().unwrap().by_treaty["C1"]
            .flows
            .ceded_death_claim;
        assert!((ceded - 0.30 * m1.cash_flows.death_claims_paid).abs() < 1e-6);
    }

    // YRT retention-limit tail comparison (500k vs 100k retention).
    let net_yrt = |ret: f64| {
        let ycfg = ReinsuranceConfig {
            treaties: vec![Treaty::Yrt(YrtTreaty {
                treaty_id: "Y1".into(),
                retention: ret,
                yrt_rates: vec![1.0; 121],
                min_age: 0,
                effective_date: start(),
                expiry_date: None,
            })],
            assignments: vec![TreatyAssignment {
                treaty_id: "Y1".into(),
                product_codes: vec!["TERM".into()],
            }],
        };
        let (mc, frac) = run_mc(&top_faces, Some(ycfg));
        let mut nets = Vec::with_capacity(n);
        for (_, r) in &mc.scenario_results {
            let rv = r.reinsurance_verification.as_ref().unwrap();
            assert!(rv.all_passed(), "{:?}", rv.exceptions);
            let m1 = &r.block_results["B"][1];
            let ceded = m1.reinsurance.as_ref().unwrap().by_treaty["Y1"]
                .flows
                .ceded_death_claim;
            nets.push(m1.cash_flows.death_claims_paid - ceded);
        }
        let fm1 = &frac.block_results["B"][1];
        let f_ceded = fm1.reinsurance.as_ref().unwrap().by_treaty["Y1"]
            .flows
            .ceded_death_claim;
        let f_net = fm1.cash_flows.death_claims_paid - f_ceded;
        let mean_net = nets.iter().sum::<f64>() / nets.len() as f64;
        let net_var: f64 = top_faces
            .iter()
            .map(|&f| f.min(ret))
            .map(|rf| rf * rf * p_m * (1.0 - p_m))
            .sum();
        assert!((mean_net - f_net).abs() <= 4.0 * (net_var / n as f64).sqrt());
        nets.sort_by(f64::total_cmp);
        nets
    };
    let mut g_sorted = top_gross.clone();
    g_sorted.sort_by(f64::total_cmp);
    let n500 = net_yrt(500_000.0);
    let n100 = net_yrt(100_000.0);
    for q in [0.95, 0.99, 1.0] {
        assert!(quantile(&n500, q) < quantile(&g_sorted, q), "q={q}");
        assert!(quantile(&n100, q) <= quantile(&n500, q), "q={q}");
    }
}
