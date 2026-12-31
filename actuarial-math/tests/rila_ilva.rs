//! Registered Index-Linked Annuity (RILA / NAIC ILVA) parity and integration
//! tests (`spec/rila`, issue #158).
//!
//! Covers:
//! - JIPF / lifelib golden payoff table for all four crediting strategies
//!   (`BufferCap`, `FloorCap`, `BufferStep`, `BufferEdge`), including exact
//!   closed-set discontinuity boundaries.
//! - Multi-year term-end crediting with signed (positive and negative)
//!   `fund_growth` / `interest_credited`.
//! - Book AV mode: term-end-only elective withdrawals, proportional `IA` / ROP
//!   scaling, ROP death benefit age cutoff, and Model #805 MGSV floor.
//! - AG 54 Hypothetical Portfolio mode: `tau = T` and `tau = 0` boundary
//!   identities for all four strategies, mid-term elective withdrawals with
//!   proportional scaling and exact ledger balance reconciliation, Model #805
//!   MGSV exemption, and Transfer Period stub.
//! - Scenario equity path override (`CreditingTerms::IndexLinked`).
//! - Shipped `config/product_mappings.toml` parsing for `RILA_BUFFER` and
//!   `RILA_AG54`.

use std::collections::HashMap;

use actuarial_math::annuity::{
    Ag54Params, Crediting, DeferredAnnuitySpec, DeferredAnnuityTemplate, MgsvTerms, RilaCrediting,
    RilaStrategy, rila,
};
use actuarial_math::fixed::ProjectionAssumptions;
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::deferred_annuity::{
    CreditState, CreditingTerms, DeferredAnnuityFamily, DeferredAnnuityFlows, DeferredAnnuityState,
};
use actuarial_math::policy_month::{
    MonthStep, PolicyClock, PolicyMonthState, PremiumTerms, step_month,
};
use actuarial_math::product::mappings::ProductMappingConfig;
use actuarial_math::scenario::asset_class::AssetClass;
use actuarial_math::scenario::vul_returns::VulReturnAssumption;

type State = PolicyMonthState<DeferredAnnuityState>;

const PREMIUM: f64 = 100_000.0;

fn no_mortality() -> MortalityAssumptionSet {
    let table = MortalityTable::new(vec![0.0; 76 * 50], 20, 95, 50, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn zero_assumptions(mort: &MortalityAssumptionSet) -> ProjectionAssumptions<'_> {
    ProjectionAssumptions {
        mortality: mort,
        underwriting: None,
        lapse: None,
        discount_rate: 0.04,
        max_years: None,
    }
}

fn new_rila_state(spec: &DeferredAnnuitySpec) -> State {
    PolicyMonthState {
        inforce: 1.0,
        clock: PolicyClock::at_issue(spec.issue_age, Some(2026)),
        rates: Default::default(),
        contract: DeferredAnnuityState {
            credit: CreditState::new_business(spec),
            ..Default::default()
        },
    }
}

fn run_months(
    spec: &DeferredAnnuitySpec,
    withdrawal_utilization: f64,
    scenario_equity: Option<&VulReturnAssumption>,
    months: u32,
) -> (State, Vec<MonthStep<DeferredAnnuityFlows>>) {
    let mort = no_mortality();
    let assumptions = zero_assumptions(&mort);
    let family = DeferredAnnuityFamily::new(
        spec,
        CreditingTerms::IndexLinked {
            scenario_equity,
            current_mvr: None,
        },
        withdrawal_utilization,
    );
    let mut state = new_rila_state(spec);
    let mut steps = Vec::with_capacity(months as usize);
    let premium = PremiumTerms {
        annual: PREMIUM,
        mode: 1,
    };
    for _ in 0..months {
        let step = step_month(&family, &mut state, &assumptions, premium, &0.0)
            .expect("RILA month steps cleanly")
            .expect("contract remains in force");
        steps.push(step);
    }
    (state, steps)
}

fn make_rila_spec(
    issue_age: u32,
    crediting: RilaCrediting,
    surrender_charge: Vec<f64>,
    nonforfeiture_rate: Option<f64>,
) -> DeferredAnnuitySpec {
    let floor = if crediting.ag54.is_some() {
        None
    } else {
        nonforfeiture_rate.map(|r| MgsvTerms {
            nonforfeiture_rate: r,
        })
    };
    DeferredAnnuitySpec {
        product_code: "RILA_TEST".to_string(),
        issue_age,
        me_rate: 0.0,
        admin_rate: 0.0,
        surrender_charge,
        free_withdrawal_pct: 0.10,
        gmdb: None,
        glwb: None,
        gmab: None,
        gmmb: None,
        gmib: None,
        crediting: Crediting::IndexLinked(crediting),
        floor,
    }
}

#[test]
fn golden_payoff_table_all_four_strategies_and_discontinuities() {
    let buf_cap = RilaStrategy::BufferCap {
        cap: Some(0.12),
        buffer: 0.10,
    };
    let buf_uncapped = RilaStrategy::BufferCap {
        cap: None,
        buffer: 0.10,
    };
    let flr_cap = RilaStrategy::FloorCap {
        cap: Some(0.10),
        floor: 0.10,
    };
    let buf_step = RilaStrategy::BufferStep {
        step_rate: 0.08,
        buffer: 0.10,
    };
    let buf_edge = RilaStrategy::BufferEdge {
        edge_rate: 0.07,
        buffer: 0.10,
    };

    let cases = [
        (0.20, 0.12, 0.20, 0.10, 0.08, 0.07),
        (0.05, 0.05, 0.05, 0.05, 0.08, 0.07),
        (0.0, 0.0, 0.0, 0.0, 0.08, 0.07),
        (-0.05, 0.0, 0.0, -0.05, 0.0, 0.07),
        (-0.10, 0.0, 0.0, -0.10, 0.0, 0.07),
        (-0.15, -0.05, -0.05, -0.10, -0.05, -0.05),
        (-0.25, -0.15, -0.15, -0.10, -0.15, -0.15),
    ];
    for (r, exp_bc, exp_bu, exp_fc, exp_bs, exp_be) in cases {
        assert!((buf_cap.credit_rate(r) - exp_bc).abs() < 1e-12);
        assert!((buf_uncapped.credit_rate(r) - exp_bu).abs() < 1e-12);
        assert!((flr_cap.credit_rate(r) - exp_fc).abs() < 1e-12);
        assert!((buf_step.credit_rate(r) - exp_bs).abs() < 1e-12);
        assert!((buf_edge.credit_rate(r) - exp_be).abs() < 1e-12);
    }

    // Closed-set discontinuity checks (JIPF `rila-step-edge.md`):
    assert!((buf_step.credit_rate(0.0) - 0.08).abs() < 1e-12);
    assert!(buf_step.credit_rate(-1e-9).abs() < 1e-12);
    assert!((buf_edge.credit_rate(-0.10) - 0.07).abs() < 1e-12);
    assert!((buf_edge.credit_rate(-0.10 - 1e-9) - (-1e-9)).abs() < 1e-12);
}

#[test]
fn book_av_one_year_and_multi_year_term_end_crediting_with_negative_credit() {
    // 1-year BufferCap(12%, 10%) over 4 terms: +15% -> +12%, -15% -> -5%, -5% -> 0%, +20% -> +12%
    let spec_1y = make_rila_spec(
        60,
        RilaCrediting {
            strategy: RilaStrategy::BufferCap {
                cap: Some(0.12),
                buffer: 0.10,
            },
            term_years: 1,
            rop_death: true,
            rop_max_age: 80,
            ag54: None,
            index_returns: vec![0.15, -0.15, -0.05, 0.20],
            monthly_index_returns: vec![],
        },
        vec![0.09, 0.08, 0.07, 0.06],
        Some(0.01),
    );
    let (_, steps) = run_months(&spec_1y, 0.0, None, 48);

    // Intra-term months carry zero fund_growth.
    for (idx, step) in steps.iter().enumerate() {
        let month = idx + 1;
        if month % 12 != 0 {
            assert_eq!(step.contract.fund_growth, 0.0, "month {month}");
        }
    }
    // Month 12: +12% -> 112,000
    assert!((steps[11].contract.fund_growth - 12_000.0).abs() < 1e-8);
    assert!((steps[11].contract.eom_account_value - 112_000.0).abs() < 1e-8);
    // Month 24: -5% (negative interest_credited!) -> 106,400
    assert!((steps[23].contract.fund_growth - (-5_600.0)).abs() < 1e-8);
    assert!((steps[23].contract.eom_account_value - 106_400.0).abs() < 1e-8);
    // Month 36: inside buffer -> 0% -> 106,400
    assert!(steps[35].contract.fund_growth.abs() < 1e-8);
    assert!((steps[35].contract.eom_account_value - 106_400.0).abs() < 1e-8);
    // Month 48: +12% -> 119,168
    assert!((steps[47].contract.eom_account_value - 119_168.0).abs() < 1e-8);

    // 3-year BufferEdge(7%, 10%) over 2 terms (72 months): -8% -> +7%, -25% -> -15%
    let spec_3y = make_rila_spec(
        60,
        RilaCrediting {
            strategy: RilaStrategy::BufferEdge {
                edge_rate: 0.07,
                buffer: 0.10,
            },
            term_years: 3,
            rop_death: true,
            rop_max_age: 80,
            ag54: None,
            index_returns: vec![-0.08, -0.25],
            monthly_index_returns: vec![],
        },
        vec![],
        None,
    );
    let (_, steps_3y) = run_months(&spec_3y, 0.0, None, 72);
    for m in 1..36 {
        assert_eq!(steps_3y[m - 1].contract.fund_growth, 0.0);
        assert!((steps_3y[m - 1].contract.eom_account_value - PREMIUM).abs() < 1e-8);
    }
    assert!((steps_3y[35].contract.eom_account_value - 107_000.0).abs() < 1e-8);
    assert!((steps_3y[71].contract.eom_account_value - 90_950.0).abs() < 1e-8);
}

#[test]
fn book_av_elective_withdrawals_term_end_only_and_proportional_rop_scaling() {
    let spec = make_rila_spec(
        60,
        RilaCrediting {
            strategy: RilaStrategy::BufferCap {
                cap: Some(0.12),
                buffer: 0.10,
            },
            term_years: 1,
            rop_death: true,
            rop_max_age: 80,
            ag54: None,
            index_returns: vec![0.15, -0.30],
            monthly_index_returns: vec![],
        },
        vec![0.09, 0.08],
        None,
    );
    let (state, steps) = run_months(&spec, 0.50, None, 24);

    // Months 1..11: Book AV disallows mid-term elective withdrawals.
    for (idx, step) in steps.iter().take(11).enumerate() {
        assert_eq!(step.contract.withdrawal, 0.0, "month {}", idx + 1);
    }
    // Month 12 (term end): 50% of 10% free allowance ($10,000) = $5,000 penalty-free.
    assert!((steps[11].contract.withdrawal - 5_000.0).abs() < 1e-8);
    assert_eq!(steps[11].contract.withdrawal_surrender_charge, 0.0);
    // AV after +12% credit ($112,000) minus $5,000 WD = $107,000.
    assert!((steps[11].contract.eom_account_value - 107_000.0).abs() < 1e-8);

    // After term 2 (-30% return -> -20% credit -> AV drops to 85,600 before WD,
    // minus 50% of 10% of $107,000 = $5,350 -> AV = 80,250).
    // ROP base scaled proportionally at month 12 and month 24:
    let expected_rop = PREMIUM * (1.0 - 5_000.0 / 112_000.0) * (1.0 - 5_350.0 / 85_600.0);
    let CreditState::IndexLinked { rop_base, .. } = state.contract.credit else {
        panic!("expected IndexLinked credit state");
    };
    assert!((rop_base - expected_rop).abs() < 1e-6);
    // ROP exceeds depressed AV ($80,250), so death benefit at month 24 equals ROP base.
    assert!((steps[23].death_benefit - expected_rop).abs() < 1e-6);
}

#[test]
fn rop_death_benefit_age_cutoff_and_mgsv_floor_binding() {
    let crediting = RilaCrediting {
        strategy: RilaStrategy::BufferCap {
            cap: Some(0.12),
            buffer: 0.10,
        },
        term_years: 1,
        rop_death: true,
        rop_max_age: 80,
        ag54: None,
        index_returns: vec![-0.25],
        monthly_index_returns: vec![],
    };

    // Age 60 <= 80: ROP binds when AV drops to 85,000 at month 12.
    let spec_young = make_rila_spec(60, crediting.clone(), vec![0.40], Some(0.02));
    let (_, steps_young) = run_months(&spec_young, 0.0, None, 12);
    assert!((steps_young[11].contract.eom_account_value - 85_000.0).abs() < 1e-8);
    assert!((steps_young[11].death_benefit - PREMIUM).abs() < 1e-8);

    // Month 1 surrender under 40% charge: AV - SC = 100k - 0.40 * 90k = 64k,
    // while MGSV = 87.5% * 100k * (1.02)^(1/12) > 87,500 -> MGSV binds!
    let expected_mgsv_m1 = 0.875 * PREMIUM * 1.02_f64.powf(1.0 / 12.0);
    assert!((steps_young[0].surrender_value - expected_mgsv_m1).abs() < 1e-6);

    // Age 82 > 80: ROP inactive, so death benefit equals AV (or MGSV if higher).
    let spec_old = make_rila_spec(82, crediting, vec![0.09], None);
    let (_, steps_old) = run_months(&spec_old, 0.0, None, 12);
    assert!((steps_old[11].death_benefit - 85_000.0).abs() < 1e-8);
}

#[test]
fn ag54_hypothetical_portfolio_identities_mid_term_withdrawals_and_mgsv_bypass() {
    let ag54 = Ag54Params {
        vol: 0.15,
        div_yield: 0.01,
        mvr: 0.03,
        trading_cost_kappa: 0.001,
        transfer_period_months: 0,
    };
    let strategies = [
        RilaStrategy::BufferCap {
            cap: Some(0.12),
            buffer: 0.10,
        },
        RilaStrategy::FloorCap {
            cap: Some(0.10),
            floor: 0.10,
        },
        RilaStrategy::BufferStep {
            step_rate: 0.08,
            buffer: 0.10,
        },
        RilaStrategy::BufferEdge {
            edge_rate: 0.07,
            buffer: 0.10,
        },
    ];
    for strat in strategies {
        let (beta, legs_t0) = rila::derivative_proxy(strat, 100.0, 100.0, 1.0, ag54);
        assert!(legs_t0 > 0.0);
        // tau = T, kappa = 0 => F + D = IA exactly.
        let mut no_tc = ag54;
        no_tc.trading_cost_kappa = 0.0;
        let v0 =
            rila::ag54_interim_value(strat, PREMIUM, beta, 100.0, 100.0, 0, 12, 0.03, 0.03, no_tc);
        assert!((v0 - PREMIUM).abs() < 1e-8);
        // tau = 0 => TC = 0 and V(T) = IA * (1 + g) even with kappa > 0.
        for r in [-0.25, -0.10, -0.05, 0.0, 0.05, 0.20] {
            let v_end = rila::ag54_interim_value(
                strat,
                PREMIUM,
                beta,
                100.0 * (1.0 + r),
                100.0,
                12,
                12,
                0.03,
                0.03,
                ag54,
            );
            let exp = (PREMIUM * (1.0 + strat.credit_rate(r))).max(0.0);
            assert!((v_end - exp).abs() < 1e-8);
        }
    }

    // Step 24 months with mid-term withdrawals and verify:
    // 1. Mid-term withdrawal fires in month 1.
    // 2. Exact accounting identity holds in EVERY month (ledger trial-balance invariant).
    // 3. MGSV is bypassed (`mgsv == 0.0`).
    let spec = make_rila_spec(
        60,
        RilaCrediting {
            strategy: RilaStrategy::BufferCap {
                cap: Some(0.12),
                buffer: 0.10,
            },
            term_years: 1,
            rop_death: true,
            rop_max_age: 80,
            ag54: Some(ag54),
            index_returns: vec![0.15, -0.15],
            monthly_index_returns: vec![],
        },
        vec![0.09, 0.08],
        Some(0.02), // must be ignored under AG 54
    );
    assert!(spec.floor.is_none());
    let (state, steps) = run_months(&spec, 0.50, None, 24);
    assert_eq!(state.contract.mgsv, 0.0);
    assert!(
        steps[0].contract.withdrawal > 0.0,
        "AG 54 allows mid-term elective withdrawals"
    );
    for (idx, step) in steps.iter().enumerate() {
        let m = idx + 1;
        let expected_eom =
            step.contract.bom_account_value + step.premium + step.contract.fund_growth
                - step.contract.withdrawal;
        assert!(
            (step.contract.eom_account_value - expected_eom).abs() < 1e-7,
            "month {m}: accounting identity broke ({} != {})",
            step.contract.eom_account_value,
            expected_eom
        );
    }
}

#[test]
fn ag54_mva_responds_to_dynamic_current_mvr_up_and_down() {
    let ag54 = Ag54Params {
        vol: 0.18,
        div_yield: 0.015,
        mvr: 0.03,
        trading_cost_kappa: 0.001,
        transfer_period_months: 0,
    };
    let spec = make_rila_spec(
        60,
        RilaCrediting {
            strategy: RilaStrategy::BufferCap {
                cap: Some(0.12),
                buffer: 0.10,
            },
            term_years: 6,
            rop_death: false,
            rop_max_age: 80,
            ag54: Some(ag54),
            index_returns: vec![0.0],
            monthly_index_returns: vec![],
        },
        vec![0.0],
        None,
    );
    let mort = no_mortality();
    let assumptions = zero_assumptions(&mort);
    let premium = PremiumTerms {
        annual: PREMIUM,
        mode: 1,
    };

    let run_with_rate_shift = |mvr_after_m1: f64| -> f64 {
        let mut state = new_rila_state(&spec);
        let mut last_sv = 0.0;
        for m in 1..=6 {
            let current_mvr = Some(if m == 1 { 0.03 } else { mvr_after_m1 });
            let family = DeferredAnnuityFamily::new(
                &spec,
                CreditingTerms::IndexLinked {
                    scenario_equity: None,
                    current_mvr,
                },
                0.0,
            );
            let out = step_month(&family, &mut state, &assumptions, premium, &0.0)
                .expect("RILA month steps cleanly")
                .expect("contract remains in force");
            last_sv = out.surrender_value;
        }
        last_sv
    };

    let sv_flat = run_with_rate_shift(0.03);
    let sv_up = run_with_rate_shift(0.07);
    let sv_down = run_with_rate_shift(0.005);

    assert!(
        sv_up < sv_flat - 5_000.0,
        "rising current_mvr (+400 bps over ~5.5y remaining) must lower AG 54 interim value: \
         sv_up={sv_up:.2}, sv_flat={sv_flat:.2}"
    );
    assert!(
        sv_down > sv_flat + 3_000.0,
        "falling current_mvr (-250 bps over ~5.5y remaining) must raise AG 54 interim value: \
         sv_down={sv_down:.2}, sv_flat={sv_flat:.2}"
    );
}

#[test]
fn ag54_transfer_period_stub_holds_interim_value_at_ia() {
    let ag54 = Ag54Params {
        vol: 0.15,
        div_yield: 0.0,
        mvr: 0.03,
        trading_cost_kappa: 0.001,
        transfer_period_months: 3,
    };
    let spec = make_rila_spec(
        60,
        RilaCrediting {
            strategy: RilaStrategy::BufferCap {
                cap: Some(0.12),
                buffer: 0.10,
            },
            term_years: 1,
            rop_death: false,
            rop_max_age: 80,
            ag54: Some(ag54),
            index_returns: vec![0.20],
            monthly_index_returns: vec![],
        },
        vec![],
        None,
    );
    let (_, steps) = run_months(&spec, 0.0, None, 6);
    for (idx, step) in steps.iter().take(3).enumerate() {
        assert!(
            (step.surrender_value - PREMIUM).abs() < 1e-8,
            "month {} inside transfer period must hold V = IA",
            idx + 1
        );
    }
    assert!(
        (steps[3].surrender_value - PREMIUM).abs() > 1.0,
        "month 4 outside transfer period must use AG 54 HP value"
    );
}

#[test]
fn scenario_equity_path_overrides_deterministic_index_returns() {
    let spec = make_rila_spec(
        60,
        RilaCrediting {
            strategy: RilaStrategy::BufferCap {
                cap: Some(0.12),
                buffer: 0.10,
            },
            term_years: 1,
            rop_death: true,
            rop_max_age: 80,
            ag54: None,
            // Deterministic return is deeply negative; scenario overrides it.
            index_returns: vec![-0.50],
            monthly_index_returns: vec![],
        },
        vec![],
        None,
    );
    let scenario = VulReturnAssumption::Scenario {
        allocations: HashMap::from([(AssetClass::Equity, 1.0)]),
        return_series: HashMap::from([(AssetClass::Equity, vec![0.02; 12])]),
    };
    let (_, steps) = run_months(&spec, 0.0, Some(&scenario), 12);
    // (1.02)^12 - 1 = 0.26824 -> capped at +12% -> AV = 112,000.
    assert!((steps[11].contract.eom_account_value - 112_000.0).abs() < 1e-8);

    // C6: Truncated scenario equity series (shorter than stepped month) must
    // return Err(MissingData) rather than silently crediting 0%.
    let short_scenario = VulReturnAssumption::Scenario {
        allocations: HashMap::from([(AssetClass::Equity, 1.0)]),
        return_series: HashMap::from([(AssetClass::Equity, vec![0.02; 6])]),
    };
    let mort = no_mortality();
    let a = zero_assumptions(&mort);
    let family = DeferredAnnuityFamily::new(
        &spec,
        CreditingTerms::IndexLinked {
            scenario_equity: Some(&short_scenario),
            current_mvr: None,
        },
        0.0,
    );
    let mut st = new_rila_state(&spec);
    let mut err_at_m7 = None;
    for m in 1..=12u32 {
        let prem = PremiumTerms {
            annual: if m == 1 { 100_000.0 } else { 0.0 },
            mode: 1,
        };
        match step_month(&family, &mut st, &a, prem, &0.0) {
            Ok(_) => {}
            Err(e) => {
                err_at_m7 = Some((m, e));
                break;
            }
        }
    }
    let (fail_m, err) = err_at_m7.expect("truncated RILA scenario series must error at month 7");
    assert_eq!(fail_m, 7);
    assert!(
        err.to_string().contains("shorter than policy_month 7"),
        "unexpected error: {err}"
    );

    // C6: RILA with neither scenario_equity nor deterministic index_returns must error.
    let empty_spec = make_rila_spec(
        60,
        RilaCrediting {
            strategy: RilaStrategy::BufferCap {
                cap: Some(0.12),
                buffer: 0.10,
            },
            term_years: 1,
            rop_death: true,
            rop_max_age: 80,
            ag54: None,
            index_returns: vec![],
            monthly_index_returns: vec![],
        },
        vec![],
        None,
    );
    let fam_empty = DeferredAnnuityFamily::new(
        &empty_spec,
        CreditingTerms::IndexLinked {
            scenario_equity: None,
            current_mvr: None,
        },
        0.0,
    );
    let mut st_empty = new_rila_state(&empty_spec);
    let res_empty = step_month(
        &fam_empty,
        &mut st_empty,
        &a,
        PremiumTerms {
            annual: 100_000.0,
            mode: 1,
        },
        &0.0,
    );
    assert!(
        res_empty.is_err(),
        "RILA with empty index_returns and no scenario_equity must error instead of crediting 0%"
    );
}

#[test]
fn shipped_config_parses_rila_buffer_and_rila_ag54() {
    let config = ProductMappingConfig::parse(
        r#"
[products.RILA_BUFFER]
kind = "rila"
inforce_types = []
[products.RILA_BUFFER.params]
strategy = "buffer_cap"
cap = 0.12
buffer = 0.10
term_years = 1
rop_death = true
rop_max_age = 80
ag54_interim = false
gmsv_rate = 0.01
surrender_charge = [0.09, 0.08, 0.07, 0.06, 0.05, 0.04]
free_withdrawal_pct = 0.10
index_returns = [0.15, -0.15, -0.05, 0.20]
[products.RILA_BUFFER.accounts]
cash = "00110100"

[products.RILA_AG54]
kind = "rila"
inforce_types = []
[products.RILA_AG54.params]
strategy = "buffer_cap"
cap = 0.12
buffer = 0.10
term_years = 1
rop_death = true
rop_max_age = 80
ag54_interim = true
vol = 0.15
div_yield = 0.0
mvr = 0.03
trading_cost_kappa = 0.001
surrender_charge = [0.09, 0.08, 0.07, 0.06, 0.05, 0.04]
free_withdrawal_pct = 0.10
index_returns = [0.15, -0.15, -0.05, 0.20]
[products.RILA_AG54.accounts]
cash = "00110100"
"#,
    )
    .expect("inline RILA config parses");

    for (code, expect_ag54) in [("RILA_BUFFER", false), ("RILA_AG54", true)] {
        let section = config
            .products
            .get(code)
            .unwrap_or_else(|| panic!("{code} declared in product_mappings.toml"));
        let template = DeferredAnnuityTemplate::from_section(code, section)
            .expect("RILA section parses")
            .expect("RILA section recognized");
        let rila_tpl = template.as_rila().expect("parsed as RilaTemplate");
        let spec = rila_tpl.spec_for(60);
        assert!(spec.crediting.is_index_linked());
        assert_eq!(rila_tpl.crediting.ag54.is_some(), expect_ag54);
        assert_eq!(spec.floor.is_some(), !expect_ag54);

        let (_, steps) = run_months(&spec, 0.50, None, 48);
        assert_eq!(steps.len(), 48);
        assert!(steps.last().unwrap().contract.eom_account_value > 0.0);
    }
}
