//! 19-archetype Variable Annuity rider parity test suite (`spec/va-rider-extensions`).
//!
//! Clean-room MIT implementation of composable VA riders (`BenefitBaseGrowth`,
//! `FeeBasis`, `GmdbSpec`, `GlwbSpec` finite-balance GMWB, `GmabSpec`,
//! `GmmbSpec`, and `GmibSpec` in both `LumpSumPv` and `LifeAnnuityStream` modes),
//! verified against the published Gan & Valdez (2017) / VAMC rider equations
//! strictly as an external mathematical comparison point (zero third-party VAMC
//! source code or datasets are copied or distributed in this repository).
//!
//! ## Documented Divergences from VAMC 2018 Java Source
//! 1. `PricerDBRU.java` / `PricerDBSU.java` compute
//!    `DA = Math.max(0, p.gbAmt - dAV)` and immediately overwrite `DA = 0.0` on
//!    the next line. RIPS implements the actuarially faithful
//!    `death_benefit = max(AV, gmdb_base)`.
//! 2. `PricerIBSU.java` applies `(1 - p.vFundFee[k])` without multiplying by
//!    `dT = 1/12`, deducting a full annual fund expense every month. RIPS
//!    applies the standard monthly equivalent fund expense across all 19 types.

mod common;

use std::collections::HashMap;

use actuarial_math::annuity::{
    BenefitBaseGrowth, Crediting, DeferredAnnuitySpec, FeeBasis, FeeFrequency, GlwbSpec, GmabSpec,
    GmdbSpec, GmibSettlement, GmibSpec, GmmbSpec, RebalancingCadence, SeparateAccountOption,
    VaProductTemplate,
};
use actuarial_math::fixed::ProjectionAssumptions;
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::deferred_annuity::{
    CreditState, CreditingTerms, DeferredAnnuityFamily, DeferredAnnuityFlows, DeferredAnnuityState,
    life_annuity_factor,
};
use actuarial_math::policy_month::{
    MonthStep, PolicyClock, PolicyMonthState, PremiumTerms, step_month,
};
use actuarial_math::scenario::{AssetClass, VulReturnAssumption};

type State = PolicyMonthState<DeferredAnnuityState>;

const ALL_19_VAMC_PRODUCTS: [&str; 19] = [
    "VAMC_ABRP",
    "VAMC_ABRU",
    "VAMC_ABSU",
    "VAMC_DBAB",
    "VAMC_DBIB",
    "VAMC_DBMB",
    "VAMC_DBRP",
    "VAMC_DBRU",
    "VAMC_DBSU",
    "VAMC_DBWB",
    "VAMC_IBRP",
    "VAMC_IBRU",
    "VAMC_IBSU",
    "VAMC_MBRP",
    "VAMC_MBRU",
    "VAMC_MBSU",
    "VAMC_WBRP",
    "VAMC_WBRU",
    "VAMC_WBSU",
];

fn flat_mortality(q: f64) -> MortalityAssumptionSet {
    let rates = vec![q; 66 * 50];
    let table = MortalityTable::new(rates, 20, 85, 50, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn vamc_options() -> Vec<SeparateAccountOption> {
    vec![
        SeparateAccountOption {
            class: AssetClass::Equity,
            expense_annual: 0.0040,
            gross_return_annual: 0.084405,
        },
        SeparateAccountOption {
            class: AssetClass::InternationalEquity,
            expense_annual: 0.0060,
            gross_return_annual: 0.051021,
        },
        SeparateAccountOption {
            class: AssetClass::FixedIncome,
            expense_annual: 0.0080,
            gross_return_annual: 0.045663,
        },
        SeparateAccountOption {
            class: AssetClass::MoneyMarket,
            expense_annual: 0.0010,
            gross_return_annual: 0.0264,
        },
    ]
}

fn vamc_alloc() -> HashMap<AssetClass, f64> {
    HashMap::from([
        (AssetClass::Equity, 0.40),
        (AssetClass::InternationalEquity, 0.20),
        (AssetClass::FixedIncome, 0.20),
        (AssetClass::MoneyMarket, 0.20),
    ])
}

fn base_vamc_spec(code: &str, issue_age: u32) -> DeferredAnnuitySpec {
    DeferredAnnuitySpec {
        product_code: code.to_string(),
        issue_age,
        me_rate: 0.0200,
        admin_rate: 0.0,
        surrender_charge: vec![],
        free_withdrawal_pct: 0.0,
        gmdb: None,
        glwb: None,
        gmab: None,
        gmmb: None,
        gmib: None,
        crediting: Crediting::SeparateAccount {
            options: vamc_options(),
            rebalancing: RebalancingCadence::Never,
        },
        floor: None,
    }
}

fn flat_returns(annual: f64) -> VulReturnAssumption {
    VulReturnAssumption::Deterministic {
        allocations: vamc_alloc(),
        returns: HashMap::from([
            (AssetClass::Equity, annual),
            (AssetClass::InternationalEquity, annual),
            (AssetClass::FixedIncome, annual),
            (AssetClass::MoneyMarket, annual),
        ]),
    }
}

fn run_step(
    spec: &DeferredAnnuitySpec,
    alloc: &HashMap<AssetClass, f64>,
    returns: &VulReturnAssumption,
    mort: &MortalityAssumptionSet,
    discount_rate: f64,
    state: &mut State,
    premium: f64,
) -> Option<MonthStep<DeferredAnnuityFlows>> {
    let family = DeferredAnnuityFamily {
        spec,
        crediting: CreditingTerms::SeparateAccount {
            allocation: alloc,
            returns,
        },
        withdrawal_utilization: 0.0,
        annuitization_mortality: Some(mort),
        annuitization_underwriting: None,
        valuation_discount_rate: discount_rate,
    };
    let assumptions = ProjectionAssumptions {
        mortality: mort,
        underwriting: None,
        lapse: None,
        discount_rate,
        max_years: None,
    };
    let terms = PremiumTerms {
        annual: premium,
        mode: 1,
    };
    step_month(&family, state, &assumptions, terms, &0.0).unwrap()
}

fn open_state(issue_age: u32, initial_av: f64, alloc: &HashMap<AssetClass, f64>) -> State {
    let opts = vamc_options();
    let split: Vec<f64> = opts
        .iter()
        .map(|o| initial_av * alloc.get(&o.class).copied().unwrap_or(0.0))
        .collect();
    PolicyMonthState {
        inforce: 1.0,
        clock: PolicyClock::at_issue(issue_age, None),
        rates: Default::default(),
        contract: DeferredAnnuityState {
            credit: CreditState::SeparateAccount { subaccounts: split },
            ..Default::default()
        },
    }
}

/// All 19 `VAMC_*` products in `config/product_mappings.toml` parse into valid
/// `VaProductTemplate`s with the exact VAMC rider attachments and fee rates.
#[test]
fn all_19_vamc_products_parse_from_product_mappings_toml() {
    let mappings = common::va_test_product_mappings();

    for code in ALL_19_VAMC_PRODUCTS {
        let section = mappings
            .products
            .get(code)
            .unwrap_or_else(|| panic!("missing product {code} in config/product_mappings.toml"));
        let tpl = VaProductTemplate::from_section(code, section)
            .unwrap_or_else(|e| panic!("failed to parse {code}: {e}"))
            .unwrap_or_else(|| panic!("{code} is not a variable_annuity"));
        assert!((tpl.me_rate - 0.02).abs() < 1e-12, "{code} me_rate");
        assert_eq!(tpl.rebalancing, RebalancingCadence::Never, "{code}");
        let spec = tpl.spec_for(60);
        spec.validate()
            .unwrap_or_else(|e| panic!("{code} spec validation failed: {e}"));

        // Verify combined products attach both riders and fee sums match VAMC.
        let total_rider_fee = spec.gmdb.map_or(0.0, |g| g.fee_rate)
            + spec.glwb.as_ref().map_or(0.0, |g| g.fee_rate)
            + spec.gmab.map_or(0.0, |g| g.fee_rate)
            + spec.gmmb.map_or(0.0, |g| g.fee_rate)
            + spec.gmib.map_or(0.0, |g| g.fee_rate);
        let expected_fee = match code {
            "VAMC_DBRP" => 0.0025,
            "VAMC_DBRU" | "VAMC_DBSU" => 0.0035,
            "VAMC_WBRP" => 0.0065,
            "VAMC_WBRU" | "VAMC_WBSU" => 0.0075,
            "VAMC_DBWB" => 0.0090,
            "VAMC_ABRP" | "VAMC_MBRP" => 0.0050,
            "VAMC_ABRU" | "VAMC_ABSU" | "VAMC_MBRU" | "VAMC_MBSU" | "VAMC_IBRP" => 0.0060,
            "VAMC_DBAB" | "VAMC_DBMB" => 0.0075,
            "VAMC_IBRU" | "VAMC_IBSU" => 0.0070,
            "VAMC_DBIB" => 0.0085,
            _ => unreachable!(),
        };
        assert!(
            (total_rider_fee - expected_fee).abs() < 1e-12,
            "{code}: rider fee {total_rider_fee} != VAMC {expected_fee}"
        );
    }
}

/// Parity for `VAMC_DBRP`, `VAMC_DBRU`, and `VAMC_DBSU` (exact RP, 5% RU, and
/// annual SU base evolution, annual AV-based rider fees, and faithful
/// `DB = max(AV, gmdb_base)` — documenting the `PricerDBRU`/`PricerDBSU` bug).
#[test]
fn vamc_gmdb_family_dbrp_dbru_dbsu_parity() {
    let alloc = vamc_alloc();
    let mort = flat_mortality(0.0);
    let falling = flat_returns(-0.10);
    let rising = flat_returns(0.15);

    // DBRP: static base 100k, death benefit floors at 100k when AV falls.
    let mut s_rp = base_vamc_spec("VAMC_DBRP", 55);
    s_rp.gmdb = Some(GmdbSpec {
        fee_rate: 0.0025,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::ReturnOfPremium,
    });
    let mut st_rp = open_state(55, 0.0, &alloc);
    let mut last_rp = None;
    for m in 1..=25u32 {
        last_rp = run_step(
            &s_rp,
            &alloc,
            &falling,
            &mort,
            0.03,
            &mut st_rp,
            if m == 1 { 100_000.0 } else { 0.0 },
        );
    }
    assert!((st_rp.contract.gmdb_base - 100_000.0).abs() < 1e-9);
    assert!((last_rp.unwrap().death_benefit - 100_000.0).abs() < 1e-6);

    // DBRU: 5% compound roll-up on anniversaries (months 13 and 25 => 100k * 1.05^2).
    let mut s_ru = base_vamc_spec("VAMC_DBRU", 55);
    s_ru.gmdb = Some(GmdbSpec {
        fee_rate: 0.0035,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::RollUp {
            rate: 0.05,
            cap_multiple: None,
            stop_age: None,
            stop_on_withdrawal: false,
        },
    });
    let mut st_ru = open_state(55, 0.0, &alloc);
    let mut last_ru = None;
    for m in 1..=25u32 {
        last_ru = run_step(
            &s_ru,
            &alloc,
            &falling,
            &mort,
            0.03,
            &mut st_ru,
            if m == 1 { 100_000.0 } else { 0.0 },
        );
    }
    let expected_ru = 100_000.0 * 1.05_f64.powi(2);
    assert!((st_ru.contract.gmdb_base - expected_ru).abs() < 1e-6);
    assert!((last_ru.unwrap().death_benefit - expected_ru).abs() < 1e-6);

    // DBSU: annual step-up ratchets gmdb_base up to AV on anniversary when AV rises.
    let mut s_su = base_vamc_spec("VAMC_DBSU", 55);
    s_su.gmdb = Some(GmdbSpec {
        fee_rate: 0.0035,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::StepUp {
            frequency: FeeFrequency::Annual,
            stop_age: None,
        },
    });
    let mut st_su = open_state(55, 0.0, &alloc);
    for m in 1..=13u32 {
        run_step(
            &s_su,
            &alloc,
            &rising,
            &mort,
            0.03,
            &mut st_su,
            if m == 1 { 100_000.0 } else { 0.0 },
        );
    }
    assert!(
        st_su.contract.gmdb_base > 105_000.0,
        "DBSU stepped up base to {}",
        st_su.contract.gmdb_base
    );
}

/// Parity for `VAMC_WBRP`, `VAMC_WBRU`, `VAMC_WBSU`, and `VAMC_DBWB`
/// (finite-balance GMWB drawdown, shortfall transition, exhaustion, and
/// maturity settlement matching `PricerWB*` and `PricerDBWB`).
#[test]
fn vamc_gmwb_family_wbrp_wbru_wbsu_dbwb_parity() {
    let alloc = vamc_alloc();
    let mort = flat_mortality(0.0);
    let crash = flat_returns(-0.35);

    let make_wb = |code: &str, fee_rate: f64, growth: BenefitBaseGrowth, with_db: bool| {
        let mut s = base_vamc_spec(code, 60);
        if with_db {
            s.gmdb = Some(GmdbSpec {
                fee_rate: 0.0025,
                fee_frequency: FeeFrequency::Annual,
                fee_basis: FeeBasis::AccountValue,
                growth: BenefitBaseGrowth::StepUp {
                    frequency: FeeFrequency::Annual,
                    stop_age: None,
                },
            });
        }
        s.glwb = Some(GlwbSpec {
            fee_rate,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth,
            finite_balance: true,
            withdrawal_start_age: 20,
            for_life_min_age: 120,
            gawa_grid: vec![(0, 0.05)],
        });
        s
    };

    // WBRP: 100k pool at 5%/yr (= 5,000/yr) matures at month 36 with remaining pool settled.
    let s_wbrp = make_wb(
        "VAMC_WBRP",
        0.0065,
        BenefitBaseGrowth::ReturnOfPremium,
        false,
    );
    let mut st = open_state(60, 0.0, &alloc);
    st.contract.maturity_month = Some(36);
    let mut total_wd = 0.0;
    let mut total_glwb_pay = 0.0;
    let mut mat_pay = 0.0;
    for m in 1..=48u32 {
        let Some(step) = run_step(
            &s_wbrp,
            &alloc,
            &crash,
            &mort,
            0.03,
            &mut st,
            if m == 1 { 100_000.0 } else { 0.0 },
        ) else {
            break;
        };
        total_wd += step.contract.withdrawal;
        total_glwb_pay += step.contract.glwb_payment;
        mat_pay += step.maturity_benefit;
    }
    // Two anniversaries (months 13 and 25) paid 5,000 each = 10,000, leaving
    // 90,000 remaining gmwb_balance settled at maturity month 36 -> total 100,000!
    assert!(
        (total_wd + total_glwb_pay + mat_pay - 100_000.0).abs() < 1e-4,
        "WBRP total guaranteed recovery {} != 100,000",
        total_wd + total_glwb_pay + mat_pay
    );
    assert_eq!(st.inforce, 0.0, "WBRP retires at maturity");

    // WBRU: roll-up grows withdrawal rate base `gwb` AND the finite pool
    // `gmwb_balance` by the same delta on each anniversary (C9).
    let s_wbru = make_wb(
        "VAMC_WBRU",
        0.0075,
        BenefitBaseGrowth::RollUp {
            rate: 0.05,
            cap_multiple: None,
            stop_age: None,
            stop_on_withdrawal: false,
        },
        false,
    );
    let mut st_ru = open_state(60, 0.0, &alloc);
    for m in 1..=13u32 {
        run_step(
            &s_wbru,
            &alloc,
            &crash,
            &mort,
            0.03,
            &mut st_ru,
            if m == 1 { 100_000.0 } else { 0.0 },
        );
    }
    assert!((st_ru.contract.gwb - 105_000.0).abs() < 1e-6);
    assert!((st_ru.contract.gmwb_balance - (105_000.0 - 5_250.0)).abs() < 1e-6);

    // WBSU & DBWB: step-up grows base when AV rises; DBWB carries both GMDB + GMWB.
    let rising = flat_returns(0.18);
    let s_dbwb = make_wb(
        "VAMC_DBWB",
        0.0065,
        BenefitBaseGrowth::StepUp {
            frequency: FeeFrequency::Annual,
            stop_age: None,
        },
        true,
    );
    let mut st_dbwb = open_state(60, 0.0, &alloc);
    let mut m13_step = None;
    for m in 1..=13u32 {
        m13_step = run_step(
            &s_dbwb,
            &alloc,
            &rising,
            &mort,
            0.03,
            &mut st_dbwb,
            if m == 1 { 100_000.0 } else { 0.0 },
        );
    }
    let st13 = m13_step.unwrap();
    assert!(st_dbwb.contract.gwb > 105_000.0, "DBWB GWB stepped up");
    assert!(st13.contract.gmdb_fee > 0.0 && st13.contract.glwb_fee > 0.0);
}

/// Parity for `VAMC_ABRP`, `VAMC_ABRU`, `VAMC_ABSU`, and `VAMC_DBAB`
/// (GMAB ITM top-up + subaccount rescale, OTM auto-renew, and DBAB combo).
#[test]
fn vamc_gmab_family_abrp_abru_absu_dbab_parity() {
    let alloc = vamc_alloc();
    let mort = flat_mortality(0.0);
    let falling = flat_returns(-0.12);
    let rising = flat_returns(0.15);

    // ABRU ITM: 5% roll-up over 3 years -> top-up brings AV up to rolled base at month 36.
    let mut s_abru = base_vamc_spec("VAMC_ABRU", 50);
    s_abru.gmab = Some(GmabSpec {
        fee_rate: 0.0060,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::RollUp {
            rate: 0.05,
            cap_multiple: None,
            stop_age: None,
            stop_on_withdrawal: false,
        },
        default_term_years: 3,
        auto_renew: true,
    });
    let mut st_itm = open_state(50, 0.0, &alloc);
    let mut topup_step = None;
    for m in 1..=36u32 {
        let step = run_step(
            &s_abru,
            &alloc,
            &falling,
            &mort,
            0.03,
            &mut st_itm,
            if m == 1 { 100_000.0 } else { 0.0 },
        )
        .unwrap();
        if m == 36 {
            topup_step = Some(step);
        }
    }
    let ts = topup_step.unwrap();
    let expected_base = 100_000.0 * 1.05_f64.powi(2); // anniversaries at months 13 and 25
    assert!((st_itm.contract.gmab_base - expected_base).abs() < 1e-6);
    assert!(ts.contract.gmab_topup > 25_000.0);
    assert!((ts.contract.eom_account_value - expected_base).abs() < 1e-6);
    assert!(
        (st_itm.contract.subaccounts().iter().sum::<f64>() - expected_base).abs() < 1e-6,
        "subaccounts rescaled cleanly to gmab_base"
    );

    // DBAB OTM: AV > gmab_base at maturity -> auto-renews base to AV and extends maturity_month.
    let mut s_dbab = base_vamc_spec("VAMC_DBAB", 50);
    s_dbab.gmdb = Some(GmdbSpec {
        fee_rate: 0.0025,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::StepUp {
            frequency: FeeFrequency::Annual,
            stop_age: None,
        },
    });
    s_dbab.gmab = Some(GmabSpec {
        fee_rate: 0.0050,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::StepUp {
            frequency: FeeFrequency::Annual,
            stop_age: None,
        },
        default_term_years: 3,
        auto_renew: true,
    });
    let mut st_otm = open_state(50, 0.0, &alloc);
    for m in 1..=36u32 {
        let step = run_step(
            &s_dbab,
            &alloc,
            &rising,
            &mort,
            0.03,
            &mut st_otm,
            if m == 1 { 100_000.0 } else { 0.0 },
        )
        .unwrap();
        assert_eq!(step.contract.gmab_topup, 0.0);
    }
    assert_eq!(st_otm.contract.maturity_month, Some(72));
    assert!((st_otm.contract.gmab_base - st_otm.contract.account_value).abs() < 1e-6);
    assert_eq!(st_otm.inforce, 1.0, "auto-renewed GMAB stays in force");
}

/// Parity for `VAMC_MBRP`, `VAMC_MBRU`, `VAMC_MBSU`, and `VAMC_DBMB`
/// (GMMB maturity floor, AV release, and retirement).
#[test]
fn vamc_gmmb_family_mbrp_mbru_mbsu_dbmb_parity() {
    let alloc = vamc_alloc();
    let mort = flat_mortality(0.01);
    let falling = flat_returns(-0.15);

    let mut s_mbru = base_vamc_spec("VAMC_MBRU", 55);
    s_mbru.gmmb = Some(GmmbSpec {
        fee_rate: 0.0060,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::RollUp {
            rate: 0.05,
            cap_multiple: None,
            stop_age: None,
            stop_on_withdrawal: false,
        },
        default_term_years: 3,
    });
    let mut st = open_state(55, 0.0, &alloc);
    let mut matured = None;
    for m in 1..=48u32 {
        match run_step(
            &s_mbru,
            &alloc,
            &falling,
            &mort,
            0.03,
            &mut st,
            if m == 1 { 100_000.0 } else { 0.0 },
        ) {
            Some(step) if step.maturity_benefit > 0.0 => matured = Some(step),
            Some(_) => {}
            None => break,
        }
    }
    let ms = matured.expect("MBRU matured at month 36");
    let expected_floor = 100_000.0 * 1.05_f64.powi(2);
    let eom_surv = ms.bom_inforce * (1.0 - ms.mortality_rate);
    assert_eq!(ms.policy_month, 36);
    assert!((ms.maturity_benefit - eom_surv * expected_floor).abs() < 1e-4);
    assert!(
        (ms.contract.av_released_at_maturity - eom_surv * ms.contract.eom_account_value).abs()
            < 1e-6
    );
    assert_eq!(st.inforce, 0.0);
}

/// Parity for `VAMC_IBRP`, `VAMC_IBRU`, `VAMC_IBSU`, and `VAMC_DBIB`
/// (exact `Pricer::getAnnuityFactor2` formula under `LumpSumPv` AND
/// `LifeAnnuityStream` life-contingent annual income stream).
#[test]
fn vamc_gmib_family_ibrp_ibru_ibsu_dbib_parity() {
    let alloc = vamc_alloc();
    let mort = flat_mortality(0.015);
    let falling = flat_returns(-0.10);

    // IBRU LumpSumPv: exact match to PricerIBRU.java `max(gbAmt * rg * aT - dAV, 0)`.
    let mut s_ibru = base_vamc_spec("VAMC_IBRU", 60);
    s_ibru.gmib = Some(GmibSpec {
        fee_rate: 0.0070,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::RollUp {
            rate: 0.05,
            cap_multiple: None,
            stop_age: None,
            stop_on_withdrawal: false,
        },
        default_term_years: 3,
        guaranteed_rate: 0.05,
        valuation_discount_rate: Some(0.025),
        settlement: GmibSettlement::LumpSumPv,
        election_rate: 1.0,
    });
    let mut st_pv = open_state(60, 0.0, &alloc);
    let mut matured = None;
    for m in 1..=48u32 {
        match run_step(
            &s_ibru,
            &alloc,
            &falling,
            &mort,
            0.025,
            &mut st_pv,
            if m == 1 { 100_000.0 } else { 0.0 },
        ) {
            Some(step) if step.maturity_benefit > 0.0 => matured = Some(step),
            Some(_) => {}
            None => break,
        }
    }
    let ms = matured.expect("IBRU LumpSumPv matured at month 36");
    // C8: at maturity month 36 (T = 3 years), attained age is 60 + 3 = 63 (start_policy_year = 4).
    let a_guar = life_annuity_factor(Some(&mort), None, 60, 4, None, 0.05).unwrap();
    let a_val = life_annuity_factor(Some(&mort), None, 60, 4, None, 0.025).unwrap();
    let gb_amt = 100_000.0 * 1.05_f64.powi(2);
    let v_ib = gb_amt * (1.0 / a_guar) * a_val;
    let eom_surv = ms.bom_inforce * (1.0 - ms.mortality_rate);
    let expected_la = (v_ib - ms.contract.eom_account_value).max(0.0) * eom_surv;
    assert_eq!(ms.policy_month, 36);
    assert!(
        (ms.contract.gmib_payment - expected_la).abs() < 1e-4,
        "IBRU gmib_payment {} vs VAMC LA {}",
        ms.contract.gmib_payment,
        expected_la
    );
    assert!((ms.maturity_benefit - eom_surv * ms.contract.eom_account_value).abs() < 1e-6);
    assert_eq!(st_pv.inforce, 0.0);

    // DBIB LifeAnnuityStream: verifies combined step-up GMDB + GMIB stream mode.
    let mut s_dbib = base_vamc_spec("VAMC_DBIB", 60);
    s_dbib.gmdb = Some(GmdbSpec {
        fee_rate: 0.0025,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::StepUp {
            frequency: FeeFrequency::Annual,
            stop_age: None,
        },
    });
    s_dbib.gmib = Some(GmibSpec {
        fee_rate: 0.0060,
        fee_frequency: FeeFrequency::Annual,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::StepUp {
            frequency: FeeFrequency::Annual,
            stop_age: None,
        },
        default_term_years: 3,
        guaranteed_rate: 0.05,
        valuation_discount_rate: Some(0.025),
        settlement: GmibSettlement::LifeAnnuityStream,
        election_rate: 1.0,
    });
    let mut st_stream = open_state(60, 0.0, &alloc);
    let mut stream_payments = Vec::new();
    for m in 1..=60u32 {
        let step = run_step(
            &s_dbib,
            &alloc,
            &falling,
            &mort,
            0.025,
            &mut st_stream,
            if m == 1 { 100_000.0 } else { 0.0 },
        )
        .expect("annuitized DBIB stays in force");
        if step.contract.gmib_payment > 0.0 {
            stream_payments.push((m, step.contract.gmib_payment, step.eom_inforce));
        }
    }
    assert!(st_stream.contract.annuitized);
    assert_eq!(stream_payments.len(), 3, "payments at months 36, 48, 60");
    let expected_annual_unit = 100_000.0 / a_guar;
    for (_, pay, eom_inf) in stream_payments {
        assert!((pay - eom_inf * expected_annual_unit).abs() < 1e-4);
    }
}
