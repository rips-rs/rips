//! External analytical and published benchmark parity suite for Variable
//! Annuity valuation (`KernelId::VariableAnnuity` and `DeferredAnnuityFamily`,
//! Issue #456).
//!
//! Unlike internal self-consistency suites (`vamc_rider_parity.rs` and
//! `va_nested_parity.rs`), every test in this file validates RIPS's absolute
//! dollar guarantee PVs and rider fees against **independent external
//! closed-form mathematical benchmarks** or externally supplied published
//! benchmark tables:
//!
//! 1. **Commercial-safe clean-room analytical benchmarks** (always run in CI):
//!    - **Hardy (2003), *Investment Guarantees: Modeling and Risk Management
//!      for Equity-Linked Life Insurance* (John Wiley & Sons)**:
//!      - Chapter 3 / Chapter 7 closed-form Black–Scholes European put formula
//!        for **GMMB** across strikes (OTM / ATM / ITM), 5% annual roll-up,
//!        volatilities, and 10-year / 20-year horizons.
//!      - Closed-form **non-renewing GMAB** guarantee put + exact risk-neutral
//!        fee martingale PV projected past maturity (verifying both absolute
//!        fair value and zero post-maturity fee/claim leakage).
//!      - Section 3.4 closed-form mortality-weighted monthly Black–Scholes sum
//!        for **GMDB** (both Return-of-Premium and 5% Annual Roll-Up) under
//!        age-dependent mortality.
//!      - Chapter 8 **fair rider fee equilibrium** $c^*$ where exact analytical
//!        $\text{PV}(\text{rider fees}) = \text{PV}(\text{GMMB guarantee})$,
//!        verifying RIPS `NetGuaranteeCostPv` crosses zero at $c^*$ within
//!        Monte Carlo standard error.
//!      - Closed-form Black–Scholes put on deterministic annuity factor for
//!        **GMIB `LumpSumPv`**.
//!    - **Milevsky & Salisbury (2006)** analytical zero-volatility ($\sigma = 0$)
//!      closed-form bounds for **finite-balance GMWB** and **lifetime GLWB**,
//!      plus stochastic convexity ($\sigma > 0$ option-value positivity) and
//!      lifetime-over-finite dominance.
//! 2. **19-archetype VA no-arbitrage dominance + optional external VAMC harness**
//!    (`mod va_19_archetype_and_external_vamc`):
//!    - All committed tests and scenarios in this repository are **MIT clean-room**
//!      (zero CC BY-NC-ND 4.0 / GPL-2 datasets or tables are shipped in the repo).
//!    - Always-on CI test verifies all 19 VA rider archetypes under clean-room
//!      risk-neutral GBM scenarios for positive finite FMVs, economic/no-arbitrage
//!      dominance orderings across every rider family, and
//!      `DeferredAnnuityFamily` ↔ `run_va_nested_cpu_f64` parity.
//!    - Optional `#[ignore]` external-table harness (`VAMC_REFERENCE_FMV_CSV`)
//!      allows users who separately obtain Gan & Valdez (2017) / CRAN `vamc`
//!      reference CSVs (published externally under CC BY-NC-ND 4.0 / GPL-2) to
//!      compare RIPS FMVs locally without redistributing third-party data here.

mod common;

use std::collections::HashMap;

use actuarial_math::annuity::{
    BenefitBaseGrowth, Crediting, DeferredAnnuitySpec, FeeBasis, FeeFrequency, GlwbSpec, GmabSpec,
    GmdbSpec, GmibSettlement, GmibSpec, GmmbSpec, RebalancingCadence, SeparateAccountOption,
    VaProductTemplate,
};
use actuarial_math::fixed::ProjectionAssumptions;
use actuarial_math::gpu::va_nested::{
    monthly_decrement, pack_va_policy, run_va_nested_cpu_f64, step_va_month_f64,
};
use actuarial_math::gpu::{VaNestedConfig, VaPackInputs, VaValuationMetric};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::deferred_annuity::{
    CreditState, CreditingTerms, DeferredAnnuityFamily, DeferredAnnuityState,
};
use actuarial_math::policy_month::{PolicyClock, PolicyMonthState, PremiumTerms, step_month};
use actuarial_math::scenario::asset_class::AssetClass;
use actuarial_math::scenario::riskneutral::norm_cdf;
use actuarial_math::scenario::vul_returns::VulReturnAssumption;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use rand_distr::{Distribution, StandardNormal};

// ============================================================================
// Independent External Closed-Form Pricing Helpers (Hardy 2003)
// ============================================================================

/// Exact Black–Scholes European put price on a fee-dragged equity fund
/// (Hardy 2003, *Investment Guarantees*, §3.3):
///
/// `P_BS(F_disc, K, T, r, sigma) = K * exp(-r*T) * Phi(-d2) - F_disc * Phi(-d1)`
///
/// where `spot_after_fee_drag = S_0 * eta^M` is the time-0 present value of
/// the fee-dragged fund unit at maturity `T = M / 12` (exact discrete-month
/// fee retention `eta`), `strike` is the deterministic guarantee `K`, `r` is
/// the continuously compounded risk-free short rate, and `sigma` is annual
/// equity volatility.
fn hardy_bs_put(spot_after_fee_drag: f64, strike: f64, t: f64, r: f64, sigma: f64) -> f64 {
    if strike <= 0.0 {
        return 0.0;
    }
    if t <= 0.0 || sigma <= 0.0 {
        return (strike * (-r * t).exp() - spot_after_fee_drag).max(0.0);
    }
    if spot_after_fee_drag <= 0.0 {
        return strike * (-r * t).exp();
    }
    let vol_sqrt_t = sigma * t.sqrt();
    let d1 = ((spot_after_fee_drag / strike).ln() + (r + 0.5 * sigma * sigma) * t) / vol_sqrt_t;
    let d2 = d1 - vol_sqrt_t;
    strike * (-r * t).exp() * norm_cdf(-d2) - spot_after_fee_drag * norm_cdf(-d1)
}

/// Generate `num_scenarios` (must be even) antithetic monthly risk-neutral GBM
/// return paths for a single equity fund (`AssetClass::Equity`, slot 0) with
/// continuously compounded short rate `r` and annual volatility `sigma`, plus
/// matching cumulative discount factors `D(0, t) = exp(-r * t / 12)`.
fn generate_antithetic_bs_scenarios(
    num_scenarios: usize,
    months: usize,
    r: f64,
    sigma: f64,
    seed: u64,
) -> (Vec<[f64; 8]>, Vec<f64>) {
    assert!(
        num_scenarios.is_multiple_of(2),
        "antithetic generator requires even num_scenarios"
    );
    let dt = 1.0 / 12.0;
    let drift = (r - 0.5 * sigma * sigma) * dt;
    let vol = sigma * dt.sqrt();

    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut rn_returns = vec![[0.0_f64; 8]; num_scenarios * months];
    let disc_stride = months + 1;
    let mut rn_disc = vec![0.0_f64; num_scenarios * disc_stride];

    let half = num_scenarios / 2;
    for pair in 0..half {
        let s_pos = 2 * pair;
        let s_neg = s_pos + 1;
        for m in 0..months {
            let z: f64 = StandardNormal.sample(&mut rng);
            rn_returns[s_pos * months + m][0] = (drift + vol * z).exp() - 1.0;
            rn_returns[s_neg * months + m][0] = (drift - vol * z).exp() - 1.0;
        }
        for t in 0..=months {
            let df = (-r * (t as f64) * dt).exp();
            rn_disc[s_pos * disc_stride + t] = df;
            rn_disc[s_neg * disc_stride + t] = df;
        }
    }

    (rn_returns, rn_disc)
}

/// Compute mean and antithetic-paired standard error from per-scenario PVs
/// where scenarios `(2k, 2k+1)` are antithetic pairs.
fn antithetic_mean_and_se(scenario_pvs: &[f64]) -> (f64, f64) {
    assert!(scenario_pvs.len() >= 2 && scenario_pvs.len().is_multiple_of(2));
    let pairs = scenario_pvs.len() / 2;
    let pair_means: Vec<f64> = (0..pairs)
        .map(|k| 0.5 * (scenario_pvs[2 * k] + scenario_pvs[2 * k + 1]))
        .collect();
    let mean = pair_means.iter().sum::<f64>() / pairs as f64;
    let var = pair_means
        .iter()
        .map(|&x| (x - mean) * (x - mean))
        .sum::<f64>()
        / (pairs - 1) as f64;
    (mean, (var / pairs as f64).sqrt())
}

fn flat_mortality_set(annual_q: f64) -> MortalityAssumptionSet {
    let min_age = 20_u32;
    let max_age = 120_u32;
    let max_dur = 140_u32;
    let rates = vec![annual_q; (max_age - min_age + 1) as usize * max_dur as usize];
    let table = MortalityTable::new(rates, min_age, max_age, max_dur, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn escalating_mortality_set() -> MortalityAssumptionSet {
    let min_age = 20_u32;
    let max_age = 120_u32;
    let max_dur = 80_u32;
    let mut rates = Vec::with_capacity((max_age - min_age + 1) as usize * max_dur as usize);
    for age in min_age..=max_age {
        // Realistic Gompertz-style annual mortality curve (age 50 -> ~0.64%, age 80 -> ~8.2%).
        let q = (0.0005 * (0.085 * (age as f64 - 20.0)).exp()).min(0.45);
        for _ in 0..max_dur {
            rates.push(q);
        }
    }
    let table = MortalityTable::new(rates, min_age, max_age, max_dur, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn mortality_row(mort: &MortalityAssumptionSet, issue_age: u32, years: usize) -> Vec<f64> {
    (1..=years)
        .map(|yr| {
            let q = actuarial_math::mortality::get_effective_mortality_rate(
                mort,
                None,
                issue_age,
                yr as u32,
                Some(2025 + yr as u32 - 1),
            )
            .unwrap_or(0.0);
            monthly_decrement(q)
        })
        .collect()
}

fn single_equity_spec(
    code: &str,
    issue_age: u32,
    fund_expense: f64,
    me_rate: f64,
) -> DeferredAnnuitySpec {
    DeferredAnnuitySpec {
        product_code: code.to_string(),
        issue_age,
        me_rate,
        admin_rate: 0.0,
        surrender_charge: vec![],
        free_withdrawal_pct: 0.0,
        gmdb: None,
        glwb: None,
        gmab: None,
        gmmb: None,
        gmib: None,
        crediting: Crediting::SeparateAccount {
            options: vec![SeparateAccountOption {
                class: AssetClass::Equity,
                expense_annual: fund_expense,
                gross_return_annual: 0.0,
            }],
            rebalancing: RebalancingCadence::Monthly,
        },
        floor: None,
    }
}

fn vul_returns_from_path(
    allocation: &HashMap<AssetClass, f64>,
    path: &[[f64; 8]],
) -> VulReturnAssumption {
    let mut series: HashMap<AssetClass, Vec<f64>> = HashMap::new();
    for &class in allocation.keys() {
        let idx = class.index();
        series.insert(class, path.iter().map(|v| v[idx]).collect());
    }
    VulReturnAssumption::Scenario {
        allocations: allocation.clone(),
        return_series: series,
    }
}

/// Build the `CreditState` matching `spec.crediting` (split subaccounts when
/// rebalancing is non-monthly, default blended otherwise).
fn initial_credit_state(
    spec: &DeferredAnnuitySpec,
    allocation: &HashMap<AssetClass, f64>,
    initial_av: f64,
) -> CreditState {
    let Crediting::SeparateAccount {
        options,
        rebalancing,
    } = &spec.crediting
    else {
        return CreditState::default();
    };
    if *rebalancing == RebalancingCadence::Monthly {
        CreditState::default()
    } else {
        let subaccounts = options
            .iter()
            .map(|o| initial_av * allocation.get(&o.class).copied().unwrap_or(0.0))
            .collect();
        CreditState::SeparateAccount { subaccounts }
    }
}

/// Evaluate one policy path on the full CPU `DeferredAnnuityFamily` (`step_month`)
/// to verify exact path-level agreement with `run_va_nested_cpu_f64`.
#[allow(clippy::too_many_arguments)]
fn run_family_path_pv(
    spec: &DeferredAnnuitySpec,
    initial_state: DeferredAnnuityState,
    allocation: &HashMap<AssetClass, f64>,
    returns: &[[f64; 8]],
    disc: &[f64],
    mort: &MortalityAssumptionSet,
    valuation_discount_rate: f64,
) -> (f64, f64) {
    let vul_ret = vul_returns_from_path(allocation, returns);
    let assumptions = ProjectionAssumptions {
        mortality: mort,
        underwriting: None,
        lapse: None,
        discount_rate: valuation_discount_rate,
        max_years: None,
    };
    let family = DeferredAnnuityFamily {
        spec,
        crediting: CreditingTerms::SeparateAccount {
            allocation,
            returns: &vul_ret,
        },
        withdrawal_utilization: 0.0,
        annuitization_mortality: Some(mort),
        annuitization_underwriting: None,
        valuation_discount_rate,
    };
    let mut st = PolicyMonthState {
        inforce: 1.0,
        clock: PolicyClock::at_issue(spec.issue_age, Some(2025)),
        rates: Default::default(),
        contract: initial_state,
    };
    let prem_terms = PremiumTerms {
        annual: 0.0,
        mode: 1,
    };

    let mut claims_pv = 0.0;
    let mut rider_fees_pv = 0.0;
    for t in 0..returns.len() {
        let Some(step) = step_month(&family, &mut st, &assumptions, prem_terms, &0.0)
            .expect("DeferredAnnuityFamily step_month must succeed")
        else {
            break;
        };
        let av = step.contract.eom_account_value;
        let deaths = step.bom_inforce * step.mortality_rate;
        let db_excess = (step.death_benefit - av).max(0.0);
        let mat_excess_total = if step.maturity_benefit > 0.0 {
            (step.maturity_benefit - step.eom_inforce * av).max(0.0)
        } else {
            0.0
        };
        let claims = deaths * db_excess
            + step.contract.glwb_payment
            + step.contract.gmab_topup
            + mat_excess_total
            + step.contract.gmib_payment;
        let rider_fees = step.contract.gmdb_fee
            + step.contract.glwb_fee
            + step.contract.gmab_fee
            + step.contract.gmmb_fee
            + step.contract.gmib_fee;
        let df = disc[t + 1];
        claims_pv += claims * df;
        rider_fees_pv += rider_fees * df;
    }

    (claims_pv, rider_fees_pv)
}

// ============================================================================
// 1. Clean-Room Commercial-Safe External Analytical Benchmarks
// ============================================================================

/// **Hardy (2003), Ch. 3 & Ch. 7 — Closed-Form Black–Scholes GMMB Parity.**
///
/// Validates RIPS's `run_va_nested_cpu_f64` (and spot-checks full-engine
/// `DeferredAnnuityFamily`) against the exact closed-form Black–Scholes put
/// formula across OTM (75%), ATM (100%), ITM (125%) strikes, 5% Roll-Up, and
/// both 10-year and 20-year horizons.
#[test]
fn hardy_2003_gmmb_closed_form_black_scholes_parity() {
    struct Case {
        label: &'static str,
        term_years: u32,
        r: f64,
        sigma: f64,
        fund_exp: f64,
        me_rate: f64,
        rider_fee: f64,
        annual_q: f64,
        initial_av: f64,
        initial_strike: f64,
        rollup_rate: Option<f64>,
    }

    let cases = [
        Case {
            label: "10y ATM (sigma=20%, r=4%, q=1%)",
            term_years: 10,
            r: 0.04,
            sigma: 0.20,
            fund_exp: 0.004,
            me_rate: 0.015,
            rider_fee: 0.005,
            annual_q: 0.01,
            initial_av: 100_000.0,
            initial_strike: 100_000.0,
            rollup_rate: None,
        },
        Case {
            label: "10y OTM 75% strike (sigma=25%, r=3%)",
            term_years: 10,
            r: 0.03,
            sigma: 0.25,
            fund_exp: 0.005,
            me_rate: 0.012,
            rider_fee: 0.003,
            annual_q: 0.008,
            initial_av: 100_000.0,
            initial_strike: 75_000.0,
            rollup_rate: None,
        },
        Case {
            label: "10y ITM 125% strike (sigma=18%, r=4.5%)",
            term_years: 10,
            r: 0.045,
            sigma: 0.18,
            fund_exp: 0.003,
            me_rate: 0.010,
            rider_fee: 0.006,
            annual_q: 0.012,
            initial_av: 100_000.0,
            initial_strike: 125_000.0,
            rollup_rate: None,
        },
        Case {
            label: "10y 5% annual roll-up (sigma=20%, r=4%)",
            term_years: 10,
            r: 0.04,
            sigma: 0.20,
            fund_exp: 0.004,
            me_rate: 0.015,
            rider_fee: 0.006,
            annual_q: 0.01,
            initial_av: 100_000.0,
            initial_strike: 100_000.0,
            rollup_rate: Some(0.05),
        },
        Case {
            label: "20y high-vol ATM (sigma=25%, r=5%, q=1.5%)",
            term_years: 20,
            r: 0.05,
            sigma: 0.25,
            fund_exp: 0.004,
            me_rate: 0.014,
            rider_fee: 0.005,
            annual_q: 0.015,
            initial_av: 100_000.0,
            initial_strike: 100_000.0,
            rollup_rate: None,
        },
    ];

    let num_scenarios = 16_000;
    let alloc = HashMap::from([(AssetClass::Equity, 1.0)]);

    for (idx, c) in cases.iter().enumerate() {
        let months = (c.term_years * 12) as usize;
        let (rn_returns, rn_disc) = generate_antithetic_bs_scenarios(
            num_scenarios,
            months,
            c.r,
            c.sigma,
            2003_0001 + idx as u64,
        );
        let mort = flat_mortality_set(c.annual_q);
        let mort_row = mortality_row(&mort, 55, c.term_years as usize + 5);

        let mut spec = single_equity_spec("HARDY_GMMB", 55, c.fund_exp, c.me_rate);
        spec.gmmb = Some(GmmbSpec {
            fee_rate: c.rider_fee,
            fee_frequency: FeeFrequency::Monthly,
            fee_basis: FeeBasis::AccountValue,
            growth: match c.rollup_rate {
                Some(rate) => BenefitBaseGrowth::RollUp {
                    rate,
                    cap_multiple: None,
                    stop_age: None,
                    stop_on_withdrawal: false,
                },
                None => BenefitBaseGrowth::ReturnOfPremium,
            },
            default_term_years: c.term_years,
        });

        let state = DeferredAnnuityState {
            account_value: c.initial_av,
            gmmb_base: c.initial_strike,
            initial_gmmb_base: c.initial_strike,
            maturity_month: Some(c.term_years * 12),
            credit: initial_credit_state(&spec, &alloc, c.initial_av),
            ..Default::default()
        };

        let (pol, open) = pack_va_policy(&VaPackInputs {
            spec: &spec,
            state: &state,
            allocation: &alloc,
            clock: PolicyClock::at_issue(55, Some(2025)),
            inforce: 1.0,
            single_premium: 0.0,
            withdrawal_utilization: 0.0,
            horizon_months: c.term_years * 12,
            mort_cell_idx: 0,
            lapse_cell_idx: 0,
            annuitization_mortality: None,
            annuitization_underwriting: None,
            valuation_discount_rate: c.r,
        })
        .expect("pack_va_policy succeeds");

        let cfg = VaNestedConfig {
            switch_points: vec![0],
            outer_months: 0,
            max_inner_months: c.term_years * 12,
            mort_stride: mort_row.len() as u32,
            lapse_stride: 0,
            metric: VaValuationMetric::GuaranteeClaimsPv,
        };
        let res = run_va_nested_cpu_f64(
            &[pol],
            &[open],
            &[],
            &rn_returns,
            &rn_disc,
            num_scenarios,
            &mort_row,
            &[],
            &cfg,
        );
        let (mc_mean, mc_se) = antithetic_mean_and_se(&res.switch_points[0].scenario_pvs);

        // Exact Hardy (2003) closed-form analytical Black–Scholes GMMB put PV:
        let eta = (1.0 - c.fund_exp / 12.0) * (1.0 - c.me_rate / 12.0) * (1.0 - c.rider_fee / 12.0);
        let spot_dragged = c.initial_av * eta.powi(months as i32);
        // RollUp fires on anniversaries month = 13, 25, ..., 12*T - 11 => (T - 1) times.
        let effective_strike = match c.rollup_rate {
            Some(rate) => c.initial_strike * (1.0 + rate).powi((c.term_years - 1) as i32),
            None => c.initial_strike,
        };
        let t_px = (1.0 - monthly_decrement(c.annual_q)).powi(months as i32);
        let analytic_pv = t_px
            * hardy_bs_put(
                spot_dragged,
                effective_strike,
                c.term_years as f64,
                c.r,
                c.sigma,
            );

        let err = (mc_mean - analytic_pv).abs();
        let z_score = err / mc_se.max(1e-9);
        let rel = err / analytic_pv.max(1.0);
        assert!(
            z_score <= 3.5 && rel <= 0.02,
            "Hardy GMMB [{}]: MC={mc_mean:.2} (SE={mc_se:.2}) vs BS={analytic_pv:.2} \
             (z={z_score:.2}, rel={rel:.4})",
            c.label
        );

        // Spot-check path 0 against full CPU `DeferredAnnuityFamily` to < 1e-8.
        let disc_slice = &rn_disc[0..=months];
        let ret_slice = &rn_returns[0..months];
        let (fam_claims, _) =
            run_family_path_pv(&spec, state, &alloc, ret_slice, disc_slice, &mort, c.r);
        let kern_claims = res.switch_points[0].scenario_pvs[0];
        let path_diff = (fam_claims - kern_claims).abs();
        assert!(
            path_diff <= 1e-8 * fam_claims.abs().max(1.0),
            "Hardy GMMB [{}] path-0 family vs kernel diff={path_diff:.3e}",
            c.label
        );
    }
}

/// **Hardy (2003) — Non-Renewing GMAB Put + Exact Risk-Neutral Fee Martingale.**
///
/// Projects a 10-year non-renewing GMAB for **20 years (240 months)** and
/// verifies:
/// 1. Guarantee claims PV over 20 years equals the exact 10-year Black–Scholes
///    put PV (weighted by BOM survival `{}_{(M-1)/12} p_x`, since GMAB top-up
///    occurs prior to month-M mortality).
/// 2. Rider fees PV over 20 years equals the exact closed-form 10-year
///    risk-neutral martingale fee sum (proving zero fee leakage in years 11–20).
#[test]
fn hardy_2003_gmab_non_renewing_matches_closed_form_put_and_fee_martingale() {
    let term_years = 10_u32;
    let proj_months = 240_usize; // Project 10 full years PAST maturity.
    let mat_months = (term_years * 12) as usize;
    let r = 0.04;
    let sigma = 0.20;
    let fund_exp = 0.004;
    let me_rate = 0.015;
    let rider_fee = 0.006;
    let annual_q = 0.01;
    let s0 = 100_000.0;
    let num_scenarios = 8_000;

    let (rn_returns, rn_disc) =
        generate_antithetic_bs_scenarios(num_scenarios, proj_months, r, sigma, 2003_0002);
    let mort = flat_mortality_set(annual_q);
    let mort_row = mortality_row(&mort, 55, 25);
    let alloc = HashMap::from([(AssetClass::Equity, 1.0)]);

    let mut spec = single_equity_spec("HARDY_GMAB", 55, fund_exp, me_rate);
    spec.gmab = Some(GmabSpec {
        fee_rate: rider_fee,
        fee_frequency: FeeFrequency::Monthly,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::ReturnOfPremium,
        default_term_years: term_years,
        auto_renew: false,
    });

    let state = DeferredAnnuityState {
        account_value: s0,
        gmab_base: s0,
        initial_gmab_base: s0,
        maturity_month: Some(term_years * 12),
        credit: initial_credit_state(&spec, &alloc, s0),
        ..Default::default()
    };

    let (pol, open) = pack_va_policy(&VaPackInputs {
        spec: &spec,
        state: &state,
        allocation: &alloc,
        clock: PolicyClock::at_issue(55, Some(2025)),
        inforce: 1.0,
        single_premium: 0.0,
        withdrawal_utilization: 0.0,
        horizon_months: proj_months as u32,
        mort_cell_idx: 0,
        lapse_cell_idx: 0,
        annuitization_mortality: None,
        annuitization_underwriting: None,
        valuation_discount_rate: r,
    })
    .expect("pack_va_policy succeeds");

    let cfg_claims = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: proj_months as u32,
        mort_stride: mort_row.len() as u32,
        lapse_stride: 0,
        metric: VaValuationMetric::GuaranteeClaimsPv,
    };
    let res_claims = run_va_nested_cpu_f64(
        &[pol],
        &[open],
        &[],
        &rn_returns,
        &rn_disc,
        num_scenarios,
        &mort_row,
        &[],
        &cfg_claims,
    );

    let cfg_net = VaNestedConfig {
        metric: VaValuationMetric::NetGuaranteeCostPv,
        ..cfg_claims.clone()
    };
    let res_net = run_va_nested_cpu_f64(
        &[pol],
        &[open],
        &[],
        &rn_returns,
        &rn_disc,
        num_scenarios,
        &mort_row,
        &[],
        &cfg_net,
    );

    let fee_pvs: Vec<f64> = res_claims.switch_points[0]
        .scenario_pvs
        .iter()
        .zip(&res_net.switch_points[0].scenario_pvs)
        .map(|(&c, &n)| c - n)
        .collect();

    let (claims_mean, claims_se) =
        antithetic_mean_and_se(&res_claims.switch_points[0].scenario_pvs);
    let (fees_mean, fees_se) = antithetic_mean_and_se(&fee_pvs);

    // Exact closed-form Hardy Black–Scholes put PV (BOM survival at month 120):
    let eta_pre = (1.0 - fund_exp / 12.0) * (1.0 - me_rate / 12.0);
    let eta = eta_pre * (1.0 - rider_fee / 12.0);
    let q_m = monthly_decrement(annual_q);
    let bom_at_mat = (1.0 - q_m).powi((mat_months - 1) as i32);
    let analytic_claims = bom_at_mat
        * hardy_bs_put(
            s0 * eta.powi(mat_months as i32),
            s0,
            term_years as f64,
            r,
            sigma,
        );

    // Exact risk-neutral martingale PV of monthly AV-based rider fees over months 1..=120
    // (zero fees in months 121..=240 after non-renewing maturity):
    let mut analytic_fees = 0.0;
    for k in 1..=mat_months {
        let bom_k = (1.0 - q_m).powi((k - 1) as i32);
        let expected_disc_av_pre_fee = s0 * eta.powi((k - 1) as i32) * eta_pre;
        analytic_fees += bom_k * (rider_fee / 12.0) * expected_disc_av_pre_fee;
    }

    let z_claims = (claims_mean - analytic_claims).abs() / claims_se.max(1e-9);
    let z_fees = (fees_mean - analytic_fees).abs() / fees_se.max(1e-9);
    assert!(
        z_claims <= 3.5 && (claims_mean - analytic_claims).abs() / analytic_claims <= 0.015,
        "Hardy GMAB claims: MC={claims_mean:.2} (SE={claims_se:.2}) vs BS={analytic_claims:.2} (z={z_claims:.2})"
    );
    assert!(
        z_fees <= 3.5 && (fees_mean - analytic_fees).abs() / analytic_fees <= 0.005,
        "Hardy GMAB fees (20y proj, 10y non-renewing): MC={fees_mean:.2} (SE={fees_se:.2}) vs exact={analytic_fees:.2} (z={z_fees:.2})"
    );

    // Spot-check full CPU `DeferredAnnuityFamily` on path 0.
    let (fam_claims, fam_fees) = run_family_path_pv(
        &spec,
        state,
        &alloc,
        &rn_returns[0..proj_months],
        &rn_disc[0..=proj_months],
        &mort,
        r,
    );
    assert!(
        (fam_claims - res_claims.switch_points[0].scenario_pvs[0]).abs()
            <= 1e-8 * fam_claims.max(1.0)
            && (fam_fees - fee_pvs[0]).abs() <= 1e-8 * fam_fees.max(1.0),
        "GMAB path-0 family vs kernel mismatch: claims=({fam_claims:.6}, {:.6}) fees=({fam_fees:.6}, {:.6})",
        res_claims.switch_points[0].scenario_pvs[0],
        fee_pvs[0]
    );
}

/// **Hardy (2003), §3.4 — Closed-Form Mortality-Weighted Monthly Black–Scholes Sum for GMDB.**
///
/// Tests BOTH Return-of-Premium and 5% Annual Roll-Up GMDB over a 15-year
/// horizon under escalating age-dependent mortality (issue age 60 -> 75).
#[test]
fn hardy_2003_gmdb_rop_and_rollup_closed_form_sum_parity() {
    let horizon_years = 15_u32;
    let months = (horizon_years * 12) as usize;
    let issue_age = 60_u32;
    let r = 0.04;
    let sigma = 0.22;
    let fund_exp = 0.004;
    let me_rate = 0.015;
    let rider_fee = 0.0035;
    let s0 = 100_000.0;
    let num_scenarios = 8_000;

    let (rn_returns, rn_disc) =
        generate_antithetic_bs_scenarios(num_scenarios, months, r, sigma, 2003_0003);
    let mort = escalating_mortality_set();
    let mort_row = mortality_row(&mort, issue_age, horizon_years as usize + 5);
    let alloc = HashMap::from([(AssetClass::Equity, 1.0)]);

    for (label, rollup_rate) in [
        ("GMDB Return-of-Premium", None),
        ("GMDB 5% Annual Roll-Up", Some(0.05)),
    ] {
        let mut spec = single_equity_spec("HARDY_GMDB", issue_age, fund_exp, me_rate);
        spec.gmdb = Some(GmdbSpec {
            fee_rate: rider_fee,
            fee_frequency: FeeFrequency::Monthly,
            fee_basis: FeeBasis::AccountValue,
            growth: match rollup_rate {
                Some(rate) => BenefitBaseGrowth::RollUp {
                    rate,
                    cap_multiple: None,
                    stop_age: None,
                    stop_on_withdrawal: false,
                },
                None => BenefitBaseGrowth::ReturnOfPremium,
            },
        });

        let state = DeferredAnnuityState {
            account_value: s0,
            gmdb_base: s0,
            initial_gmdb_base: s0,
            credit: initial_credit_state(&spec, &alloc, s0),
            ..Default::default()
        };

        let (pol, open) = pack_va_policy(&VaPackInputs {
            spec: &spec,
            state: &state,
            allocation: &alloc,
            clock: PolicyClock::at_issue(issue_age, Some(2025)),
            inforce: 1.0,
            single_premium: 0.0,
            withdrawal_utilization: 0.0,
            horizon_months: months as u32,
            mort_cell_idx: 0,
            lapse_cell_idx: 0,
            annuitization_mortality: None,
            annuitization_underwriting: None,
            valuation_discount_rate: r,
        })
        .expect("pack_va_policy succeeds");

        let cfg = VaNestedConfig {
            switch_points: vec![0],
            outer_months: 0,
            max_inner_months: months as u32,
            mort_stride: mort_row.len() as u32,
            lapse_stride: 0,
            metric: VaValuationMetric::GuaranteeClaimsPv,
        };
        let res = run_va_nested_cpu_f64(
            &[pol],
            &[open],
            &[],
            &rn_returns,
            &rn_disc,
            num_scenarios,
            &mort_row,
            &[],
            &cfg,
        );
        let (mc_mean, mc_se) = antithetic_mean_and_se(&res.switch_points[0].scenario_pvs);

        // Exact Hardy (2003, §3.4) mortality-weighted sum of monthly Black–Scholes puts:
        let eta = (1.0 - fund_exp / 12.0) * (1.0 - me_rate / 12.0) * (1.0 - rider_fee / 12.0);
        let mut analytic_pv = 0.0;
        let mut survival = 1.0;
        for m in 1..=months {
            let yr_idx = (m - 1) / 12;
            let q_m = mort_row[yr_idx];
            let g_m = match rollup_rate {
                Some(rate) => s0 * (1.0 + rate).powi(yr_idx as i32),
                None => s0,
            };
            let put_m = hardy_bs_put(s0 * eta.powi(m as i32), g_m, m as f64 / 12.0, r, sigma);
            analytic_pv += survival * q_m * put_m;
            survival *= 1.0 - q_m;
        }

        let err = (mc_mean - analytic_pv).abs();
        let z_score = err / mc_se.max(1e-9);
        let rel = err / analytic_pv.max(1.0);
        assert!(
            z_score <= 3.5 && rel <= 0.015,
            "Hardy [{label}]: MC={mc_mean:.2} (SE={mc_se:.2}) vs BS sum={analytic_pv:.2} \
             (z={z_score:.2}, rel={rel:.4})"
        );

        // Spot-check path 0 against `DeferredAnnuityFamily`.
        let (fam_claims, _) = run_family_path_pv(
            &spec,
            state,
            &alloc,
            &rn_returns[0..months],
            &rn_disc[0..=months],
            &mort,
            r,
        );
        assert!(
            (fam_claims - res.switch_points[0].scenario_pvs[0]).abs() <= 1e-8 * fam_claims.max(1.0),
            "Hardy [{label}] path-0 family vs kernel mismatch"
        );
    }
}

/// **Hardy (2003), Ch. 8 Fair Rider Fee Equilibrium $c^*$ & GMIB `LumpSumPv` Put Parity.**
///
/// 1. Solves by bisection for the exact annual AV-based GMMB rider fee $c^*$
///    where analytical `PV(rider fees(c*)) == PV(GMMB guarantee(c*))`,
///    and verifies RIPS `NetGuaranteeCostPv` is zero within MC SE at $c^*$,
///    strictly positive below $c^*$, and strictly negative above $c^*$.
/// 2. Verifies **GMIB `LumpSumPv`** against the exact Black–Scholes European
///    put with deterministic strike `K_IB = G_T * r_g * a_due(r_v)`.
#[test]
fn hardy_2003_fair_rider_fee_equilibrium_and_gmib_lump_sum_bs_parity() {
    let term_years = 10_u32;
    let months = (term_years * 12) as usize;
    let r = 0.04;
    let sigma = 0.20;
    let fund_exp = 0.004;
    let me_rate = 0.015;
    let annual_q = 0.01;
    let s0 = 100_000.0;
    let num_scenarios = 8_000;

    let (rn_returns, rn_disc) =
        generate_antithetic_bs_scenarios(num_scenarios, months, r, sigma, 2003_0004);
    let mort = flat_mortality_set(annual_q);
    let mort_row = mortality_row(&mort, 55, term_years as usize + 5);
    let q_m = monthly_decrement(annual_q);
    let alloc = HashMap::from([(AssetClass::Equity, 1.0)]);

    // Part 1: Solve exact Hardy (2003) fair GMMB fee rate c* via bisection.
    let net_cost_analytic = |c: f64| -> f64 {
        let eta_pre = (1.0 - fund_exp / 12.0) * (1.0 - me_rate / 12.0);
        let eta = eta_pre * (1.0 - c / 12.0);
        let t_px = (1.0 - q_m).powi(months as i32);
        let pv_claims = t_px
            * hardy_bs_put(
                s0 * eta.powi(months as i32),
                s0,
                term_years as f64,
                r,
                sigma,
            );
        let mut pv_fees = 0.0;
        for k in 1..=months {
            let bom_k = (1.0 - q_m).powi((k - 1) as i32);
            pv_fees += bom_k * (c / 12.0) * s0 * eta.powi((k - 1) as i32) * eta_pre;
        }
        pv_claims - pv_fees
    };

    let mut lo = 0.0_f64;
    let mut hi = 0.15_f64;
    for _ in 0..80 {
        let mid = 0.5 * (lo + hi);
        if net_cost_analytic(mid) > 0.0 {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let c_star = 0.5 * (lo + hi);
    assert!(
        net_cost_analytic(c_star).abs() < 1e-6 && c_star > 0.005 && c_star < 0.05,
        "fair fee bisection converged cleanly: c*={c_star:.6}"
    );

    let eval_net_cost = |fee_rate: f64| -> (f64, f64) {
        let mut spec = single_equity_spec("HARDY_FAIR_FEE", 55, fund_exp, me_rate);
        spec.gmmb = Some(GmmbSpec {
            fee_rate,
            fee_frequency: FeeFrequency::Monthly,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: term_years,
        });
        let state = DeferredAnnuityState {
            account_value: s0,
            gmmb_base: s0,
            initial_gmmb_base: s0,
            maturity_month: Some(term_years * 12),
            credit: initial_credit_state(&spec, &alloc, s0),
            ..Default::default()
        };
        let (pol, open) = pack_va_policy(&VaPackInputs {
            spec: &spec,
            state: &state,
            allocation: &alloc,
            clock: PolicyClock::at_issue(55, Some(2025)),
            inforce: 1.0,
            single_premium: 0.0,
            withdrawal_utilization: 0.0,
            horizon_months: months as u32,
            mort_cell_idx: 0,
            lapse_cell_idx: 0,
            annuitization_mortality: None,
            annuitization_underwriting: None,
            valuation_discount_rate: r,
        })
        .expect("pack_va_policy succeeds");
        let cfg = VaNestedConfig {
            switch_points: vec![0],
            outer_months: 0,
            max_inner_months: months as u32,
            mort_stride: mort_row.len() as u32,
            lapse_stride: 0,
            metric: VaValuationMetric::NetGuaranteeCostPv,
        };
        let res = run_va_nested_cpu_f64(
            &[pol],
            &[open],
            &[],
            &rn_returns,
            &rn_disc,
            num_scenarios,
            &mort_row,
            &[],
            &cfg,
        );
        antithetic_mean_and_se(&res.switch_points[0].scenario_pvs)
    };

    let (net_star, se_star) = eval_net_cost(c_star);
    let (net_low, _) = eval_net_cost((c_star - 0.005).max(0.0));
    let (net_high, _) = eval_net_cost(c_star + 0.005);
    assert!(
        net_star.abs() <= 3.5 * se_star,
        "Hardy fair fee c*={c_star:.5}: expected NetGuaranteeCostPv ~= 0, got {net_star:.2} (SE={se_star:.2})"
    );
    assert!(
        net_low > 0.0 && net_high < 0.0,
        "NetGuaranteeCostPv must cross zero around c*: low={net_low:.2}, star={net_star:.2}, high={net_high:.2}"
    );

    // Part 2: GMIB LumpSumPv closed-form Black–Scholes put parity.
    let gmib_fee = 0.006;
    let guaranteed_rate = 0.065; // Guaranteed annuitization rate r_g
    let val_disc = 0.035; // Market annuitization discount rate r_v (makes GMIB solidly ITM)
    let mut gmib_spec = single_equity_spec("HARDY_GMIB_LS", 55, fund_exp, me_rate);
    gmib_spec.gmib = Some(GmibSpec {
        fee_rate: gmib_fee,
        fee_frequency: FeeFrequency::Monthly,
        fee_basis: FeeBasis::AccountValue,
        growth: BenefitBaseGrowth::ReturnOfPremium,
        default_term_years: term_years,
        guaranteed_rate,
        valuation_discount_rate: Some(val_disc),
        settlement: GmibSettlement::LumpSumPv,
        election_rate: 1.0,
    });
    let gmib_state = DeferredAnnuityState {
        account_value: s0,
        gmib_base: s0,
        initial_gmib_base: s0,
        maturity_month: Some(term_years * 12),
        credit: initial_credit_state(&gmib_spec, &alloc, s0),
        ..Default::default()
    };
    let (pol, open) = pack_va_policy(&VaPackInputs {
        spec: &gmib_spec,
        state: &gmib_state,
        allocation: &alloc,
        clock: PolicyClock::at_issue(55, Some(2025)),
        inforce: 1.0,
        single_premium: 0.0,
        withdrawal_utilization: 0.0,
        horizon_months: months as u32,
        mort_cell_idx: 0,
        lapse_cell_idx: 0,
        annuitization_mortality: Some(&mort),
        annuitization_underwriting: None,
        valuation_discount_rate: val_disc,
    })
    .expect("pack_va_policy GMIB succeeds");

    let cfg_gmib = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: months as u32,
        mort_stride: mort_row.len() as u32,
        lapse_stride: 0,
        metric: VaValuationMetric::GuaranteeClaimsPv,
    };
    let res_gmib = run_va_nested_cpu_f64(
        &[pol],
        &[open],
        &[],
        &rn_returns,
        &rn_disc,
        num_scenarios,
        &mort_row,
        &[],
        &cfg_gmib,
    );
    let (gmib_mean, gmib_se) = antithetic_mean_and_se(&res_gmib.switch_points[0].scenario_pvs);

    // Independent closed-form constant-mortality annuity-due factor ratio `a_due(r_val) / a_due(r_guar)`
    // (for constant annual mortality q, `a_due(r) = sum_{k=0}^{120} (1 - q)^k * exp(-r * k)`):
    let closed_form_a_due = |disc_r: f64| -> f64 {
        let mut a = 0.0;
        let mut surv = 1.0;
        for k in 0_u32..=120 {
            if surv <= 1e-4 {
                break;
            }
            a += surv * (-disc_r * k as f64).exp();
            surv *= 1.0 - annual_q;
        }
        a
    };
    let a_guar = closed_form_a_due(guaranteed_rate);
    let a_val = closed_form_a_due(val_disc);
    let k_ib = s0 * (a_val / a_guar);
    let eta_gmib = (1.0 - fund_exp / 12.0) * (1.0 - me_rate / 12.0) * (1.0 - gmib_fee / 12.0);
    let t_px = (1.0 - q_m).powi(months as i32);
    let analytic_gmib = t_px
        * hardy_bs_put(
            s0 * eta_gmib.powi(months as i32),
            k_ib,
            term_years as f64,
            r,
            sigma,
        );
    let z_gmib = (gmib_mean - analytic_gmib).abs() / gmib_se.max(1e-9);
    assert!(
        z_gmib <= 3.5 && (gmib_mean - analytic_gmib).abs() / analytic_gmib <= 0.015,
        "Hardy GMIB LumpSumPv: MC={gmib_mean:.2} (SE={gmib_se:.2}) vs BS={analytic_gmib:.2} (z={z_gmib:.2})"
    );
}

/// **Milevsky & Salisbury (2006) — Exact Zero-Vol GMWB/GLWB Analytical Bounds,
/// Option-Value Convexity, and Lifetime-over-Finite Dominance.**
#[test]
fn milevsky_salisbury_gmwb_and_glwb_analytical_bounds_and_ordering() {
    let horizon_years = 30_u32;
    let months = (horizon_years * 12) as usize;
    let issue_age = 65_u32;
    let r = 0.02; // Low risk-free rate so 5% withdrawal rate exhausts AV cleanly.
    let fund_exp = 0.005;
    let me_rate = 0.015;
    let rider_fee = 0.0075;
    let annual_q = 0.015;
    let s0 = 100_000.0;
    let wd_rate = 0.05;

    let mort = flat_mortality_set(annual_q);
    let mort_row = mortality_row(&mort, issue_age, horizon_years as usize + 5);
    let q_m = monthly_decrement(annual_q);
    let alloc = HashMap::from([(AssetClass::Equity, 1.0)]);

    // Helper to build Finite GMWB or Lifetime GLWB spec with identical 5% rate.
    let build_wb = |finite_balance: bool| -> (DeferredAnnuitySpec, DeferredAnnuityState) {
        let mut spec = single_equity_spec(
            if finite_balance {
                "MS_FINITE_GMWB"
            } else {
                "MS_LIFETIME_GLWB"
            },
            issue_age,
            fund_exp,
            me_rate,
        );
        spec.glwb = Some(GlwbSpec {
            fee_rate: rider_fee,
            fee_frequency: FeeFrequency::Monthly,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            gawa_grid: vec![(0, wd_rate)],
            withdrawal_start_age: issue_age,
            for_life_min_age: issue_age,
            finite_balance,
        });
        let state = DeferredAnnuityState {
            account_value: s0,
            gwb: s0,
            initial_gwb_base: s0,
            gmwb_balance: if finite_balance { s0 } else { 0.0 },
            credit: initial_credit_state(&spec, &alloc, s0),
            ..Default::default()
        };
        (spec, state)
    };

    // 1. Deterministic zero-volatility path (sigma = 0): exact analytical recurrence check.
    let (det_ret, det_disc) = generate_antithetic_bs_scenarios(2, months, r, 0.0, 2006_0001);
    let r_m = (r / 12.0).exp() - 1.0;
    let eta =
        (1.0 + r_m) * (1.0 - fund_exp / 12.0) * (1.0 - me_rate / 12.0) * (1.0 - rider_fee / 12.0);

    // Independent exact deterministic recurrence for Lifetime GLWB:
    let mut av_det = s0;
    let mut depleted = false;
    let mut analytic_glwb_det = 0.0;
    let mut surv = 1.0;
    for m in 1..=months {
        let anniversary = (m - 1) % 12 == 0;
        let was_dep = depleted;
        if anniversary && !was_dep {
            let wd = (s0 * wd_rate).min(av_det);
            av_det -= wd;
        }
        av_det *= eta;
        if !depleted && av_det <= 0.005 {
            depleted = true;
        }
        let pay = if was_dep && anniversary {
            s0 * wd_rate
        } else {
            0.0
        };
        analytic_glwb_det += surv * pay * (-r * m as f64 / 12.0).exp();
        surv *= 1.0 - q_m;
    }
    assert!(
        analytic_glwb_det > 10_000.0,
        "deterministic GLWB must deplete and generate material post-depletion guarantee PV: {analytic_glwb_det:.2}"
    );

    let (glwb_spec, glwb_state) = build_wb(false);
    let (gmwb_spec, gmwb_state) = build_wb(true);

    let eval_pv = |spec: &DeferredAnnuitySpec,
                   state: &DeferredAnnuityState,
                   ret: &[[f64; 8]],
                   disc: &[f64],
                   n_scen: usize|
     -> f64 {
        let (pol, open) = pack_va_policy(&VaPackInputs {
            spec,
            state,
            allocation: &alloc,
            clock: PolicyClock::at_issue(issue_age, Some(2025)),
            inforce: 1.0,
            single_premium: 0.0,
            withdrawal_utilization: 0.0,
            horizon_months: months as u32,
            mort_cell_idx: 0,
            lapse_cell_idx: 0,
            annuitization_mortality: None,
            annuitization_underwriting: None,
            valuation_discount_rate: r,
        })
        .expect("pack_va_policy WB succeeds");
        let cfg = VaNestedConfig {
            switch_points: vec![0],
            outer_months: 0,
            max_inner_months: months as u32,
            mort_stride: mort_row.len() as u32,
            lapse_stride: 0,
            metric: VaValuationMetric::GuaranteeClaimsPv,
        };
        let res = run_va_nested_cpu_f64(
            &[pol],
            &[open],
            &[],
            ret,
            disc,
            n_scen,
            &mort_row,
            &[],
            &cfg,
        );
        res.switch_points[0].mean
    };

    let glwb_det_rips = eval_pv(&glwb_spec, &glwb_state, &det_ret, &det_disc, 2);
    let gmwb_det_rips = eval_pv(&gmwb_spec, &gmwb_state, &det_ret, &det_disc, 2);
    let rel_det = (glwb_det_rips - analytic_glwb_det).abs() / analytic_glwb_det;
    assert!(
        rel_det < 1e-10,
        "Milevsky-Salisbury det GLWB: RIPS={glwb_det_rips:.6} vs exact={analytic_glwb_det:.6} (rel={rel_det:.3e})"
    );
    // Also verify DeferredAnnuityFamily matches the deterministic path to < 1e-10.
    let (fam_glwb_det, _) = run_family_path_pv(
        &glwb_spec,
        glwb_state.clone(),
        &alloc,
        &det_ret[0..months],
        &det_disc[0..=months],
        &mort,
        r,
    );
    assert!(
        (fam_glwb_det - analytic_glwb_det).abs() / analytic_glwb_det < 1e-10,
        "DeferredAnnuityFamily det GLWB mismatch: {fam_glwb_det:.6} vs {analytic_glwb_det:.6}"
    );

    // 2. Stochastic volatility (sigma = 22%): option convexity & lifetime > finite dominance.
    let n_stoch = 4_000;
    let (stoch_ret, stoch_disc) =
        generate_antithetic_bs_scenarios(n_stoch, months, r, 0.22, 2006_0002);
    let glwb_stoch_rips = eval_pv(&glwb_spec, &glwb_state, &stoch_ret, &stoch_disc, n_stoch);
    let gmwb_stoch_rips = eval_pv(&gmwb_spec, &gmwb_state, &stoch_ret, &stoch_disc, n_stoch);

    assert!(
        glwb_stoch_rips > glwb_det_rips,
        "Lifetime GLWB option value must increase with volatility: stoch={glwb_stoch_rips:.2} <= det={glwb_det_rips:.2}"
    );
    assert!(
        gmwb_stoch_rips > gmwb_det_rips,
        "Finite GMWB option value must increase with volatility: stoch={gmwb_stoch_rips:.2} <= det={gmwb_det_rips:.2}"
    );
    assert!(
        glwb_stoch_rips > gmwb_stoch_rips,
        "Lifetime GLWB must strictly dominate Finite GMWB at equal 5% rate: GLWB={glwb_stoch_rips:.2} <= GMWB={gmwb_stoch_rips:.2}"
    );
}

/// Independent clean-room reference implementation for stochastic path-dependent
/// GMWB, Lifetime GLWB, annual StepUp ratchets, and RollUp (with optional cap
/// and `stop_on_withdrawal`), sharing zero code with `DeferredAnnuityFamily` or
/// `va_kernel_ir` (audit item C13).
///
/// Verifies all four audit reference criteria:
/// 1. Single-path & ensemble tie-out (`< 1e-10`) against BOTH `DeferredAnnuityFamily`
///    and `run_va_nested_cpu_f64` across 5 stochastic rider variants at `sigma = 25%`.
/// 2. Limiting cases: `sigma -> 0` convergence to deterministic closed form,
///    `rollup_rate = 0` identity to ReturnOfPremium, and deferred-past-horizon zero claims.
/// 3. Analytical no-arbitrage lower & upper bounds (deterministic floor and
///    zero-AV full-annuity-stream ceiling).
/// 4. Monte Carlo standard-error `O(1/sqrt(N))` convergence across `N = 250, 1000, 4000`.
#[test]
fn stochastic_path_dependent_riders_independent_reference_bounds_and_convergence() {
    #[derive(Clone, Copy)]
    enum RefGrowth {
        Rop,
        RollUp {
            rate: f64,
            cap_mult: Option<f64>,
            stop_on_wd: bool,
        },
        StepUp,
    }

    #[derive(Clone, Copy)]
    struct RefRider {
        finite_balance: bool,
        wd_start_age: u32,
        wd_rate: f64,
        rider_fee_annual: f64,
        growth: RefGrowth,
    }

    // Zero-shared-code clean-room path evaluator from contract formulas.
    #[allow(clippy::too_many_arguments)]
    fn ref_single_path_pv(
        s0: f64,
        issue_age: u32,
        fund_exp_annual: f64,
        me_rate_annual: f64,
        annual_q: f64,
        rider: RefRider,
        eq_returns: &[f64],
        disc_factors: &[f64],
    ) -> f64 {
        let e_m = (1.0 + fund_exp_annual).powf(1.0 / 12.0) - 1.0;
        let q_m = 1.0 - (1.0 - annual_q).powf(1.0 / 12.0);
        let mut av = s0;
        let mut gwb = s0;
        let initial_gwb = s0;
        let mut gmwb_bal = if rider.finite_balance { s0 } else { 0.0 };
        let mut gawa = 0.0;
        let mut has_wd = false;
        let mut depleted = false;
        let mut inforce = 1.0;
        let mut pv = 0.0;

        for (t, &g_m) in eq_returns.iter().enumerate() {
            if inforce < 1e-6 {
                break;
            }
            let m = (t + 1) as u32;
            let anniversary = (m - 1).is_multiple_of(12);
            let attained_age = issue_age + (m - 1) / 12;
            let was_depleted = depleted;

            // 1. Benefit-base growth on anniversaries after month 1.
            if m > 1 && anniversary {
                let prev_gwb = gwb;
                gwb = match rider.growth {
                    RefGrowth::Rop => gwb,
                    RefGrowth::RollUp {
                        rate,
                        cap_mult,
                        stop_on_wd,
                    } => {
                        if stop_on_wd && has_wd {
                            gwb
                        } else {
                            let grown = gwb * (1.0 + rate);
                            match cap_mult {
                                Some(cm) => grown.min(cm * initial_gwb),
                                None => grown,
                            }
                        }
                    }
                    RefGrowth::StepUp => gwb.max(av),
                };
                if rider.finite_balance {
                    if !has_wd && gwb > prev_gwb && gmwb_bal > 0.0 {
                        gmwb_bal += gwb - prev_gwb;
                    }
                } else if has_wd && gwb > prev_gwb {
                    gawa = rider.wd_rate * gwb;
                }
            }

            // 2. Guaranteed withdrawal.
            let mut gmwb_shortfall = 0.0;
            let wd = if rider.finite_balance {
                if anniversary
                    && m > 1
                    && attained_age >= rider.wd_start_age
                    && gmwb_bal > 1e-3
                    && gwb > 0.0
                {
                    has_wd = true;
                    let wag = gwb * rider.wd_rate;
                    let wa = wag.min(gmwb_bal).max(0.0);
                    gmwb_bal = (gmwb_bal - wa).max(0.0);
                    if gmwb_bal < 1e-3 {
                        gmwb_bal = 0.0;
                        gwb = 0.0;
                    }
                    let from_av = wa.min(av).max(0.0);
                    gmwb_shortfall = (wa - from_av).max(0.0);
                    from_av
                } else {
                    0.0
                }
            } else if !was_depleted
                && anniversary
                && attained_age >= rider.wd_start_age
                && gwb > 0.0
            {
                if !has_wd {
                    gawa = rider.wd_rate * gwb;
                    has_wd = true;
                }
                let w = gawa.min(av).max(0.0);
                gwb = (gwb - w).max(0.0);
                w
            } else {
                0.0
            };
            av -= wd;

            // 3. Fund growth, contract charges, and monthly AV-based rider fee.
            av = (av * ((1.0 + g_m) * (1.0 - e_m))).max(0.0);
            av = (av * (1.0 - me_rate_annual / 12.0)).max(0.0);
            let fee_active = !depleted && (gwb > 0.0 || (rider.finite_balance && gmwb_bal > 0.0));
            if fee_active && rider.rider_fee_annual > 0.0 {
                let fee = (rider.rider_fee_annual / 12.0 * av).min(av);
                av -= fee;
            }

            // 4. Depletion & insurer guarantee payment.
            if !depleted && av <= 0.005 {
                depleted = true;
            }
            let insurer_pay = if rider.finite_balance {
                gmwb_shortfall
            } else if was_depleted && anniversary {
                gawa
            } else {
                0.0
            };
            pv += inforce * insurer_pay * disc_factors[t + 1];

            // 5. Exhaustion check & mortality decrement.
            let guarantee_owed = if rider.finite_balance {
                gmwb_bal > 1e-3
            } else {
                depleted
            };
            let exhausted = av <= 0.0 && !guarantee_owed;
            inforce *= 1.0 - q_m;
            if exhausted {
                inforce = 0.0;
            }
        }
        pv
    }

    let horizon_years = 25_u32;
    let months = (horizon_years * 12) as usize;
    let issue_age = 60_u32;
    let r = 0.03;
    let fund_exp = 0.005;
    let me_rate = 0.015;
    let annual_q = 0.012;
    let s0 = 100_000.0;
    let mort = flat_mortality_set(annual_q);
    let mort_row = mortality_row(&mort, issue_age, horizon_years as usize + 5);
    let alloc = HashMap::from([(AssetClass::Equity, 1.0)]);

    let to_spec_and_state =
        |name: &str, rider: RefRider| -> (DeferredAnnuitySpec, DeferredAnnuityState) {
            let mut spec = single_equity_spec(name, issue_age, fund_exp, me_rate);
            let growth = match rider.growth {
                RefGrowth::Rop => BenefitBaseGrowth::ReturnOfPremium,
                RefGrowth::RollUp {
                    rate,
                    cap_mult,
                    stop_on_wd,
                } => BenefitBaseGrowth::RollUp {
                    rate,
                    cap_multiple: cap_mult,
                    stop_age: None,
                    stop_on_withdrawal: stop_on_wd,
                },
                RefGrowth::StepUp => BenefitBaseGrowth::StepUp {
                    frequency: FeeFrequency::Annual,
                    stop_age: None,
                },
            };
            spec.glwb = Some(GlwbSpec {
                fee_rate: rider.rider_fee_annual,
                fee_frequency: FeeFrequency::Monthly,
                fee_basis: FeeBasis::AccountValue,
                growth,
                finite_balance: rider.finite_balance,
                withdrawal_start_age: rider.wd_start_age,
                for_life_min_age: issue_age,
                gawa_grid: vec![(0, rider.wd_rate)],
            });
            let state = DeferredAnnuityState {
                account_value: s0,
                gwb: s0,
                initial_gwb_base: s0,
                gmwb_balance: if rider.finite_balance { s0 } else { 0.0 },
                credit: initial_credit_state(&spec, &alloc, s0),
                ..Default::default()
            };
            (spec, state)
        };

    let eval_kernel_scenarios = |spec: &DeferredAnnuitySpec,
                                 state: &DeferredAnnuityState,
                                 ret: &[[f64; 8]],
                                 disc: &[f64],
                                 n_scen: usize| {
        let (pol, open) = pack_va_policy(&VaPackInputs {
            spec,
            state,
            allocation: &alloc,
            clock: PolicyClock::at_issue(issue_age, Some(2025)),
            inforce: 1.0,
            single_premium: 0.0,
            withdrawal_utilization: 0.0,
            horizon_months: months as u32,
            mort_cell_idx: 0,
            lapse_cell_idx: 0,
            annuitization_mortality: None,
            annuitization_underwriting: None,
            valuation_discount_rate: r,
        })
        .expect("pack_va_policy C13 succeeds");
        let cfg = VaNestedConfig {
            switch_points: vec![0],
            outer_months: 0,
            max_inner_months: months as u32,
            mort_stride: mort_row.len() as u32,
            lapse_stride: 0,
            metric: VaValuationMetric::GuaranteeClaimsPv,
        };
        run_va_nested_cpu_f64(
            &[pol],
            &[open],
            &[],
            ret,
            disc,
            n_scen,
            &mort_row,
            &[],
            &cfg,
        )
        .switch_points[0]
            .scenario_pvs
            .clone()
    };

    // 1. Single-path & 64-path stochastic tie-out (sigma = 25%) across all 5 rider variants.
    let n_tie = 64_usize;
    let (tie_ret, tie_disc) = generate_antithetic_bs_scenarios(n_tie, months, r, 0.25, 2026_1301);
    let variants: [(&str, RefRider); 5] = [
        (
            "REF_GMWB_ROP",
            RefRider {
                finite_balance: true,
                wd_start_age: 65,
                wd_rate: 0.06,
                rider_fee_annual: 0.007,
                growth: RefGrowth::Rop,
            },
        ),
        (
            "REF_GMWB_ROLLUP_CAP",
            RefRider {
                finite_balance: true,
                wd_start_age: 65,
                wd_rate: 0.06,
                rider_fee_annual: 0.008,
                growth: RefGrowth::RollUp {
                    rate: 0.05,
                    cap_mult: Some(1.20),
                    stop_on_wd: true,
                },
            },
        ),
        (
            "REF_GMWB_STEPUP",
            RefRider {
                finite_balance: true,
                wd_start_age: 65,
                wd_rate: 0.06,
                rider_fee_annual: 0.008,
                growth: RefGrowth::StepUp,
            },
        ),
        (
            "REF_GLWB_STEPUP",
            RefRider {
                finite_balance: false,
                wd_start_age: 62,
                wd_rate: 0.05,
                rider_fee_annual: 0.009,
                growth: RefGrowth::StepUp,
            },
        ),
        (
            "REF_GLWB_ROLLUP_STOPWD",
            RefRider {
                finite_balance: false,
                wd_start_age: 65,
                wd_rate: 0.05,
                rider_fee_annual: 0.009,
                growth: RefGrowth::RollUp {
                    rate: 0.05,
                    cap_mult: Some(1.50),
                    stop_on_wd: true,
                },
            },
        ),
    ];

    for (name, rider) in variants {
        let (spec, state) = to_spec_and_state(name, rider);
        let kern_pvs = eval_kernel_scenarios(&spec, &state, &tie_ret, &tie_disc, n_tie);
        let mut positive_paths = 0usize;
        for s in 0..n_tie {
            let eq_path: Vec<f64> = (0..months).map(|t| tie_ret[s * months + t][0]).collect();
            let disc_path = &tie_disc[s * (months + 1)..(s + 1) * (months + 1)];
            let ref_pv = ref_single_path_pv(
                s0, issue_age, fund_exp, me_rate, annual_q, rider, &eq_path, disc_path,
            );
            let kern_pv = kern_pvs[s];
            let scale = ref_pv.abs().max(1.0);
            assert!(
                (kern_pv - ref_pv).abs() / scale < 1e-10,
                "{name} scenario {s}: kernel ({kern_pv:.8}) vs independent ref ({ref_pv:.8})"
            );
            // Also tie out DeferredAnnuityFamily on the first 4 volatile paths.
            if s < 4 {
                let (fam_pv, _) = run_family_path_pv(
                    &spec,
                    state.clone(),
                    &alloc,
                    &tie_ret[s * months..(s + 1) * months],
                    disc_path,
                    &mort,
                    r,
                );
                assert!(
                    (fam_pv - ref_pv).abs() / scale < 1e-10,
                    "{name} scenario {s}: DeferredAnnuityFamily ({fam_pv:.8}) vs independent ref ({ref_pv:.8})"
                );
            }
            if ref_pv > 1.0 {
                positive_paths += 1;
            }
        }
        assert!(
            positive_paths >= 10,
            "{name} must exercise guarantee claims across stochastic paths (got {positive_paths}/{n_tie})"
        );
    }

    // 2. Limiting cases:
    // (a) RollUp with rate = 0.0 equals ReturnOfPremium bit-for-bit on every stochastic path.
    let (gmwb_rop_spec, gmwb_rop_state) = to_spec_and_state("LIM_ROP", variants[0].1);
    let (gmwb_ru0_spec, gmwb_ru0_state) = to_spec_and_state(
        "LIM_RU0",
        RefRider {
            growth: RefGrowth::RollUp {
                rate: 0.0,
                cap_mult: None,
                stop_on_wd: false,
            },
            ..variants[0].1
        },
    );
    let pvs_rop =
        eval_kernel_scenarios(&gmwb_rop_spec, &gmwb_rop_state, &tie_ret, &tie_disc, n_tie);
    let pvs_ru0 =
        eval_kernel_scenarios(&gmwb_ru0_spec, &gmwb_ru0_state, &tie_ret, &tie_disc, n_tie);
    for s in 0..n_tie {
        assert!(
            (pvs_rop[s] - pvs_ru0[s]).abs() < 1e-12,
            "RollUp(0%) must equal ROP on path {s}: {} vs {}",
            pvs_ru0[s],
            pvs_rop[s]
        );
    }

    // (b) Deferring withdrawals past horizon yields identically zero claims even with StepUp.
    let (deferred_spec, deferred_state) = to_spec_and_state(
        "LIM_DEFERRED",
        RefRider {
            wd_start_age: issue_age + horizon_years + 5,
            ..variants[3].1
        },
    );
    let pvs_def = eval_kernel_scenarios(&deferred_spec, &deferred_state, &tie_ret, &tie_disc, 16);
    assert!(
        pvs_def.iter().all(|&v| v == 0.0),
        "withdrawals starting past horizon must yield 0 claim PV"
    );

    // (c) sigma -> 0 limit: stochastic StepUp GLWB converges to exact deterministic value.
    let glwb_su = variants[3].1;
    let (glwb_su_spec, glwb_su_state) = to_spec_and_state("LIM_SIGMA0", glwb_su);
    let (det_ret, det_disc) = generate_antithetic_bs_scenarios(2, months, r, 0.0, 2026_1302);
    let det_val = eval_kernel_scenarios(&glwb_su_spec, &glwb_su_state, &det_ret, &det_disc, 2)[0];
    let mut prev_err = f64::INFINITY;
    for sigma in [0.20, 0.05, 0.001] {
        let n_lim = 200;
        let (ret_s, disc_s) = generate_antithetic_bs_scenarios(n_lim, months, r, sigma, 2026_1303);
        let pvs = eval_kernel_scenarios(&glwb_su_spec, &glwb_su_state, &ret_s, &disc_s, n_lim);
        let mean = pvs.iter().sum::<f64>() / n_lim as f64;
        let err = (mean - det_val).abs();
        assert!(
            err < prev_err,
            "sigma -> 0 convergence broken at sigma={sigma}: err={err:.4} >= prev={prev_err:.4}"
        );
        prev_err = err;
    }
    assert!(
        prev_err / det_val.abs().max(1.0) < 2e-3,
        "at sigma=0.001 StepUp GLWB must match deterministic limit within 0.2%: err={prev_err:.4}, det={det_val:.4}"
    );

    // 3. Analytical no-arbitrage bounds for Finite GMWB (ROP, 6% wd starting age 65).
    //    Upper bound: full guaranteed annuity stream as if AV = 0 from withdrawal start.
    let gmwb_rop = variants[0].1;
    let q_m = 1.0 - (1.0 - annual_q).powf(1.0 / 12.0);
    let mut full_stream_upper_bound = 0.0;
    let mut rem_pool = s0;
    for yr in 5..horizon_years {
        let m = yr * 12 + 1;
        if m as usize > months || rem_pool <= 1e-3 {
            break;
        }
        let pay = (s0 * gmwb_rop.wd_rate).min(rem_pool);
        rem_pool -= pay;
        let surv_bom = (1.0 - q_m).powi((m - 1) as i32);
        let df = (-r * f64::from(m) / 12.0).exp();
        full_stream_upper_bound += surv_bom * pay * df;
    }
    let det_gmwb_floor =
        eval_kernel_scenarios(&gmwb_rop_spec, &gmwb_rop_state, &det_ret, &det_disc, 2)[0];
    let (b_ret, b_disc) = generate_antithetic_bs_scenarios(1_000, months, r, 0.22, 2026_1304);
    let b_pvs = eval_kernel_scenarios(&gmwb_rop_spec, &gmwb_rop_state, &b_ret, &b_disc, 1_000);
    let (gmwb_mean, _) = antithetic_mean_and_se(&b_pvs);
    assert!(
        gmwb_mean > det_gmwb_floor && gmwb_mean < full_stream_upper_bound,
        "stochastic Finite GMWB ({gmwb_mean:.2}) must lie strictly inside analytical bounds ({det_gmwb_floor:.2}, {full_stream_upper_bound:.2})"
    );

    // 4. Monte Carlo O(1/sqrt(N)) convergence for StepUp Lifetime GLWB across N = 250, 1000, 4000.
    let (c_ret, c_disc) = generate_antithetic_bs_scenarios(4_000, months, r, 0.22, 2026_1305);
    let c_pvs = eval_kernel_scenarios(&glwb_su_spec, &glwb_su_state, &c_ret, &c_disc, 4_000);
    let (mean_250, se_250) = antithetic_mean_and_se(&c_pvs[..250]);
    let (mean_1000, se_1000) = antithetic_mean_and_se(&c_pvs[..1_000]);
    let (mean_4000, se_4000) = antithetic_mean_and_se(&c_pvs[..4_000]);
    assert!(
        se_4000 < se_1000 && se_1000 < se_250,
        "MC standard error must decrease with N: se250={se_250:.2}, se1000={se_1000:.2}, se4000={se_4000:.2}"
    );
    assert!(
        se_4000 < 0.35 * se_250,
        "16x more paths must reduce SE near 4x (got se4000={se_4000:.2} vs se250={se_250:.2})"
    );
    assert!(
        (mean_1000 - mean_4000).abs() <= 3.5 * se_1000
            && (mean_250 - mean_4000).abs() <= 3.5 * se_250,
        "smaller-N means must lie within 3.5 SE of N=4000 estimate: m250={mean_250:.2}, m1000={mean_1000:.2}, m4000={mean_4000:.2}"
    );
}

// ============================================================================
// 2. Clean-Room 19-Archetype VA Dominance + Optional External VAMC Harness
// ============================================================================
//
// Zero third-party non-commercial datasets or FMV tables are committed to this
// repository. The always-on CI test below runs on clean-room synthetic
// risk-neutral GBM paths; the optional `#[ignore]` harness reads a user-
// supplied external CSV (`VAMC_REFERENCE_FMV_CSV`) at runtime only.

mod va_19_archetype_and_external_vamc {
    use super::*;

    const ALL_19_VAMC: [&str; 19] = [
        "VAMC_DBRP",
        "VAMC_DBRU",
        "VAMC_DBSU",
        "VAMC_WBRP",
        "VAMC_WBRU",
        "VAMC_WBSU",
        "VAMC_DBWB",
        "VAMC_ABRP",
        "VAMC_ABRU",
        "VAMC_ABSU",
        "VAMC_DBAB",
        "VAMC_MBRP",
        "VAMC_MBRU",
        "VAMC_MBSU",
        "VAMC_DBMB",
        "VAMC_IBRP",
        "VAMC_IBRU",
        "VAMC_IBSU",
        "VAMC_DBIB",
    ];

    fn load_vamc_specs() -> HashMap<String, DeferredAnnuitySpec> {
        let cfg = common::va_test_product_mappings();
        let mut specs = HashMap::new();
        for &code in &ALL_19_VAMC {
            let section = cfg
                .products
                .get(code)
                .unwrap_or_else(|| panic!("missing product {code} in product_mappings.toml"));
            let tmpl = VaProductTemplate::from_section(code, section)
                .unwrap_or_else(|e| panic!("{code} template failed: {e}"))
                .unwrap_or_else(|| panic!("{code} is not a VA template"));
            let spec = tmpl.spec_for(55);
            spec.validate()
                .unwrap_or_else(|e| panic!("{code} invalid: {e}"));
            specs.insert(code.to_string(), spec);
        }
        specs
    }

    fn vamc_allocation() -> HashMap<AssetClass, f64> {
        HashMap::from([
            (AssetClass::Equity, 0.50),
            (AssetClass::InternationalEquity, 0.20),
            (AssetClass::FixedIncome, 0.20),
            (AssetClass::MoneyMarket, 0.10),
        ])
    }

    /// Generate clean-room multi-asset risk-neutral GBM paths using textbook
    /// volatility parameters (equity vol 16.0%, international equity 18.0%,
    /// fixed income 5.0%, money market 0.5%, risk-free rate 2.5%).
    fn vamc_rn_scenarios(
        num_scenarios: usize,
        months: usize,
        seed: u64,
    ) -> (Vec<[f64; 8]>, Vec<f64>) {
        let dt: f64 = 1.0 / 12.0;
        let r: f64 = 0.025;
        // AssetClass indices: 0=Equity, 1=FixedIncome, 2=Balanced, 3=InternationalEquity,
        // 4=RealEstate, 5=MoneyMarket, 6=Alternatives
        let vols: [f64; 7] = [0.16, 0.05, 0.10, 0.18, 0.16, 0.005, 0.15];
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let mut rn_returns = vec![[0.0_f64; 8]; num_scenarios * months];
        let disc_stride = months + 1;
        let mut rn_disc = vec![0.0_f64; num_scenarios * disc_stride];

        let half = num_scenarios / 2;
        for pair in 0..half {
            let s_pos = 2 * pair;
            let s_neg = s_pos + 1;
            for m in 0..months {
                // Common market factor + idiosyncratic shock for realistic correlation.
                let z_mkt: f64 = StandardNormal.sample(&mut rng);
                for c in 0..7 {
                    let z_id: f64 = StandardNormal.sample(&mut rng);
                    let rho = if c == 0 {
                        1.0
                    } else if c == 3 {
                        0.75
                    } else if c == 1 {
                        -0.20
                    } else {
                        0.10
                    };
                    let z = rho * z_mkt + (1.0 - rho * rho).sqrt() * z_id;
                    let sig = vols[c];
                    let drift = (r - 0.5 * sig * sig) * dt;
                    let step = sig * dt.sqrt();
                    rn_returns[s_pos * months + m][c] = (drift + step * z).exp() - 1.0;
                    rn_returns[s_neg * months + m][c] = (drift - step * z).exp() - 1.0;
                }
            }
            for t in 0..=months {
                let df = (-r * t as f64 * dt).exp();
                rn_disc[s_pos * disc_stride + t] = df;
                rn_disc[s_neg * disc_stride + t] = df;
            }
        }
        (rn_returns, rn_disc)
    }

    fn build_vamc_state(
        spec: &DeferredAnnuitySpec,
        alloc: &HashMap<AssetClass, f64>,
        s0: f64,
        maturity_month: Option<u32>,
    ) -> DeferredAnnuityState {
        DeferredAnnuityState {
            account_value: s0,
            gmdb_base: if spec.gmdb.is_some() { s0 } else { 0.0 },
            initial_gmdb_base: if spec.gmdb.is_some() { s0 } else { 0.0 },
            gwb: if spec.glwb.is_some() { s0 } else { 0.0 },
            initial_gwb_base: if spec.glwb.is_some() { s0 } else { 0.0 },
            gmwb_balance: if spec.glwb.as_ref().is_some_and(|g| g.finite_balance) {
                s0
            } else {
                0.0
            },
            gmab_base: if spec.gmab.is_some() { s0 } else { 0.0 },
            initial_gmab_base: if spec.gmab.is_some() { s0 } else { 0.0 },
            gmmb_base: if spec.gmmb.is_some() { s0 } else { 0.0 },
            initial_gmmb_base: if spec.gmmb.is_some() { s0 } else { 0.0 },
            gmib_base: if spec.gmib.is_some() { s0 } else { 0.0 },
            initial_gmib_base: if spec.gmib.is_some() { s0 } else { 0.0 },
            maturity_month,
            credit: initial_credit_state(spec, alloc, s0),
            ..Default::default()
        }
    }

    /// Always-on clean-room MIT 19-archetype VA risk-neutral benchmark check:
    /// verifies positive finite guarantee PVs, strict economic / no-arbitrage
    /// dominance across every rider family (`RU > RP`, `SU > RP`, combo > single),
    /// and exact `DeferredAnnuityFamily` ↔ `run_va_nested_cpu_f64` agreement
    /// across all 19 shipped `VAMC_*` products.
    #[test]
    fn vamc_19_product_risk_neutral_no_arbitrage_and_family_dominance() {
        let specs = load_vamc_specs();
        let alloc = vamc_allocation();
        let mort = escalating_mortality_set();
        let horizon_years = 15_u32;
        let months = (horizon_years * 12) as usize;
        let mort_row = mortality_row(&mort, 55, horizon_years as usize + 5);
        let num_scenarios = 1_000;
        let (rn_returns, rn_disc) = vamc_rn_scenarios(num_scenarios, months, 2017_0501);
        let s0 = 100_000.0;
        let r = 0.025;

        let mut claim_pvs: HashMap<&str, f64> = HashMap::new();
        for &code in &ALL_19_VAMC {
            let spec = &specs[code];
            let mat_m = if spec.gmab.is_some()
                || spec.gmmb.is_some()
                || spec.gmib.is_some()
                || spec.glwb.as_ref().is_some_and(|g| g.finite_balance)
            {
                Some(120_u32)
            } else {
                None
            };
            let state = build_vamc_state(spec, &alloc, s0, mat_m);

            let (pol, open) = pack_va_policy(&VaPackInputs {
                spec,
                state: &state,
                allocation: &alloc,
                clock: PolicyClock::at_issue(55, Some(2025)),
                inforce: 1.0,
                single_premium: 0.0,
                withdrawal_utilization: 0.0,
                horizon_months: months as u32,
                mort_cell_idx: 0,
                lapse_cell_idx: 0,
                annuitization_mortality: Some(&mort),
                annuitization_underwriting: None,
                valuation_discount_rate: r,
            })
            .unwrap_or_else(|e| panic!("pack_va_policy failed for {code}: {e}"));

            let cfg = VaNestedConfig {
                switch_points: vec![0],
                outer_months: 0,
                max_inner_months: months as u32,
                mort_stride: mort_row.len() as u32,
                lapse_stride: 0,
                metric: VaValuationMetric::GuaranteeClaimsPv,
            };
            let res = run_va_nested_cpu_f64(
                &[pol],
                &[open],
                &[],
                &rn_returns,
                &rn_disc,
                num_scenarios,
                &mort_row,
                &[],
                &cfg,
            );
            let mean = res.switch_points[0].mean;
            assert!(
                mean.is_finite() && mean > 0.0,
                "{code}: expected positive finite guarantee PV, got {mean}"
            );

            // Spot-check path 0 against DeferredAnnuityFamily on every single product.
            let (fam_p0, _) = run_family_path_pv(
                spec,
                state,
                &alloc,
                &rn_returns[0..months],
                &rn_disc[0..=months],
                &mort,
                r,
            );
            let kern_p0 = res.switch_points[0].scenario_pvs[0];
            assert!(
                (fam_p0 - kern_p0).abs() <= 1e-8 * fam_p0.abs().max(1.0),
                "{code} path-0 DeferredAnnuityFamily vs kernel mismatch: {fam_p0:.6} vs {kern_p0:.6}"
            );

            // Also verify step_va_month_f64 returns finite flows on path 0.
            let mut st_check = open;
            let out0 = step_va_month_f64(&mut st_check, &pol, &rn_returns[0], mort_row[0], 0.0);
            assert!(
                out0.guarantee_claims.is_finite()
                    && out0.rider_fees.is_finite()
                    && out0.total_fees.is_finite(),
                "{code}: non-finite month-1 outcome"
            );

            claim_pvs.insert(code, mean);
        }

        // Strict economic / no-arbitrage dominance relations across VAMC rider families:
        // Roll-up (5%) and Annual Step-Up strictly dominate Return-of-Premium on guarantee claims
        // for benefit-floor riders (GMDB, GMAB, GMMB, GMIB). Note: for finite-balance GMWB
        // (`VAMC_WBRU`/`WBSU`), a higher withdrawal base accelerates withdrawals out of positive
        // AV against the same finite `gmwb_balance` cap, so finite GMWB claim ordering depends on
        // horizon/draw pace rather than monotone strike dominance.
        let dominance_pairs = [
            ("VAMC_DBRU", "VAMC_DBRP"),
            ("VAMC_DBSU", "VAMC_DBRP"),
            ("VAMC_ABRU", "VAMC_ABRP"),
            ("VAMC_ABSU", "VAMC_ABRP"),
            ("VAMC_MBRU", "VAMC_MBRP"),
            ("VAMC_MBSU", "VAMC_MBRP"),
            ("VAMC_IBRU", "VAMC_IBRP"),
            ("VAMC_IBSU", "VAMC_IBRP"),
            // Combo (GMDB + Living Benefit) dominates standalone Living Benefit:
            ("VAMC_DBWB", "VAMC_WBRP"),
            ("VAMC_DBAB", "VAMC_ABRP"),
            ("VAMC_DBMB", "VAMC_MBRP"),
            ("VAMC_DBIB", "VAMC_IBRP"),
        ];
        for (higher, lower) in dominance_pairs {
            assert!(
                claim_pvs[higher] > claim_pvs[lower],
                "No-arbitrage dominance violated: {higher} ({:.2}) <= {lower} ({:.2})",
                claim_pvs[higher],
                claim_pvs[lower]
            );
        }
    }

    /// Optional external Gan & Valdez (2017) / CRAN `vamc` published-table
    /// parity harness.
    ///
    /// To run against an externally obtained reference CSV (not redistributed
    /// in this repo due to CC BY-NC-ND 4.0 / GPL-2 licensing), set:
    /// `VAMC_REFERENCE_FMV_CSV=/path/to/vamc_product_fmv.csv`
    /// with columns: `product_code,reference_fmv,mc_se,max_rel_tol`.
    #[test]
    #[ignore = "requires externally obtained VAMC_REFERENCE_FMV_CSV (Gan & Valdez 2017, CC BY-NC-ND 4.0 / GPL-2)"]
    fn vamc_external_published_fmv_csv_parity() {
        let csv_path = std::env::var("VAMC_REFERENCE_FMV_CSV").expect(
            "set VAMC_REFERENCE_FMV_CSV to run external Gan & Valdez (2017) FMV comparison",
        );
        let mut rdr = csv::Reader::from_path(&csv_path)
            .unwrap_or_else(|e| panic!("failed to open {csv_path}: {e}"));

        let specs = load_vamc_specs();
        let alloc = vamc_allocation();
        let mort = escalating_mortality_set();
        let horizon_years = 30_u32;
        let months = (horizon_years * 12) as usize;
        let mort_row = mortality_row(&mort, 55, horizon_years as usize + 5);
        let num_scenarios = 2_000;
        let (rn_returns, rn_disc) = vamc_rn_scenarios(num_scenarios, months, 2017_0502);

        let mut checked = 0_usize;
        for row in rdr.records() {
            let rec = row.expect("valid CSV record");
            let code = rec.get(0).expect("product_code").trim();
            let ref_fmv: f64 = rec
                .get(1)
                .expect("reference_fmv")
                .trim()
                .parse()
                .expect("f64");
            let ref_se: f64 = rec.get(2).expect("mc_se").trim().parse().expect("f64");
            let max_rel_tol: f64 = rec
                .get(3)
                .expect("max_rel_tol")
                .trim()
                .parse()
                .expect("f64");

            let spec = specs
                .get(code)
                .unwrap_or_else(|| panic!("unknown VAMC product_code '{code}' in {csv_path}"));
            let s0 = 100_000.0;
            let state = build_vamc_state(spec, &alloc, s0, Some(120));
            let (pol, open) = pack_va_policy(&VaPackInputs {
                spec,
                state: &state,
                allocation: &alloc,
                clock: PolicyClock::at_issue(55, Some(2025)),
                inforce: 1.0,
                single_premium: 0.0,
                withdrawal_utilization: 0.0,
                horizon_months: months as u32,
                mort_cell_idx: 0,
                lapse_cell_idx: 0,
                annuitization_mortality: Some(&mort),
                annuitization_underwriting: None,
                valuation_discount_rate: 0.025,
            })
            .expect("pack_va_policy succeeds");
            let cfg = VaNestedConfig {
                switch_points: vec![0],
                outer_months: 0,
                max_inner_months: months as u32,
                mort_stride: mort_row.len() as u32,
                lapse_stride: 0,
                metric: VaValuationMetric::NetGuaranteeCostPv,
            };
            let res = run_va_nested_cpu_f64(
                &[pol],
                &[open],
                &[],
                &rn_returns,
                &rn_disc,
                num_scenarios,
                &mort_row,
                &[],
                &cfg,
            );
            let (rips_fmv, rips_se) = antithetic_mean_and_se(&res.switch_points[0].scenario_pvs);
            let combined_se = (rips_se * rips_se + ref_se * ref_se).sqrt();
            let tol = (3.5 * combined_se).max(max_rel_tol * ref_fmv.abs());
            assert!(
                (rips_fmv - ref_fmv).abs() <= tol,
                "{code}: RIPS FMV={rips_fmv:.2} (SE={rips_se:.2}) vs external ref={ref_fmv:.2} \
                 (SE={ref_se:.2}, tol={tol:.2})"
            );
            checked += 1;
        }
        assert!(
            checked > 0,
            "external VAMC CSV {csv_path} contained zero rows"
        );
    }
}
