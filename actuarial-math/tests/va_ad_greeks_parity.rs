//! Ground-truth and central-FD parity test suite for CPU forward-mode AD VA
//! Greeks (`spec/pathwise-ad-greeks` T-204, NFR-401, NFR-402).

mod common;

use std::collections::HashMap;
use std::mem::size_of;

use actuarial_math::ad::Dual;
use actuarial_math::annuity::{
    BenefitBaseGrowth, Crediting, DeferredAnnuitySpec, FeeBasis, FeeFrequency, GlwbSpec,
    GmibSettlement, GmibSpec, GmmbSpec, RebalancingCadence, SeparateAccountOption,
    VaProductTemplate,
};
use actuarial_math::gpu::va_nested::{
    monthly_decrement, monthly_equivalent, pack_va_policy, run_va_nested_cpu_f64,
};
use actuarial_math::gpu::{
    DeltaSeedMode, FeeSensitivityTarget, RateRhoMode, VaGbmVolMetadata, VaGpuPolicy,
    VaGreeksConfig, VaGreeksPolicyMeta, VaGreeksPolicyMetaF64, VaGreeksRunConfig, VaNestedConfig,
    VaPackInputs, VaPathStateF64, VaPolicyF64, VaSensitivity, VaValuationMetric, VegaVolTarget,
    compute_va_vega_return_tangents, pack_va_policy_greeks_meta, run_va_nested_greeks_cpu_f64,
    summarize_switch_point_greeks,
};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::PolicyClock;
use actuarial_math::policy_month::deferred_annuity::{
    CreditState, DeferredAnnuityState, life_annuity_factor, life_annuity_factor_and_derivative,
    life_annuity_factor_and_derivatives,
};
use actuarial_math::scenario::AssetClass;

const ALL_19_VA_RIDER_PRODUCTS: [&str; 19] = [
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

fn build_mortality_set() -> MortalityAssumptionSet {
    let mut rates = Vec::with_capacity(101 * 60);
    for age in 20..=120_usize {
        let q = (0.002 + 0.0008 * (age - 20) as f64).min(0.40);
        rates.extend(std::iter::repeat_n(q, 60));
    }
    let table = MortalityTable::new(rates, 20, 120, 60, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn build_annual_mort(mort: &MortalityAssumptionSet, issue_age: u32, years: usize) -> Vec<f64> {
    (1..=years)
        .map(|yr| {
            actuarial_math::mortality::get_effective_mortality_rate(
                mort,
                None,
                issue_age,
                yr as u32,
                Some(2025 + yr as u32 - 1),
            )
            .unwrap_or(0.0)
        })
        .collect()
}

fn scale_mort_monthly(annual: &[f64], mult: f64) -> Vec<f64> {
    annual
        .iter()
        .map(|&q| monthly_decrement((q * mult).clamp(0.0, 1.0)))
        .collect()
}

fn funded_state(spec: &DeferredAnnuitySpec, av: f64) -> DeferredAnnuityState {
    let maturity_month = spec
        .gmab
        .as_ref()
        .map(|g| g.default_term_years * 12)
        .or_else(|| spec.gmmb.as_ref().map(|g| g.default_term_years * 12))
        .or_else(|| spec.gmib.as_ref().map(|g| g.default_term_years * 12));
    let has = |b: bool| if b { av } else { 0.0 };
    DeferredAnnuityState {
        account_value: av,
        gmdb_base: has(spec.gmdb.is_some()),
        free_wd_base: av,
        free_wd_remaining: av * spec.free_withdrawal_pct,
        gwb: has(spec.glwb.is_some()),
        gmwb_balance: has(spec.glwb.as_ref().is_some_and(|g| g.finite_balance)),
        initial_gmdb_base: has(spec.gmdb.is_some()),
        initial_gwb_base: has(spec.glwb.is_some()),
        gmab_base: has(spec.gmab.is_some()),
        gmmb_base: has(spec.gmmb.is_some()),
        gmib_base: has(spec.gmib.is_some()),
        initial_gmab_base: has(spec.gmab.is_some()),
        initial_gmmb_base: has(spec.gmmb.is_some()),
        initial_gmib_base: has(spec.gmib.is_some()),
        maturity_month,
        credit: CreditState::default(),
        ..Default::default()
    }
}

fn build_gbm_scenarios(
    num_scen: usize,
    months: usize,
    base_rf: f64,
    sigma_eq: f64,
    r_shift: f64,
) -> (Vec<[f64; 8]>, Vec<f64>, Vec<f64>) {
    let dt = 1.0_f64 / 12.0;
    let sqrt_dt = dt.sqrt();
    let mut rn_returns = Vec::with_capacity(num_scen * months);
    let mut rn_disc = Vec::with_capacity(num_scen * (months + 1));
    let mut rn_rf = Vec::with_capacity(num_scen * months);
    for n in 0..num_scen {
        let mut cum = 1.0_f64;
        rn_disc.push(cum);
        let bias = -0.35 + 0.14 * (n as f64 / (num_scen.max(2) - 1) as f64);
        for t in 0..months {
            let rf = (base_rf + 0.004 * ((n + t) as f64 * 0.07).sin() + r_shift).clamp(-0.5, 1.0);
            let z = ((n as f64 * 1.73 + t as f64 * 0.61).sin()
                + 0.5 * (n as f64 * 0.37 - t as f64 * 1.13).cos())
                + bias;
            let gbm =
                |sig: f64, zz: f64| ((rf - 0.5 * sig * sig) * dt + sig * sqrt_dt * zz).exp() - 1.0;
            let eq = gbm(sigma_eq, z);
            let rf_m = monthly_equivalent(rf);
            rn_returns.push([
                eq,
                rf_m,
                0.6 * eq + 0.4 * rf_m,
                gbm(0.22, 0.85 * z + 0.1),
                gbm(0.18, 0.70 * z - 0.05),
                rf_m,
                gbm(0.15, 0.55 * z + 0.03),
                0.0,
            ]);
            rn_rf.push(rf);
            cum *= (-rf * dt).exp();
            rn_disc.push(cum);
        }
    }
    (rn_returns, rn_disc, rn_rf)
}

fn shift_disc_only(base: &[f64], num_scen: usize, months: usize, r_shift: f64) -> Vec<f64> {
    let stride = months + 1;
    (0..num_scen)
        .flat_map(|n| {
            (0..stride).map(move |t| base[n * stride + t] * (-r_shift * t as f64 / 12.0).exp())
        })
        .collect()
}

fn norm_cdf(x: f64) -> f64 {
    0.5 * erfc_exact(-x / std::f64::consts::SQRT_2)
}

fn erfc_exact(x: f64) -> f64 {
    if x < 0.0 {
        return 2.0 - erfc_exact(-x);
    }
    if x < 3.5 {
        let (mut term, mut sum, x2) = (x, x, x * x);
        for n in 1..100 {
            term *= -x2 / n as f64;
            let add = term / (2 * n + 1) as f64;
            sum += add;
            if add.abs() <= 1e-17 * sum.abs() {
                break;
            }
        }
        (1.0 - sum * (2.0 / std::f64::consts::PI.sqrt())).max(0.0)
    } else {
        let (mut b, mut c) = (x * x + 0.5, 1e30_f64);
        let (mut d, mut h) = (1.0 / b, 1.0 / b);
        for i in 1..100 {
            let an = -(i as f64) * (i as f64 - 0.5);
            b += 2.0;
            d = (an * d + b).abs().max(1e-30).copysign(an * d + b);
            c = (b + an / c).abs().max(1e-30).copysign(b + an / c);
            d = 1.0 / d;
            let del = d * c;
            h *= del;
            if (del - 1.0).abs() < 1e-16 {
                break;
            }
        }
        ((-x * x).exp() / std::f64::consts::PI.sqrt()) * x * h
    }
}

fn gauss_legendre(n: usize) -> (Vec<f64>, Vec<f64>) {
    let (mut nodes, mut weights) = (vec![0.0; n], vec![0.0; n]);
    for i in 0..n.div_ceil(2) {
        let mut x = (std::f64::consts::PI * (i as f64 + 0.75) / (n as f64 + 0.5)).cos();
        let mut dp = 0.0;
        for _ in 0..20 {
            let (mut p0, mut p1) = (1.0, x);
            for k in 2..=n {
                let kf = k as f64;
                let pk = ((2.0 * kf - 1.0) * x * p1 - (kf - 1.0) * p0) / kf;
                (p0, p1) = (p1, pk);
            }
            dp = n as f64 * (x * p1 - p0) / (x * x - 1.0);
            let dx = p1 / dp;
            x -= dx;
            if dx.abs() < 1e-16 {
                break;
            }
        }
        let w = 2.0 / ((1.0 - x * x) * dp * dp);
        (nodes[i], nodes[n - 1 - i]) = (-x, x);
        (weights[i], weights[n - 1 - i]) = (w, w);
    }
    (nodes, weights)
}

fn bs_put(s0: f64, k: f64, r: f64, sigma: f64, t: f64) -> (f64, f64, f64) {
    let d1 = ((s0 / k).ln() + (r + 0.5 * sigma * sigma) * t) / (sigma * t.sqrt());
    let d2 = d1 - sigma * t.sqrt();
    let disc = (-r * t).exp();
    (
        k * disc * norm_cdf(-d2) - s0 * norm_cdf(-d1),
        norm_cdf(d1) - 1.0,
        -k * t * disc * norm_cdf(-d2),
    )
}

fn build_put_va(s0: f64, k: f64, t_months: u32) -> (VaPolicyF64, VaPathStateF64) {
    let spec = DeferredAnnuitySpec {
        product_code: "BS_PUT_GMMB".into(),
        issue_age: 50,
        crediting: Crediting::SeparateAccount {
            options: vec![SeparateAccountOption {
                class: AssetClass::Equity,
                gross_return_annual: 0.0,
                expense_annual: 0.0,
            }],
            rebalancing: RebalancingCadence::Monthly,
        },
        me_rate: 0.0,
        admin_rate: 0.0,
        surrender_charge: vec![0.0; 8],
        free_withdrawal_pct: 0.0,
        gmdb: None,
        glwb: None,
        gmab: None,
        gmmb: Some(GmmbSpec {
            fee_rate: 0.0,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: t_months / 12,
        }),
        gmib: None,
        floor: None,
    };
    let alloc = HashMap::from([(AssetClass::Equity, 1.0)]);
    let state = DeferredAnnuityState {
        account_value: s0,
        gmmb_base: k,
        initial_gmmb_base: k,
        maturity_month: Some(t_months + 1),
        ..Default::default()
    };
    pack_va_policy(&VaPackInputs {
        spec: &spec,
        state: &state,
        allocation: &alloc,
        clock: PolicyClock {
            policy_month: 2,
            attained_age_months: 601,
            issue_year: Some(2025),
        },
        inforce: 1.0,
        single_premium: 0.0,
        withdrawal_utilization: 0.0,
        horizon_months: t_months,
        mort_cell_idx: 0,
        lapse_cell_idx: 0,
        annuitization_mortality: None,
        annuitization_underwriting: None,
        valuation_discount_rate: 0.04,
    })
    .unwrap()
}

fn assert_close(label: &str, got: f64, expected: f64, rel_tol: f64, abs_floor: f64) {
    let diff = (got - expected).abs();
    let bound = rel_tol * expected.abs().max(got.abs()) + abs_floor;
    assert!(
        diff <= bound,
        "{label}: AD={got:.8} vs FD={expected:.8} (diff={diff:.3e}, bound={bound:.3e})"
    );
}

fn bump_opening_delta(open: &VaPathStateF64, mode: DeltaSeedMode, h: f64) -> VaPathStateF64 {
    let mut out = *open;
    let mut bump = 0.0;
    for c in 0..7 {
        let d = h * mode.class_weight(c) * open.sa[c];
        out.sa[c] += d;
        bump += d;
    }
    out.account_value += bump;
    out
}

fn bump_policy_fee(p: VaPolicyF64, delta: f64, target: FeeSensitivityTarget) -> VaPolicyF64 {
    let mut q = p;
    let gmdb_el = ((p.cfg0[0] >> 16) & 1) != 0;
    let lb_k = (p.cfg0[0] >> 12) & 0xF;
    if matches!(
        target,
        FeeSensitivityTarget::AllFees | FeeSensitivityTarget::ContractMeAdmin
    ) {
        q.me_plus_admin_monthly += delta / 12.0;
    }
    if matches!(
        target,
        FeeSensitivityTarget::AllFees | FeeSensitivityTarget::RiderFees
    ) {
        if gmdb_el && p.gmdb_fee_rate > 0.0 {
            q.gmdb_fee_rate += delta;
        }
        if lb_k != 0 && p.lb_fee_rate > 0.0 {
            q.lb_fee_rate += delta;
        }
    }
    q
}

#[test]
fn struct_layouts_and_gmib_annuity_derivative_match_contract() {
    assert_eq!(size_of::<VaGpuPolicy>(), 176);
    assert_eq!(size_of::<VaGreeksPolicyMeta>(), 32);

    let mort = build_mortality_set();
    let r = 0.035;
    let a_primal = life_annuity_factor(Some(&mort), None, 55, 16, Some(2040), r).unwrap();
    let (a_both, da_dr) =
        life_annuity_factor_and_derivative(Some(&mort), None, 55, 16, Some(2040), r).unwrap();
    let (a_all, da_dr_all, da_dmort) =
        life_annuity_factor_and_derivatives(Some(&mort), None, 55, 16, Some(2040), r).unwrap();
    assert_eq!(a_primal.to_bits(), a_both.to_bits());
    assert_eq!(a_primal.to_bits(), a_all.to_bits());
    assert_eq!(da_dr.to_bits(), da_dr_all.to_bits());

    let fd = |h: f64| {
        let u = life_annuity_factor(Some(&mort), None, 55, 16, Some(2040), r + h).unwrap();
        let d = life_annuity_factor(Some(&mort), None, 55, 16, Some(2040), r - h).unwrap();
        (u - d) / (2.0 * h)
    };
    let richardson = (4.0 * fd(1e-5) - fd(2e-5)) / 3.0;
    assert_close("GMIB da_x/dr", da_dr, richardson, 1e-12, 1e-12);

    let fd_m = |h: f64| {
        let mu = mort.with_overall_factor(1.0 + h);
        let md = mort.with_overall_factor(1.0 - h);
        let u = life_annuity_factor(Some(&mu), None, 55, 16, Some(2040), r).unwrap();
        let d = life_annuity_factor(Some(&md), None, 55, 16, Some(2040), r).unwrap();
        (u - d) / (2.0 * h)
    };
    let richardson_m = (4.0 * fd_m(1e-4) - fd_m(2e-4)) / 3.0;
    assert_close("GMIB da_x/dmort", da_dmort, richardson_m, 1e-10, 1e-10);
}

#[test]
fn validation_refuses_missing_delta_mode_and_external_gbm_drift() {
    let (pol, open) = build_put_va(100_000.0, 100_000.0, 12);
    let meta =
        VaGreeksPolicyMetaF64::from_opening(&pol, &open, DeltaSeedMode::TotalAccountValue, 0.0);
    let (rn_ret, rn_disc, rn_rf) = build_gbm_scenarios(2, 12, 0.04, 0.20, 0.0);
    let nested = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: 12,
        mort_stride: 0,
        lapse_stride: 0,
        metric: VaValuationMetric::GuaranteeClaimsPv,
    };
    let run = |cfg: &VaGreeksRunConfig, rf: Option<&[f64]>| {
        run_va_nested_greeks_cpu_f64(
            &[pol],
            &[open],
            &[meta],
            &[],
            &rn_ret,
            &rn_disc,
            rf,
            2,
            &[],
            &[],
            cfg,
        )
    };

    let err = run(
        &VaGreeksRunConfig {
            nested: nested.clone(),
            delta_mode: None,
            rate_rho_mode: RateRhoMode::DiscountOnly,
            fee_target: FeeSensitivityTarget::AllFees,
            compute_mortality: false,
            extra_sensitivities: Vec::new(),
            is_risk_neutral_gbm: false,
            gbm_vol_meta: None,
        },
        None,
    )
    .unwrap_err();
    assert!(err.contains("delta_mode"), "{err}");

    let err = run(
        &VaGreeksRunConfig {
            nested: nested.clone(),
            delta_mode: Some(DeltaSeedMode::EquityOnly),
            rate_rho_mode: RateRhoMode::RiskNeutralGbmDrift,
            fee_target: FeeSensitivityTarget::AllFees,
            compute_mortality: false,
            extra_sensitivities: Vec::new(),
            is_risk_neutral_gbm: false,
            gbm_vol_meta: None,
        },
        Some(&rn_rf),
    )
    .unwrap_err();
    assert!(err.contains("RiskNeutralGbmDrift"), "{err}");

    let err = run(
        &VaGreeksRunConfig {
            nested,
            delta_mode: Some(DeltaSeedMode::EquityOnly),
            rate_rho_mode: RateRhoMode::RiskNeutralGbmDrift,
            fee_target: FeeSensitivityTarget::AllFees,
            compute_mortality: false,
            extra_sensitivities: Vec::new(),
            is_risk_neutral_gbm: true,
            gbm_vol_meta: None,
        },
        None,
    )
    .unwrap_err();
    assert!(err.contains("rn_rf"), "{err}");
}

#[test]
fn rf_clamp_zeroes_rate_tangent_and_cte_detects_boundary_ties() {
    let (pol, open) = build_put_va(100_000.0, 120_000.0, 12);
    let meta =
        VaGreeksPolicyMetaF64::from_opening(&pol, &open, DeltaSeedMode::TotalAccountValue, 0.0);
    let rn_disc: Vec<f64> = (0..=12).map(|t| (-(t as f64) / 12.0).exp()).collect();
    let res = run_va_nested_greeks_cpu_f64(
        &[pol],
        &[open],
        &[meta],
        &[],
        &[[0.0; 8]; 12],
        &rn_disc,
        Some(&[1.0; 12]),
        1,
        &[],
        &[],
        &VaGreeksRunConfig {
            nested: VaNestedConfig {
                switch_points: vec![0],
                outer_months: 0,
                max_inner_months: 12,
                mort_stride: 0,
                lapse_stride: 0,
                metric: VaValuationMetric::GuaranteeClaimsPv,
            },
            delta_mode: Some(DeltaSeedMode::TotalAccountValue),
            rate_rho_mode: RateRhoMode::RiskNeutralGbmDrift,
            fee_target: FeeSensitivityTarget::AllFees,
            compute_mortality: false,
            extra_sensitivities: Vec::new(),
            is_risk_neutral_gbm: true,
            gbm_vol_meta: None,
        },
    )
    .unwrap();
    assert_eq!(res.switch_points[0].rho_mean, 0.0);

    let tied: Vec<Dual<f64, 3>> = (0..10)
        .map(|i| Dual {
            val: if i == 6 || i == 7 {
                50.0
            } else {
                i as f64 * 10.0
            },
            d: [-0.2, -100.0, 10.0],
        })
        .collect();
    let s_tied = summarize_switch_point_greeks(0, 100.0, &tied, false);
    assert!(s_tied.boundary_tie_cte70 && !s_tied.boundary_tie_cte95);

    let strict: Vec<Dual<f64, 3>> = (0..10)
        .map(|i| Dual {
            val: i as f64 * 10.0,
            d: [-0.2, -100.0, 10.0],
        })
        .collect();
    let s_strict = summarize_switch_point_greeks(0, 100.0, &strict, false);
    assert!(!s_strict.boundary_tie_cte70 && !s_strict.boundary_tie_cte95);
}

#[test]
fn quadrature_black_scholes_put_delta_and_rho_match_closed_form_to_1e_10() {
    let (s0, r, sigma, t_months) = (100_000.0, 0.04, 0.22, 60_u32);
    let (t_years, dt) = (f64::from(t_months) / 12.0, 1.0_f64 / 12.0);
    let (gl_x, gl_w) = gauss_legendre(64);
    let inv_sqrt_2pi = 1.0 / (2.0 * std::f64::consts::PI).sqrt();

    for strike in [85_000.0, 100_000.0, 118_000.0] {
        let (bs_p, bs_d, bs_r) = bs_put(s0, strike, r, sigma, t_years);
        let z_star =
            ((strike / s0).ln() - (r - 0.5 * sigma * sigma) * t_years) / (sigma * t_years.sqrt());
        let mut z_nodes = Vec::with_capacity(128);
        let mut weights = Vec::with_capacity(128);
        for (lo, hi) in [(z_star - 12.0, z_star), (z_star, z_star + 12.0)] {
            let (mid, half) = (0.5 * (lo + hi), 0.5 * (hi - lo));
            for (&x, &w) in gl_x.iter().zip(&gl_w) {
                let z = mid + half * x;
                z_nodes.push(z);
                weights.push(half * w * inv_sqrt_2pi * (-0.5 * z * z).exp());
            }
        }

        let m = t_months as usize;
        let (mut rn_ret, mut rn_disc, mut rn_rf) = (
            Vec::with_capacity(128 * m),
            Vec::with_capacity(128 * (m + 1)),
            Vec::with_capacity(128 * m),
        );
        let rf_m = monthly_equivalent(r);
        for &z in &z_nodes {
            let mut cum = 1.0;
            rn_disc.push(cum);
            let g_m = ((r - 0.5 * sigma * sigma) * dt + sigma * t_years.sqrt() * z / m as f64)
                .exp()
                - 1.0;
            let mut row = [rf_m; 8];
            row[0] = g_m;
            row[7] = 0.0;
            for _ in 0..m {
                rn_ret.push(row);
                rn_rf.push(r);
                cum *= (-r * dt).exp();
                rn_disc.push(cum);
            }
        }

        let (pol, open) = build_put_va(s0, strike, t_months);
        let meta =
            VaGreeksPolicyMetaF64::from_opening(&pol, &open, DeltaSeedMode::TotalAccountValue, 0.0);
        let sp = &run_va_nested_greeks_cpu_f64(
            &[pol],
            &[open],
            &[meta],
            &[],
            &rn_ret,
            &rn_disc,
            Some(&rn_rf),
            128,
            &[],
            &[],
            &VaGreeksRunConfig {
                nested: VaNestedConfig {
                    switch_points: vec![0],
                    outer_months: 0,
                    max_inner_months: t_months,
                    mort_stride: 0,
                    lapse_stride: 0,
                    metric: VaValuationMetric::GuaranteeClaimsPv,
                },
                delta_mode: Some(DeltaSeedMode::TotalAccountValue),
                rate_rho_mode: RateRhoMode::RiskNeutralGbmDrift,
                fee_target: FeeSensitivityTarget::AllFees,
                compute_mortality: false,
                extra_sensitivities: Vec::new(),
                is_risk_neutral_gbm: true,
                gbm_vol_meta: None,
            },
        )
        .unwrap()
        .switch_points[0];

        assert!(sp.scenario_pvs[64..].iter().all(|&v| v == 0.0));
        assert!(sp.scenario_deltas[64..].iter().all(|&v| v == 0.0));
        assert!(sp.scenario_rhos[64..].iter().all(|&v| v == 0.0));

        let dot = |v: &[f64]| weights.iter().zip(v).map(|(w, x)| w * x).sum::<f64>();
        assert_close(
            &format!("K={strike} BS price"),
            dot(&sp.scenario_pvs),
            bs_p,
            1e-10,
            1e-10,
        );
        assert_close(
            &format!("K={strike} BS Delta"),
            dot(&sp.scenario_deltas),
            bs_d,
            1e-10,
            1e-10,
        );
        assert_close(
            &format!("K={strike} BS Rho"),
            dot(&sp.scenario_rhos),
            bs_r,
            1e-10,
            1e-10,
        );
    }
}

#[test]
fn stochastic_crn_monte_carlo_black_scholes_matches_fd_and_3sigma_closed_form() {
    let (s0, strike, r, sigma, t_months) = (100_000.0, 100_000.0, 0.04, 0.20, 36_u32);
    let (t_years, dt, num_pairs, m) = (3.0, 1.0_f64 / 12.0, 1_000_usize, 36_usize);
    let (sqrt_dt, num_scen) = (dt.sqrt(), num_pairs * 2);

    let mut seed = 0x517C_C1B7_2722_0A95_u64;
    let mut u01 = || -> f64 {
        seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = (seed ^ (seed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (((z ^ (z >> 31)) >> 11) as f64 + 0.5) / ((1_u64 << 53) as f64)
    };
    let mut z_draws = Vec::with_capacity(num_scen * m);
    for _ in 0..num_pairs {
        let mut path = Vec::with_capacity(m);
        for _ in 0..(m / 2) {
            let (rad, th) = (
                (-2.0 * u01().ln()).sqrt(),
                2.0 * std::f64::consts::PI * u01(),
            );
            path.push(rad * th.cos());
            path.push(rad * th.sin());
        }
        z_draws.extend_from_slice(&path);
        z_draws.extend(path.iter().map(|z| -*z));
    }

    let build_crn = |r_val: f64| {
        let (mut ret, mut disc, mut rf) = (
            Vec::with_capacity(num_scen * m),
            Vec::with_capacity(num_scen * (m + 1)),
            Vec::with_capacity(num_scen * m),
        );
        let rf_m = monthly_equivalent(r_val);
        for n in 0..num_scen {
            let mut cum = 1.0;
            disc.push(cum);
            for t in 0..m {
                let g = ((r_val - 0.5 * sigma * sigma) * dt + sigma * sqrt_dt * z_draws[n * m + t])
                    .exp()
                    - 1.0;
                let mut row = [rf_m; 8];
                row[0] = g;
                row[7] = 0.0;
                ret.push(row);
                rf.push(r_val);
                cum *= (-r_val * dt).exp();
                disc.push(cum);
            }
        }
        (ret, disc, rf)
    };

    let (rn_ret, rn_disc, rn_rf) = build_crn(r);
    let (pol, open) = build_put_va(s0, strike, t_months);
    let meta =
        VaGreeksPolicyMetaF64::from_opening(&pol, &open, DeltaSeedMode::TotalAccountValue, 0.0);
    let nested = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: t_months,
        mort_stride: 0,
        lapse_stride: 0,
        metric: VaValuationMetric::GuaranteeClaimsPv,
    };
    let sp = &run_va_nested_greeks_cpu_f64(
        &[pol],
        &[open],
        &[meta],
        &[],
        &rn_ret,
        &rn_disc,
        Some(&rn_rf),
        num_scen,
        &[],
        &[],
        &VaGreeksRunConfig {
            nested: nested.clone(),
            delta_mode: Some(DeltaSeedMode::TotalAccountValue),
            rate_rho_mode: RateRhoMode::RiskNeutralGbmDrift,
            fee_target: FeeSensitivityTarget::AllFees,
            compute_mortality: false,
            extra_sensitivities: Vec::new(),
            is_risk_neutral_gbm: true,
            gbm_vol_meta: None,
        },
    )
    .unwrap()
    .switch_points[0];

    let (h_s, h_r) = (1e-5, 1e-6);
    let eval = |o: VaPathStateF64, ret: &[[f64; 8]], disc: &[f64]| {
        run_va_nested_cpu_f64(&[pol], &[o], &[], ret, disc, num_scen, &[], &[], &nested)
            .switch_points[0]
            .scenario_pvs
            .clone()
    };
    let pv_su = eval(
        bump_opening_delta(&open, DeltaSeedMode::TotalAccountValue, h_s),
        &rn_ret,
        &rn_disc,
    );
    let pv_sd = eval(
        bump_opening_delta(&open, DeltaSeedMode::TotalAccountValue, -h_s),
        &rn_ret,
        &rn_disc,
    );
    let (ret_ru, disc_ru, _) = build_crn(r + h_r);
    let (ret_rd, disc_rd, _) = build_crn(r - h_r);
    let (pv_ru, pv_rd) = (eval(open, &ret_ru, &disc_ru), eval(open, &ret_rd, &disc_rd));

    let mut checked = 0_usize;
    for n in 0..num_scen {
        let itm = sp.scenario_pvs[n] > 0.0;
        if (pv_su[n] > 0.0) == itm
            && (pv_sd[n] > 0.0) == itm
            && (pv_ru[n] > 0.0) == itm
            && (pv_rd[n] > 0.0) == itm
        {
            assert_close(
                &format!("CRN path {n} Delta"),
                sp.scenario_deltas[n],
                (pv_su[n] - pv_sd[n]) / (2.0 * h_s * s0),
                1e-7,
                1e-7,
            );
            assert_close(
                &format!("CRN path {n} Rho"),
                sp.scenario_rhos[n],
                (pv_ru[n] - pv_rd[n]) / (2.0 * h_r),
                1e-7,
                1e-7,
            );
            checked += 1;
        }
    }
    assert!(checked > num_scen - 5);

    let (_, bs_d, bs_r) = bs_put(s0, strike, r, sigma, t_years);
    let pair_stats = |v: &[f64]| -> (f64, f64) {
        let p: Vec<f64> = (0..num_pairs)
            .map(|i| 0.5 * (v[2 * i] + v[2 * i + 1]))
            .collect();
        let mean = p.iter().sum::<f64>() / p.len() as f64;
        let var = p.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (p.len() - 1) as f64;
        (mean, (var / p.len() as f64).sqrt())
    };
    let ((mc_d, se_d), (mc_r, se_r)) = (
        pair_stats(&sp.scenario_deltas),
        pair_stats(&sp.scenario_rhos),
    );
    assert!((mc_d - bs_d).abs() <= 3.0 * se_d);
    assert!((mc_r - bs_r).abs() <= 3.0 * se_r);
}

#[test]
fn all_19_va_rider_products_and_all_rebalancing_cadences_match_primal_bit_for_bit() {
    let config = common::va_test_product_mappings();
    let mort = build_mortality_set();
    let (months, num_scen) = (120_usize, 6_usize);
    let (rn_ret, rn_disc, rn_rf) = build_gbm_scenarios(num_scen, months, 0.035, 0.20, 0.0);
    let rw_ret = rn_ret[..months].to_vec();
    let lapse = vec![monthly_decrement(0.03); 40];

    for code in ALL_19_VA_RIDER_PRODUCTS
        .iter()
        .copied()
        .chain(["VA_GROWTH", "VA_US_S"])
    {
        let tpl = VaProductTemplate::from_section(code, config.products.get(code).unwrap())
            .unwrap()
            .unwrap();
        let base_spec = tpl.spec_for(55);
        let mort_row = scale_mort_monthly(&build_annual_mort(&mort, base_spec.issue_age, 40), 1.0);
        let cadences = if code == "VAMC_DBWB" || code == "VA_GROWTH" {
            vec![
                RebalancingCadence::Monthly,
                RebalancingCadence::Quarterly,
                RebalancingCadence::Annual,
                RebalancingCadence::Never,
            ]
        } else {
            vec![RebalancingCadence::Quarterly]
        };

        for cadence in cadences {
            let mut spec = base_spec.clone();
            if let Crediting::SeparateAccount { rebalancing, .. } = &mut spec.crediting {
                *rebalancing = cadence;
            }
            let state = funded_state(&spec, 100_000.0);
            let inputs = VaPackInputs {
                spec: &spec,
                state: &state,
                allocation: &tpl.default_allocation,
                clock: PolicyClock {
                    policy_month: 2,
                    attained_age_months: spec.issue_age * 12 + 1,
                    issue_year: Some(2025),
                },
                inforce: 1.0,
                single_premium: 0.0,
                withdrawal_utilization: if code == "VA_GROWTH" { 0.5 } else { 0.0 },
                horizon_months: months as u32,
                mort_cell_idx: 0,
                lapse_cell_idx: 0,
                annuitization_mortality: Some(&mort),
                annuitization_underwriting: None,
                valuation_discount_rate: 0.035,
            };
            let (pol, open) = pack_va_policy(&inputs).unwrap();
            let meta =
                pack_va_policy_greeks_meta(&inputs, &pol, &open, DeltaSeedMode::TotalAccountValue)
                    .unwrap();

            for metric in [
                VaValuationMetric::GuaranteeClaimsPv,
                VaValuationMetric::NetGuaranteeCostPv,
                VaValuationMetric::Ag43Gpvad,
            ] {
                let nested = VaNestedConfig {
                    switch_points: vec![0, 12],
                    outer_months: 12,
                    max_inner_months: months as u32,
                    mort_stride: 40,
                    lapse_stride: 40,
                    metric,
                };
                let primal = run_va_nested_cpu_f64(
                    &[pol],
                    &[open],
                    &rw_ret,
                    &rn_ret,
                    &rn_disc,
                    num_scen,
                    &mort_row,
                    &lapse,
                    &nested,
                );
                let greeks = run_va_nested_greeks_cpu_f64(
                    &[pol],
                    &[open],
                    &[meta],
                    &rw_ret,
                    &rn_ret,
                    &rn_disc,
                    Some(&rn_rf),
                    num_scen,
                    &mort_row,
                    &lapse,
                    &VaGreeksRunConfig {
                        nested,
                        delta_mode: Some(DeltaSeedMode::TotalAccountValue),
                        rate_rho_mode: RateRhoMode::RiskNeutralGbmDrift,
                        fee_target: FeeSensitivityTarget::AllFees,
                        compute_mortality: true,
                        extra_sensitivities: Vec::new(),
                        is_risk_neutral_gbm: true,
                        gbm_vol_meta: None,
                    },
                )
                .unwrap();
                for (p_sp, g_sp) in primal.switch_points.iter().zip(&greeks.switch_points) {
                    for (&pv, &gv) in p_sp.scenario_pvs.iter().zip(&g_sp.scenario_pvs) {
                        assert_eq!(pv.to_bits(), gv.to_bits(), "{code}/{cadence:?}/{metric:?}");
                    }
                    assert_eq!(p_sp.mean.to_bits(), g_sp.primal_mean.to_bits());
                    assert_eq!(p_sp.cte70.to_bits(), g_sp.primal_cte70.to_bits());
                    assert_eq!(p_sp.cte95.to_bits(), g_sp.primal_cte95.to_bits());
                }
            }
        }
    }
}

#[test]
fn all_19_va_rider_products_plus_va_products_match_central_fd_across_all_greeks() {
    let config = common::va_test_product_mappings();
    let mort = build_mortality_set();
    let (months, num_scen, base_rf, sigma) = (180_usize, 8_usize, 0.035, 0.22);
    let (h_d, h_r, h_f, h_m) = (1e-5, 1e-5, 1e-6, 1e-5);
    let (rn_ret, rn_disc, rn_rf) = build_gbm_scenarios(num_scen, months, base_rf, sigma, 0.0);
    let (disc_do_u, disc_do_d) = (
        shift_disc_only(&rn_disc, num_scen, months, h_r),
        shift_disc_only(&rn_disc, num_scen, months, -h_r),
    );
    let (ret_gu, disc_gu, _) = build_gbm_scenarios(num_scen, months, base_rf, sigma, h_r);
    let (ret_gd, disc_gd, _) = build_gbm_scenarios(num_scen, months, base_rf, sigma, -h_r);
    let lapse = vec![monthly_decrement(0.03); 40];

    let mut cases: Vec<(String, DeferredAnnuitySpec, HashMap<AssetClass, f64>, f64)> =
        ALL_19_VA_RIDER_PRODUCTS
            .iter()
            .copied()
            .chain(["VA_GROWTH", "VA_US_S"])
            .map(|code| {
                let tpl = VaProductTemplate::from_section(code, config.products.get(code).unwrap())
                    .unwrap()
                    .unwrap();
                (
                    code.to_string(),
                    tpl.spec_for(58),
                    tpl.default_allocation,
                    if code == "VA_GROWTH" { 0.4 } else { 0.0 },
                )
            })
            .collect();

    // Add GMIB LifeAnnuityStream and LifetimeGlwb
    {
        let tpl = VaProductTemplate::from_section("VAMC_IBRU", &config.products["VAMC_IBRU"])
            .unwrap()
            .unwrap();
        let mut spec = tpl.spec_for(60);
        spec.gmib = Some(GmibSpec {
            fee_rate: 0.006,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::RollUp {
                rate: 0.05,
                cap_multiple: None,
                stop_age: None,
                stop_on_withdrawal: false,
            },
            default_term_years: 8,
            guaranteed_rate: 0.05,
            valuation_discount_rate: None,
            settlement: GmibSettlement::LifeAnnuityStream,
            election_rate: 1.0,
        });
        cases.push((
            "GMIB_LifeAnnuityStream".into(),
            spec,
            tpl.default_allocation,
            0.0,
        ));
    }
    {
        let tpl = VaProductTemplate::from_section("VA_GROWTH", &config.products["VA_GROWTH"])
            .unwrap()
            .unwrap();
        let mut spec = tpl.spec_for(65);
        spec.glwb = Some(GlwbSpec {
            fee_rate: 0.0095,
            fee_frequency: FeeFrequency::Quarterly,
            fee_basis: FeeBasis::BenefitBase,
            growth: BenefitBaseGrowth::GreaterOf {
                rollup_rate: 0.05,
                cap_multiple: Some(2.0),
                stop_age: Some(85),
                stop_on_withdrawal: true,
            },
            withdrawal_start_age: 65,
            gawa_grid: vec![(60, 0.045), (65, 0.05), (70, 0.055)],
            for_life_min_age: 65,
            finite_balance: false,
        });
        cases.push(("LifetimeGlwb".into(), spec, tpl.default_allocation, 0.0));
    }

    let nested = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: months as u32,
        mort_stride: 40,
        lapse_stride: 40,
        metric: VaValuationMetric::NetGuaranteeCostPv,
    };
    let primal_mean =
        |p: VaPolicyF64, o: VaPathStateF64, ret: &[[f64; 8]], disc: &[f64], m: &[f64]| {
            run_va_nested_cpu_f64(&[p], &[o], &[], ret, disc, num_scen, m, &lapse, &nested)
                .switch_points[0]
                .mean
        };

    for (label, spec, alloc, util) in &cases {
        let mort_a = build_annual_mort(&mort, spec.issue_age, 40);
        let (mort_0, mort_u, mort_d) = (
            scale_mort_monthly(&mort_a, 1.0),
            scale_mort_monthly(&mort_a, 1.0 + h_m),
            scale_mort_monthly(&mort_a, 1.0 - h_m),
        );
        let state = funded_state(spec, 100_000.0);
        let mort_set_u = mort.with_overall_factor(1.0 + h_m);
        let mort_set_d = mort.with_overall_factor(1.0 - h_m);
        let p_in = VaPackInputs {
            spec,
            state: &state,
            allocation: alloc,
            clock: PolicyClock {
                policy_month: 2,
                attained_age_months: spec.issue_age * 12 + 1,
                issue_year: Some(2025),
            },
            inforce: 1.0,
            single_premium: 0.0,
            withdrawal_utilization: *util,
            horizon_months: months as u32,
            mort_cell_idx: 0,
            lapse_cell_idx: 0,
            annuitization_mortality: Some(&mort),
            annuitization_underwriting: None,
            valuation_discount_rate: base_rf,
        };
        let (pol, open) = pack_va_policy(&p_in).unwrap();
        let (pol_ru, _) = pack_va_policy(&VaPackInputs {
            valuation_discount_rate: base_rf + h_r,
            ..p_in
        })
        .unwrap();
        let (pol_rd, _) = pack_va_policy(&VaPackInputs {
            valuation_discount_rate: base_rf - h_r,
            ..p_in
        })
        .unwrap();
        let (pol_mu, _) = pack_va_policy(&VaPackInputs {
            annuitization_mortality: Some(&mort_set_u),
            ..p_in
        })
        .unwrap();
        let (pol_md, _) = pack_va_policy(&VaPackInputs {
            annuitization_mortality: Some(&mort_set_d),
            ..p_in
        })
        .unwrap();

        // 1. DiscountOnly + TotalAccountValue + AllFees + Mortality
        let meta_tot =
            pack_va_policy_greeks_meta(&p_in, &pol, &open, DeltaSeedMode::TotalAccountValue)
                .unwrap();
        let sp_do = &run_va_nested_greeks_cpu_f64(
            &[pol],
            &[open],
            &[meta_tot],
            &[],
            &rn_ret,
            &rn_disc,
            None,
            num_scen,
            &mort_0,
            &lapse,
            &VaGreeksRunConfig {
                nested: nested.clone(),
                delta_mode: Some(DeltaSeedMode::TotalAccountValue),
                rate_rho_mode: RateRhoMode::DiscountOnly,
                fee_target: FeeSensitivityTarget::AllFees,
                compute_mortality: true,
                extra_sensitivities: Vec::new(),
                is_risk_neutral_gbm: false,
                gbm_vol_meta: None,
            },
        )
        .unwrap()
        .switch_points[0];

        let fd_dt = (primal_mean(
            pol,
            bump_opening_delta(&open, DeltaSeedMode::TotalAccountValue, h_d),
            &rn_ret,
            &rn_disc,
            &mort_0,
        ) - primal_mean(
            pol,
            bump_opening_delta(&open, DeltaSeedMode::TotalAccountValue, -h_d),
            &rn_ret,
            &rn_disc,
            &mort_0,
        )) / (2.0 * h_d * sp_do.delta_basis);
        assert_close(
            &format!("{label} Delta(TotalAV)"),
            sp_do.delta_mean,
            fd_dt,
            1e-4,
            1e-6,
        );

        let fd_rho_do = (primal_mean(pol_ru, open, &rn_ret, &disc_do_u, &mort_0)
            - primal_mean(pol_rd, open, &rn_ret, &disc_do_d, &mort_0))
            / (2.0 * h_r);
        assert_close(
            &format!("{label} Rho(DiscountOnly)"),
            sp_do.rho_mean,
            fd_rho_do,
            1e-4,
            1e-3,
        );

        let fd_fee = (primal_mean(
            bump_policy_fee(pol, h_f, FeeSensitivityTarget::AllFees),
            open,
            &rn_ret,
            &rn_disc,
            &mort_0,
        ) - primal_mean(
            bump_policy_fee(pol, -h_f, FeeSensitivityTarget::AllFees),
            open,
            &rn_ret,
            &rn_disc,
            &mort_0,
        )) / (2.0 * h_f);
        assert_close(
            &format!("{label} Fee(AllFees)"),
            sp_do.fee_mean,
            fd_fee,
            1e-4,
            1e-2,
        );

        let fd_mort = (primal_mean(pol_mu, open, &rn_ret, &rn_disc, &mort_u)
            - primal_mean(pol_md, open, &rn_ret, &rn_disc, &mort_d))
            / (2.0 * h_m);
        assert_close(
            &format!("{label} Mortality"),
            sp_do.mortality_mean.unwrap(),
            fd_mort,
            1e-4,
            1e-3,
        );

        // 2. RiskNeutralGbmDrift + EquityOnly + RiderFees
        let meta_eq =
            pack_va_policy_greeks_meta(&p_in, &pol, &open, DeltaSeedMode::EquityOnly).unwrap();
        let sp_gbm = &run_va_nested_greeks_cpu_f64(
            &[pol],
            &[open],
            &[meta_eq],
            &[],
            &rn_ret,
            &rn_disc,
            Some(&rn_rf),
            num_scen,
            &mort_0,
            &lapse,
            &VaGreeksRunConfig {
                nested: nested.clone(),
                delta_mode: Some(DeltaSeedMode::EquityOnly),
                rate_rho_mode: RateRhoMode::RiskNeutralGbmDrift,
                fee_target: FeeSensitivityTarget::RiderFees,
                compute_mortality: false,
                extra_sensitivities: Vec::new(),
                is_risk_neutral_gbm: true,
                gbm_vol_meta: None,
            },
        )
        .unwrap()
        .switch_points[0];

        let fd_de = if sp_gbm.delta_basis > 0.0 {
            (primal_mean(
                pol,
                bump_opening_delta(&open, DeltaSeedMode::EquityOnly, h_d),
                &rn_ret,
                &rn_disc,
                &mort_0,
            ) - primal_mean(
                pol,
                bump_opening_delta(&open, DeltaSeedMode::EquityOnly, -h_d),
                &rn_ret,
                &rn_disc,
                &mort_0,
            )) / (2.0 * h_d * sp_gbm.delta_basis)
        } else {
            0.0
        };
        assert_close(
            &format!("{label} Delta(EquityOnly)"),
            sp_gbm.delta_mean,
            fd_de,
            1e-4,
            1e-6,
        );

        let fd_rho_g = (primal_mean(pol_ru, open, &ret_gu, &disc_gu, &mort_0)
            - primal_mean(pol_rd, open, &ret_gd, &disc_gd, &mort_0))
            / (2.0 * h_r);
        assert_close(
            &format!("{label} Rho(GBM)"),
            sp_gbm.rho_mean,
            fd_rho_g,
            1e-4,
            1e-3,
        );

        let fd_rfee = (primal_mean(
            bump_policy_fee(pol, h_f, FeeSensitivityTarget::RiderFees),
            open,
            &rn_ret,
            &rn_disc,
            &mort_0,
        ) - primal_mean(
            bump_policy_fee(pol, -h_f, FeeSensitivityTarget::RiderFees),
            open,
            &rn_ret,
            &rn_disc,
            &mort_0,
        )) / (2.0 * h_f);
        assert_close(
            &format!("{label} Fee(RiderFees)"),
            sp_gbm.fee_mean,
            fd_rfee,
            1e-4,
            1e-2,
        );
    }

    // 3. ContractMeAdmin specifically under Ag43Gpvad CTE70 on VA_GROWTH
    let tpl = VaProductTemplate::from_section("VA_GROWTH", &config.products["VA_GROWTH"])
        .unwrap()
        .unwrap();
    let spec = tpl.spec_for(60);
    let mort_0 = scale_mort_monthly(&build_annual_mort(&mort, 60, 40), 1.0);
    let state = funded_state(&spec, 100_000.0);
    let p_in = VaPackInputs {
        spec: &spec,
        state: &state,
        allocation: &tpl.default_allocation,
        clock: PolicyClock {
            policy_month: 2,
            attained_age_months: 721,
            issue_year: Some(2025),
        },
        inforce: 1.0,
        single_premium: 0.0,
        withdrawal_utilization: 0.3,
        horizon_months: months as u32,
        mort_cell_idx: 0,
        lapse_cell_idx: 0,
        annuitization_mortality: Some(&mort),
        annuitization_underwriting: None,
        valuation_discount_rate: base_rf,
    };
    let (pol, open) = pack_va_policy(&p_in).unwrap();
    let meta =
        pack_va_policy_greeks_meta(&p_in, &pol, &open, DeltaSeedMode::TotalAccountValue).unwrap();
    let gpvad_cfg = VaNestedConfig {
        metric: VaValuationMetric::Ag43Gpvad,
        ..nested
    };
    let sp_me = &run_va_nested_greeks_cpu_f64(
        &[pol],
        &[open],
        &[meta],
        &[],
        &rn_ret,
        &rn_disc,
        None,
        num_scen,
        &mort_0,
        &lapse,
        &VaGreeksRunConfig {
            nested: gpvad_cfg.clone(),
            delta_mode: Some(DeltaSeedMode::TotalAccountValue),
            rate_rho_mode: RateRhoMode::DiscountOnly,
            fee_target: FeeSensitivityTarget::ContractMeAdmin,
            compute_mortality: false,
            extra_sensitivities: Vec::new(),
            is_risk_neutral_gbm: false,
            gbm_vol_meta: None,
        },
    )
    .unwrap()
    .switch_points[0];
    let cte70 = |p: VaPolicyF64| {
        run_va_nested_cpu_f64(
            &[p],
            &[open],
            &[],
            &rn_ret,
            &rn_disc,
            num_scen,
            &mort_0,
            &lapse,
            &gpvad_cfg,
        )
        .switch_points[0]
            .cte70
    };
    let fd_me = (cte70(bump_policy_fee(
        pol,
        h_f,
        FeeSensitivityTarget::ContractMeAdmin,
    )) - cte70(bump_policy_fee(
        pol,
        -h_f,
        FeeSensitivityTarget::ContractMeAdmin,
    ))) / (2.0 * h_f);
    assert_close(
        "VA_GROWTH Ag43Gpvad Fee(ContractMeAdmin) CTE70",
        sp_me.fee_cte70,
        fd_me,
        1e-4,
        1e-2,
    );
}

#[test]
fn multi_policy_block_with_heterogeneous_av_inforce_and_ag43_gpvad_matches_fd() {
    let config = common::va_test_product_mappings();
    let mort = build_mortality_set();
    let (months, num_scen, base_rf, h_d, h_r) = (120_usize, 10_usize, 0.035, 1e-5, 1e-5);
    let (rn_ret, rn_disc, _) = build_gbm_scenarios(num_scen, months, base_rf, 0.22, 0.0);
    let mort_0 = scale_mort_monthly(&build_annual_mort(&mort, 58, 40), 1.0);
    let lapse = vec![monthly_decrement(0.025); 40];

    let (mut pols, mut opens, mut metas, mut pols_ru, mut pols_rd) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (code, av, inforce) in [
        ("VAMC_DBWB", 80_000.0, 1.0),
        ("VAMC_MBRU", 250_000.0, 0.72),
        ("VAMC_IBSU", 140_000.0, 0.85),
        ("VAMC_ABRU", 60_000.0, 0.50),
    ] {
        let tpl = VaProductTemplate::from_section(code, &config.products[code])
            .unwrap()
            .unwrap();
        let spec = tpl.spec_for(58);
        let state = funded_state(&spec, av);
        let mk = |r: f64| VaPackInputs {
            spec: &spec,
            state: &state,
            allocation: &tpl.default_allocation,
            clock: PolicyClock {
                policy_month: 2,
                attained_age_months: 697,
                issue_year: Some(2025),
            },
            inforce,
            single_premium: 0.0,
            withdrawal_utilization: 0.0,
            horizon_months: months as u32,
            mort_cell_idx: 0,
            lapse_cell_idx: 0,
            annuitization_mortality: Some(&mort),
            annuitization_underwriting: None,
            valuation_discount_rate: r,
        };
        let p_in = mk(base_rf);
        let (pol, open) = pack_va_policy(&p_in).unwrap();
        metas.push(
            pack_va_policy_greeks_meta(&p_in, &pol, &open, DeltaSeedMode::EquityOnly).unwrap(),
        );
        pols.push(pol);
        opens.push(open);
        pols_ru.push(pack_va_policy(&mk(base_rf + h_r)).unwrap().0);
        pols_rd.push(pack_va_policy(&mk(base_rf - h_r)).unwrap().0);
    }

    let nested = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: months as u32,
        mort_stride: 40,
        lapse_stride: 40,
        metric: VaValuationMetric::Ag43Gpvad,
    };
    let sp = &run_va_nested_greeks_cpu_f64(
        &pols,
        &opens,
        &metas,
        &[],
        &rn_ret,
        &rn_disc,
        None,
        num_scen,
        &mort_0,
        &lapse,
        &VaGreeksRunConfig {
            nested: nested.clone(),
            delta_mode: Some(DeltaSeedMode::EquityOnly),
            rate_rho_mode: RateRhoMode::DiscountOnly,
            fee_target: FeeSensitivityTarget::AllFees,
            compute_mortality: false,
            extra_sensitivities: Vec::new(),
            is_risk_neutral_gbm: false,
            gbm_vol_meta: None,
        },
    )
    .unwrap()
    .switch_points[0];

    let opens_u: Vec<_> = opens
        .iter()
        .map(|o| bump_opening_delta(o, DeltaSeedMode::EquityOnly, h_d))
        .collect();
    let opens_d: Vec<_> = opens
        .iter()
        .map(|o| bump_opening_delta(o, DeltaSeedMode::EquityOnly, -h_d))
        .collect();
    let ru = run_va_nested_cpu_f64(
        &pols,
        &opens_u,
        &[],
        &rn_ret,
        &rn_disc,
        num_scen,
        &mort_0,
        &lapse,
        &nested,
    );
    let rd = run_va_nested_cpu_f64(
        &pols,
        &opens_d,
        &[],
        &rn_ret,
        &rn_disc,
        num_scen,
        &mort_0,
        &lapse,
        &nested,
    );
    assert_close(
        "Block Ag43Gpvad Delta CTE70",
        sp.delta_cte70,
        (ru.switch_points[0].cte70 - rd.switch_points[0].cte70) / (2.0 * h_d * sp.delta_basis),
        1e-4,
        1e-6,
    );
    assert_close(
        "Block Ag43Gpvad Delta CTE95",
        sp.delta_cte95,
        (ru.switch_points[0].cte95 - rd.switch_points[0].cte95) / (2.0 * h_d * sp.delta_basis),
        1e-4,
        1e-6,
    );
    assert_close(
        "Block Ag43Gpvad Dollar Delta CTE70",
        sp.dollar_delta_cte70(),
        (ru.switch_points[0].cte70 - rd.switch_points[0].cte70) / (2.0 * h_d),
        1e-4,
        1e-2,
    );

    let disc_u = shift_disc_only(&rn_disc, num_scen, months, h_r);
    let disc_d = shift_disc_only(&rn_disc, num_scen, months, -h_r);
    let r_ru = run_va_nested_cpu_f64(
        &pols_ru,
        &opens,
        &[],
        &rn_ret,
        &disc_u,
        num_scen,
        &mort_0,
        &lapse,
        &nested,
    );
    let r_rd = run_va_nested_cpu_f64(
        &pols_rd,
        &opens,
        &[],
        &rn_ret,
        &disc_d,
        num_scen,
        &mort_0,
        &lapse,
        &nested,
    );
    assert_close(
        "Block Ag43Gpvad Rho CTE70",
        sp.rho_cte70,
        (r_ru.switch_points[0].cte70 - r_rd.switch_points[0].cte70) / (2.0 * h_r),
        1e-4,
        1e-2,
    );
    assert_close(
        "Block Ag43Gpvad Rho CTE95",
        sp.rho_cte95,
        (r_ru.switch_points[0].cte95 - r_rd.switch_points[0].cte95) / (2.0 * h_r),
        1e-4,
        1e-2,
    );
}

#[cfg(feature = "gpu")]
#[test]
fn gpu_f32_vs_cpu_f64_va_greeks_parity_across_all_19_va_rider_products() {
    use actuarial_math::gpu::{
        GPU_VA_GREEKS_ABS_FLOOR, GPU_VA_GREEKS_CTE70_REL_TOL, GPU_VA_GREEKS_CTE95_REL_TOL,
        GPU_VA_GREEKS_DELTA_ABS_FLOOR, GPU_VA_GREEKS_PER_SCENARIO_REL_TOL, VaGreeksPolicyGroup,
        run_va_nested_greeks_gpu_grouped, upload_va_scenario_buffer_gpu,
    };

    let config = common::va_test_product_mappings();
    let mort = build_mortality_set();
    let (months, num_scen, base_rf, sigma) = (180_usize, 16_usize, 0.035, 0.22);
    let (rn_ret, rn_disc, rn_rf) = build_gbm_scenarios(num_scen, months, base_rf, sigma, 0.0);
    let lapse = vec![monthly_decrement(0.03); 40];
    let Some(cached_buf) =
        upload_va_scenario_buffer_gpu(&rn_ret, &rn_disc, num_scen, months as u32)
    else {
        eprintln!("No GPU adapter available; skipping GPU vs CPU VA Greeks parity check");
        return;
    };

    let mut worst_scen_rel = 0.0_f64;
    let mut worst_cte70_rel = 0.0_f64;
    let mut worst_cte95_rel = 0.0_f64;

    for code in ALL_19_VA_RIDER_PRODUCTS
        .iter()
        .copied()
        .chain(["VA_GROWTH", "VA_US_S"])
    {
        let tpl = VaProductTemplate::from_section(code, &config.products[code])
            .unwrap()
            .unwrap();
        let spec = tpl.spec_for(58);
        let mort_0 = scale_mort_monthly(&build_annual_mort(&mort, spec.issue_age, 40), 1.0);
        let state = funded_state(&spec, 100_000.0);
        let p_in = VaPackInputs {
            spec: &spec,
            state: &state,
            allocation: &tpl.default_allocation,
            clock: PolicyClock {
                policy_month: 2,
                attained_age_months: spec.issue_age * 12 + 1,
                issue_year: Some(2025),
            },
            inforce: 1.0,
            single_premium: 0.0,
            withdrawal_utilization: if code == "VA_GROWTH" { 0.4 } else { 0.0 },
            horizon_months: months as u32,
            mort_cell_idx: 0,
            lapse_cell_idx: 0,
            annuitization_mortality: Some(&mort),
            annuitization_underwriting: None,
            valuation_discount_rate: base_rf,
        };
        let (pol, open) = pack_va_policy(&p_in).unwrap();

        for (metric, delta_mode, rho_mode, rf_opt, is_gbm) in [
            (
                VaValuationMetric::NetGuaranteeCostPv,
                DeltaSeedMode::TotalAccountValue,
                RateRhoMode::DiscountOnly,
                None,
                false,
            ),
            (
                VaValuationMetric::Ag43Gpvad,
                DeltaSeedMode::EquityOnly,
                RateRhoMode::RiskNeutralGbmDrift,
                Some(rn_rf.as_slice()),
                true,
            ),
        ] {
            let meta = pack_va_policy_greeks_meta(&p_in, &pol, &open, delta_mode).unwrap();
            let cfg = VaGreeksRunConfig {
                nested: VaNestedConfig {
                    switch_points: vec![0],
                    outer_months: 0,
                    max_inner_months: months as u32,
                    mort_stride: 40,
                    lapse_stride: 40,
                    metric,
                },
                delta_mode: Some(delta_mode),
                rate_rho_mode: rho_mode,
                fee_target: FeeSensitivityTarget::AllFees,
                compute_mortality: false,
                extra_sensitivities: Vec::new(),
                is_risk_neutral_gbm: is_gbm,
                gbm_vol_meta: None,
            };
            let gpu_res = run_va_nested_greeks_gpu_grouped(
                &[VaGreeksPolicyGroup {
                    policies: &[pol],
                    openings: &[open],
                    policy_meta: &[meta],
                }],
                Some(&cached_buf),
                &[],
                &rn_ret,
                &rn_disc,
                rf_opt,
                num_scen,
                &mort_0,
                &lapse,
                &cfg,
                false,
            )
            .unwrap();
            assert!(gpu_res[0].used_gpu);
            let cpu_res = run_va_nested_greeks_cpu_f64(
                &[pol],
                &[open],
                &[meta],
                &[],
                &rn_ret,
                &rn_disc,
                rf_opt,
                num_scen,
                &mort_0,
                &lapse,
                &cfg,
            )
            .unwrap();
            let gs = &gpu_res[0].switch_points[0];
            let cs = &cpu_res.switch_points[0];

            let check = |tag: &str, g: f64, c: f64, rel_tol: f64, tracker: &mut f64| {
                let is_delta = tag.ends_with(".delta");
                let abs_floor = if is_delta {
                    GPU_VA_GREEKS_DELTA_ABS_FLOOR
                } else {
                    // Higham cancellation floor: relative to gross contract AV scale ($100K)
                    // so cancelling `claims - rider_fees` sums never impose a sub-cent bound.
                    GPU_VA_GREEKS_ABS_FLOOR
                };
                let diff = (g - c).abs();
                let scale = c.abs().max(g.abs());
                if scale > 10.0 * abs_floor {
                    *tracker = tracker.max(diff / scale);
                }
                let bound = rel_tol * scale + abs_floor;
                assert!(
                    diff <= bound,
                    "{code}/{metric:?}/{rho_mode:?} {tag}: GPU={g:.6} vs CPU={c:.6} (diff={diff:.3e} > bound={bound:.3e})"
                );
            };
            for n in 0..num_scen {
                check(
                    &format!("scen[{n}].pv"),
                    gs.scenario_pvs[n],
                    cs.scenario_pvs[n],
                    GPU_VA_GREEKS_PER_SCENARIO_REL_TOL,
                    &mut worst_scen_rel,
                );
                check(
                    &format!("scen[{n}].delta"),
                    gs.scenario_deltas[n],
                    cs.scenario_deltas[n],
                    GPU_VA_GREEKS_PER_SCENARIO_REL_TOL,
                    &mut worst_scen_rel,
                );
                check(
                    &format!("scen[{n}].rho"),
                    gs.scenario_rhos[n],
                    cs.scenario_rhos[n],
                    GPU_VA_GREEKS_PER_SCENARIO_REL_TOL,
                    &mut worst_scen_rel,
                );
                check(
                    &format!("scen[{n}].fee"),
                    gs.scenario_fees[n],
                    cs.scenario_fees[n],
                    GPU_VA_GREEKS_PER_SCENARIO_REL_TOL,
                    &mut worst_scen_rel,
                );
            }
            for (tag, g, c) in [
                ("mean.pv", gs.primal_mean, cs.primal_mean),
                ("mean.delta", gs.delta_mean, cs.delta_mean),
                ("mean.rho", gs.rho_mean, cs.rho_mean),
                ("mean.fee", gs.fee_mean, cs.fee_mean),
                ("cte70.pv", gs.primal_cte70, cs.primal_cte70),
                ("cte70.delta", gs.delta_cte70, cs.delta_cte70),
                ("cte70.rho", gs.rho_cte70, cs.rho_cte70),
                ("cte70.fee", gs.fee_cte70, cs.fee_cte70),
            ] {
                check(tag, g, c, GPU_VA_GREEKS_CTE70_REL_TOL, &mut worst_cte70_rel);
            }
            for (tag, g, c) in [
                ("cte95.pv", gs.primal_cte95, cs.primal_cte95),
                ("cte95.delta", gs.delta_cte95, cs.delta_cte95),
                ("cte95.rho", gs.rho_cte95, cs.rho_cte95),
                ("cte95.fee", gs.fee_cte95, cs.fee_cte95),
            ] {
                check(tag, g, c, GPU_VA_GREEKS_CTE95_REL_TOL, &mut worst_cte95_rel);
            }
        }
    }
    println!(
        "GPU f32 vs CPU f64 worst relative errors (21 VA products): scen={worst_scen_rel:.3e}, cte70={worst_cte70_rel:.3e}, cte95={worst_cte95_rel:.3e}"
    );
}

/// NFR-405 hardware throughput benchmark: 38,000 VA contracts × 100 scenarios ×
/// 360 months on local GPU, verifying single-pass AD Greeks overhead is ≤ 2.2×
/// primal-only execution.
#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires local GPU hardware; run with --release --features gpu -- --ignored --nocapture"]
fn benchmark_38k_va_greeks_gpu_vs_primal() {
    use actuarial_math::gpu::{
        VaGreeksPolicyGroup, VaPolicyGroup, run_va_nested_gpu_grouped,
        run_va_nested_greeks_gpu_grouped, upload_va_scenario_buffer_gpu,
    };
    use std::time::Instant;

    let config = common::va_test_product_mappings();
    let mort = build_mortality_set();
    let (months, num_scen, per_template) = (360_usize, 100_usize, 2_000_usize);
    let (rn_ret, rn_disc, rn_rf) = build_gbm_scenarios(num_scen, months, 0.035, 0.20, 0.0);
    let lapse = vec![monthly_decrement(0.03); 40];
    let cached_buf = upload_va_scenario_buffer_gpu(&rn_ret, &rn_disc, num_scen, months as u32)
        .expect("GPU adapter required for NFR-405 benchmark");

    let mut policies = Vec::with_capacity(ALL_19_VA_RIDER_PRODUCTS.len() * per_template);
    let mut openings = Vec::with_capacity(policies.capacity());
    let mut metas = Vec::with_capacity(policies.capacity());
    let mut mort_table = Vec::with_capacity(ALL_19_VA_RIDER_PRODUCTS.len() * 40);

    for (idx, code) in ALL_19_VA_RIDER_PRODUCTS.iter().copied().enumerate() {
        let tpl = VaProductTemplate::from_section(code, config.products.get(code).unwrap())
            .unwrap()
            .unwrap();
        let spec = tpl.spec_for(55);
        let mort_row = scale_mort_monthly(&build_annual_mort(&mort, spec.issue_age, 40), 1.0);
        mort_table.extend_from_slice(&mort_row);
        let state = funded_state(&spec, 100_000.0);
        let inputs = VaPackInputs {
            spec: &spec,
            state: &state,
            allocation: &tpl.default_allocation,
            clock: PolicyClock {
                policy_month: 2,
                attained_age_months: spec.issue_age * 12 + 1,
                issue_year: Some(2025),
            },
            inforce: 1.0,
            single_premium: 0.0,
            withdrawal_utilization: 0.0,
            horizon_months: months as u32,
            mort_cell_idx: idx as u16,
            lapse_cell_idx: 0,
            annuitization_mortality: Some(&mort),
            annuitization_underwriting: None,
            valuation_discount_rate: 0.035,
        };
        let (pol, open) = pack_va_policy(&inputs).unwrap();
        let meta =
            pack_va_policy_greeks_meta(&inputs, &pol, &open, DeltaSeedMode::EquityOnly).unwrap();
        policies.extend(std::iter::repeat_n(pol, per_template));
        openings.extend(std::iter::repeat_n(open, per_template));
        metas.extend(std::iter::repeat_n(meta, per_template));
    }
    assert_eq!(policies.len(), 38_000);

    let nested = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: months as u32,
        mort_stride: 40,
        lapse_stride: 40,
        metric: VaValuationMetric::Ag43Gpvad,
    };
    let greeks_cfg = VaGreeksRunConfig {
        nested: nested.clone(),
        delta_mode: Some(DeltaSeedMode::EquityOnly),
        rate_rho_mode: RateRhoMode::DiscountOnly,
        fee_target: FeeSensitivityTarget::AllFees,
        compute_mortality: false,
        extra_sensitivities: Vec::new(),
        is_risk_neutral_gbm: true,
        gbm_vol_meta: None,
    };
    let p_groups = [VaPolicyGroup {
        policies: &policies,
        openings: &openings,
    }];
    let g_groups = [VaGreeksPolicyGroup {
        policies: &policies,
        openings: &openings,
        policy_meta: &metas,
    }];

    // Warm up pipelines before timing.
    let _ = run_va_nested_gpu_grouped(
        &p_groups,
        Some(&cached_buf),
        &[],
        &rn_ret,
        &rn_disc,
        num_scen,
        &mort_table,
        &lapse,
        &nested,
        false,
    )
    .unwrap();
    let _ = run_va_nested_greeks_gpu_grouped(
        &g_groups,
        Some(&cached_buf),
        &[],
        &rn_ret,
        &rn_disc,
        Some(&rn_rf),
        num_scen,
        &mort_table,
        &lapse,
        &greeks_cfg,
        false,
    )
    .unwrap();

    let t0 = Instant::now();
    let primal = run_va_nested_gpu_grouped(
        &p_groups,
        Some(&cached_buf),
        &[],
        &rn_ret,
        &rn_disc,
        num_scen,
        &mort_table,
        &lapse,
        &nested,
        false,
    )
    .unwrap();
    let primal_ms = t0.elapsed().as_secs_f64() * 1_000.0;

    let t1 = Instant::now();
    let greeks = run_va_nested_greeks_gpu_grouped(
        &g_groups,
        Some(&cached_buf),
        &[],
        &rn_ret,
        &rn_disc,
        Some(&rn_rf),
        num_scen,
        &mort_table,
        &lapse,
        &greeks_cfg,
        false,
    )
    .unwrap();
    let greeks_ms = t1.elapsed().as_secs_f64() * 1_000.0;

    assert!(primal[0].used_gpu && greeks[0].used_gpu);
    let ratio = greeks_ms / primal_ms;
    println!(
        "NFR-405 38k×100×360 GPU benchmark: primal={primal_ms:.1} ms, primal+greeks={greeks_ms:.1} ms, ratio={ratio:.2}x (cte70_primal={:.2}, cte70_greeks={:.2})",
        primal[0].switch_points[0].cte70, greeks[0].switch_points[0].primal_cte70,
    );
    assert!(
        ratio <= 2.2,
        "NFR-405 violated: GPU AD Greeks overhead {ratio:.2}x exceeds 2.2x"
    );
}

#[test]
fn va_greeks_duplicate_sensitivity_keys_are_rejected() {
    let nested = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: 12,
        mort_stride: 10,
        lapse_stride: 10,
        metric: VaValuationMetric::Ag43Gpvad,
    };

    let dup_mort = VaGreeksConfig {
        enabled: true,
        delta_mode: Some(DeltaSeedMode::EquityOnly),
        compute_mortality: true,
        extra_sensitivities: vec![VaSensitivity::Mortality],
        ..Default::default()
    };
    let err = dup_mort
        .validate()
        .expect_err("duplicate Mortality must be rejected loudly");
    assert!(err.contains("duplicate"), "unexpected error: {err}");

    let dup_class = VaGreeksConfig {
        enabled: true,
        delta_mode: Some(DeltaSeedMode::EquityOnly),
        extra_sensitivities: vec![
            VaSensitivity::AssetClassDelta(AssetClass::Equity),
            VaSensitivity::AssetClassDelta(AssetClass::Equity),
        ],
        ..Default::default()
    };
    assert!(dup_class.validate().is_err());

    let run_dup = VaGreeksRunConfig {
        nested,
        delta_mode: Some(DeltaSeedMode::EquityOnly),
        rate_rho_mode: RateRhoMode::DiscountOnly,
        fee_target: FeeSensitivityTarget::AllFees,
        compute_mortality: false,
        extra_sensitivities: vec![VaSensitivity::Fee(FeeSensitivityTarget::AllFees)],
        is_risk_neutral_gbm: true,
        gbm_vol_meta: None,
    };
    assert!(
        run_dup.chunk_plan().is_err(),
        "duplicate Fee(AllFees) in extra_sensitivities must be rejected"
    );
}

#[test]
fn va_greeks_chunked_multi_sensitivity_cpu_matches_central_fd_and_partition_of_unity() {
    let mort = build_mortality_set();
    let annual_mort = build_annual_mort(&mort, 62, 40);
    let mort_table = scale_mort_monthly(&annual_mort, 1.0);
    let annual_lapse = vec![0.04; 40];
    let lapse_table: Vec<f64> = annual_lapse.iter().map(|&w| monthly_decrement(w)).collect();
    let num_scen = 20;
    let months = 48;
    let (rn_ret, rn_disc, rn_rf) = build_gbm_scenarios(num_scen, months, 0.035, 0.22, 0.0);

    let weights = [0.25, 0.15, 0.15, 0.15, 0.10, 0.10, 0.10];
    let alloc: HashMap<AssetClass, f64> = AssetClass::ALL
        .iter()
        .zip(weights)
        .map(|(&ac, w)| (ac, w))
        .collect();
    let options: Vec<SeparateAccountOption> = AssetClass::ALL
        .iter()
        .map(|&class| SeparateAccountOption {
            class,
            expense_annual: 0.0025,
            gross_return_annual: 0.05,
        })
        .collect();
    let spec = DeferredAnnuitySpec {
        product_code: "VA_CHUNKED_CPU_TEST".to_string(),
        issue_age: 62,
        me_rate: 0.0115,
        admin_rate: 0.0015,
        surrender_charge: vec![0.06, 0.05, 0.04, 0.03],
        free_withdrawal_pct: 0.10,
        gmdb: Some(actuarial_math::annuity::GmdbSpec {
            growth: BenefitBaseGrowth::RollUp {
                rate: 0.04,
                cap_multiple: Some(2.0),
                stop_age: Some(80),
                stop_on_withdrawal: false,
            },
            fee_rate: 0.0035,
            fee_basis: FeeBasis::AccountValue,
            fee_frequency: FeeFrequency::Monthly,
        }),
        glwb: None,
        gmab: None,
        gmmb: Some(GmmbSpec {
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: 4,
            fee_rate: 0.0055,
            fee_basis: FeeBasis::BenefitBase,
            fee_frequency: FeeFrequency::Monthly,
        }),
        gmib: None,
        crediting: Crediting::SeparateAccount {
            options,
            rebalancing: RebalancingCadence::Annual,
        },
        floor: None,
    };
    let mut state = funded_state(&spec, 100_000.0);
    state.gmdb_base = 120_000.0;
    state.gmmb_base = 125_000.0;
    state.maturity_month = Some(48);
    state.credit = CreditState::SeparateAccount {
        subaccounts: weights.iter().map(|&w| w * 100_000.0).collect(),
    };
    let inputs = VaPackInputs {
        spec: &spec,
        allocation: &alloc,
        state: &state,
        clock: PolicyClock {
            policy_month: 1,
            attained_age_months: 62 * 12,
            issue_year: Some(2025),
        },
        inforce: 1.0,
        single_premium: 0.0,
        withdrawal_utilization: 0.0,
        horizon_months: months as u32,
        mort_cell_idx: 0,
        lapse_cell_idx: 0,
        annuitization_mortality: Some(&mort),
        annuitization_underwriting: None,
        valuation_discount_rate: 0.035,
    };
    let (pol, open) = pack_va_policy(&inputs).unwrap();
    let meta =
        pack_va_policy_greeks_meta(&inputs, &pol, &open, DeltaSeedMode::TotalAccountValue).unwrap();

    let nested = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: months as u32,
        mort_stride: 40,
        lapse_stride: 40,
        metric: VaValuationMetric::Ag43Gpvad,
    };
    let mut extras = vec![
        VaSensitivity::Lapse,
        VaSensitivity::Fee(FeeSensitivityTarget::ContractMeAdmin),
        VaSensitivity::Fee(FeeSensitivityTarget::RiderFees),
    ];
    extras.extend(
        AssetClass::ALL
            .iter()
            .map(|&ac| VaSensitivity::AssetClassDelta(ac)),
    );
    let cfg = VaGreeksRunConfig {
        nested: nested.clone(),
        delta_mode: Some(DeltaSeedMode::TotalAccountValue),
        rate_rho_mode: RateRhoMode::DiscountOnly,
        fee_target: FeeSensitivityTarget::AllFees,
        compute_mortality: true,
        extra_sensitivities: extras,
        is_risk_neutral_gbm: true,
        gbm_vol_meta: None,
    };
    let (_, plan) = cfg.chunk_plan().unwrap();
    assert_eq!(plan.chunks().len(), 5);

    let cpu = run_va_nested_greeks_cpu_f64(
        &[pol],
        &[open],
        &[meta],
        &[],
        &rn_ret,
        &rn_disc,
        Some(&rn_rf),
        num_scen,
        &mort_table,
        &lapse_table,
        &cfg,
    )
    .unwrap();
    let sp = &cpu.switch_points[0];

    let fee_me = sp.extra_sensitivities[&VaSensitivity::Fee(FeeSensitivityTarget::ContractMeAdmin)];
    let fee_rid = sp.extra_sensitivities[&VaSensitivity::Fee(FeeSensitivityTarget::RiderFees)];
    assert_close(
        "fee_split_sum_cte70",
        fee_me.cte70 + fee_rid.cte70,
        sp.fee_cte70,
        1e-12,
        1e-10,
    );

    let sum_class_dollar: f64 = AssetClass::ALL
        .iter()
        .map(|&ac| {
            let t = sp.extra_sensitivities[&VaSensitivity::AssetClassDelta(ac)];
            t.cte70 * t.basis
        })
        .sum();
    assert_close(
        "partition_of_unity_cpu_f64",
        sum_class_dollar,
        sp.dollar_delta_cte70(),
        1e-12,
        1e-8,
    );

    let h = 1e-4;
    let vp_m = run_va_nested_cpu_f64(
        &[pol],
        &[open],
        &[],
        &rn_ret,
        &rn_disc,
        num_scen,
        &scale_mort_monthly(&annual_mort, 1.0 + h),
        &lapse_table,
        &nested,
    );
    let vm_m = run_va_nested_cpu_f64(
        &[pol],
        &[open],
        &[],
        &rn_ret,
        &rn_disc,
        num_scen,
        &scale_mort_monthly(&annual_mort, 1.0 - h),
        &lapse_table,
        &nested,
    );
    assert_close(
        "chunked_mortality_vs_fd",
        sp.mortality_cte70.unwrap(),
        (vp_m.switch_points[0].cte70 - vm_m.switch_points[0].cte70) / (2.0 * h),
        1e-4,
        1e-2,
    );

    let lapse_p: Vec<f64> = annual_lapse
        .iter()
        .map(|&w| monthly_decrement(w * (1.0 + h)))
        .collect();
    let lapse_m: Vec<f64> = annual_lapse
        .iter()
        .map(|&w| monthly_decrement(w * (1.0 - h)))
        .collect();
    let vp_l = run_va_nested_cpu_f64(
        &[pol],
        &[open],
        &[],
        &rn_ret,
        &rn_disc,
        num_scen,
        &mort_table,
        &lapse_p,
        &nested,
    );
    let vm_l = run_va_nested_cpu_f64(
        &[pol],
        &[open],
        &[],
        &rn_ret,
        &rn_disc,
        num_scen,
        &mort_table,
        &lapse_m,
        &nested,
    );
    assert_close(
        "chunked_lapse_vs_fd",
        sp.extra_sensitivities[&VaSensitivity::Lapse].cte70,
        (vp_l.switch_points[0].cte70 - vm_l.switch_points[0].cte70) / (2.0 * h),
        1e-4,
        1e-2,
    );

    #[cfg(feature = "gpu")]
    {
        use actuarial_math::gpu::{
            GPU_VA_GREEKS_ABS_FLOOR, GPU_VA_GREEKS_CTE70_REL_TOL, VaGreeksPolicyGroup,
            run_va_nested_greeks_gpu_grouped,
        };
        let gpu = run_va_nested_greeks_gpu_grouped(
            &[VaGreeksPolicyGroup {
                policies: &[pol],
                openings: &[open],
                policy_meta: &[meta],
            }],
            None,
            &[],
            &rn_ret,
            &rn_disc,
            Some(&rn_rf),
            num_scen,
            &mort_table,
            &lapse_table,
            &cfg,
            true,
        )
        .unwrap();
        assert!(
            gpu[0].used_gpu,
            "5-chunk VA Greeks must execute natively on GPU"
        );
        let gsp = &gpu[0].switch_points[0];
        assert_close(
            "gpu_vs_cpu_mortality_cte70",
            gsp.mortality_cte70.unwrap(),
            sp.mortality_cte70.unwrap(),
            GPU_VA_GREEKS_CTE70_REL_TOL,
            GPU_VA_GREEKS_ABS_FLOOR,
        );
        assert_close(
            "gpu_vs_cpu_lapse_cte70",
            gsp.extra_sensitivities[&VaSensitivity::Lapse].cte70,
            sp.extra_sensitivities[&VaSensitivity::Lapse].cte70,
            GPU_VA_GREEKS_CTE70_REL_TOL,
            GPU_VA_GREEKS_ABS_FLOOR,
        );
        assert_close(
            "gpu_vs_cpu_fee_me_cte70",
            gsp.extra_sensitivities[&VaSensitivity::Fee(FeeSensitivityTarget::ContractMeAdmin)]
                .cte70,
            fee_me.cte70,
            GPU_VA_GREEKS_CTE70_REL_TOL,
            GPU_VA_GREEKS_ABS_FLOOR,
        );
        assert_close(
            "gpu_vs_cpu_fee_rider_cte70",
            gsp.extra_sensitivities[&VaSensitivity::Fee(FeeSensitivityTarget::RiderFees)].cte70,
            fee_rid.cte70,
            GPU_VA_GREEKS_CTE70_REL_TOL,
            GPU_VA_GREEKS_ABS_FLOOR,
        );
        let gpu_class_sum: f64 = AssetClass::ALL
            .iter()
            .map(|&ac| {
                let t = gsp.extra_sensitivities[&VaSensitivity::AssetClassDelta(ac)];
                t.cte70 * t.basis
            })
            .sum();
        assert_close(
            "partition_of_unity_gpu_f32",
            gpu_class_sum,
            gsp.dollar_delta_cte70(),
            1e-4,
            1e-1,
        );
    }
}

/// Exact Black–Scholes European put Vega (`dP / d(sigma) = S_0 * sqrt(T) * phi(d1)`).
fn bs_put_vega(s0: f64, k: f64, r: f64, sigma: f64, t: f64) -> f64 {
    let sqrt_t = t.sqrt();
    let d1 = ((s0 / k).ln() + (r + 0.5 * sigma * sigma) * t) / (sigma * sqrt_t);
    let phi_d1 = (-0.5 * d1 * d1).exp() / (2.0 * std::f64::consts::PI).sqrt();
    s0 * sqrt_t * phi_d1
}

/// Build single-equity risk-neutral GBM scenarios with fixed normal shocks
/// for exact central-FD Vega validation (`sigma` varies while `Z` stays fixed).
fn build_single_equity_gbm_scenarios(
    num_scen: usize,
    months: usize,
    base_rf: f64,
    sigma_eq: f64,
) -> (Vec<[f64; 8]>, Vec<f64>, Vec<f64>) {
    let dt = 1.0_f64 / 12.0;
    let sqrt_dt = dt.sqrt();
    let mut rn_returns = Vec::with_capacity(num_scen * months);
    let mut rn_disc = Vec::with_capacity(num_scen * (months + 1));
    let mut rn_rf = Vec::with_capacity(num_scen * months);
    for n in 0..num_scen {
        let mut cum = 1.0_f64;
        rn_disc.push(cum);
        let bias = -0.35 + 0.14 * (n as f64 / (num_scen.max(2) - 1) as f64);
        for t in 0..months {
            let rf = (base_rf + 0.004 * ((n + t) as f64 * 0.07).sin()).clamp(-0.5, 1.0);
            let z = ((n as f64 * 1.73 + t as f64 * 0.61).sin()
                + 0.5 * (n as f64 * 0.37 - t as f64 * 1.13).cos())
                + bias;
            let eq = ((rf - 0.5 * sigma_eq * sigma_eq) * dt + sigma_eq * sqrt_dt * z).exp() - 1.0;
            let rf_m = monthly_equivalent(rf);
            rn_returns.push([eq, rf_m, 0.6 * eq + 0.4 * rf_m, eq, eq, rf_m, eq, 0.0]);
            rn_rf.push(rf);
            cum *= (-rf * dt).exp();
            rn_disc.push(cum);
        }
    }
    (rn_returns, rn_disc, rn_rf)
}

#[test]
fn va_greeks_vega_quadrature_black_scholes_matches_closed_form_to_1e_10() {
    let (s0, r, sigma, t_months) = (100_000.0, 0.04, 0.22, 60_u32);
    let (t_years, dt) = (f64::from(t_months) / 12.0, 1.0_f64 / 12.0);
    // 64-node Gauss-Legendre split at the put kink z* integrates the exact Gaussian
    // density over (-inf, z*) without kink error, verifying the (1 + R_t) Vega chain rule.
    let (gl_x, gl_w) = gauss_legendre(64);
    let inv_sqrt_2pi = 1.0 / (2.0 * std::f64::consts::PI).sqrt();
    let vol_meta = VaGbmVolMetadata {
        single_equity_sigma: Some(sigma),
        asset_class_sigmas: [None; AssetClass::COUNT],
    };

    for strike in [85_000.0, 100_000.0, 118_000.0] {
        let bs_vega = bs_put_vega(s0, strike, r, sigma, t_years);
        let z_star =
            ((strike / s0).ln() - (r - 0.5 * sigma * sigma) * t_years) / (sigma * t_years.sqrt());
        let (lo, hi) = (z_star - 12.0, z_star);
        let (mid, half) = (0.5 * (lo + hi), 0.5 * (hi - lo));

        let (pol, open) = build_put_va(s0, strike, t_months);
        let meta =
            VaGreeksPolicyMetaF64::from_opening(&pol, &open, DeltaSeedMode::TotalAccountValue, 0.0);
        let m = t_months as usize;
        let rf_m = monthly_equivalent(r);
        let cfg = VaGreeksRunConfig {
            nested: VaNestedConfig {
                switch_points: vec![0],
                outer_months: 0,
                max_inner_months: t_months,
                mort_stride: 0,
                lapse_stride: 0,
                metric: VaValuationMetric::GuaranteeClaimsPv,
            },
            delta_mode: Some(DeltaSeedMode::TotalAccountValue),
            rate_rho_mode: RateRhoMode::DiscountOnly,
            fee_target: FeeSensitivityTarget::AllFees,
            compute_mortality: false,
            extra_sensitivities: vec![VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm)],
            is_risk_neutral_gbm: true,
            gbm_vol_meta: Some(vol_meta.clone()),
        };

        let mut weighted_vega = 0.0_f64;
        for (&x, &w) in gl_x.iter().zip(&gl_w) {
            let z = mid + half * x;
            let weight = half * w * inv_sqrt_2pi * (-0.5 * z * z).exp();
            let g_m = ((r - 0.5 * sigma * sigma) * dt + sigma * t_years.sqrt() * z / m as f64)
                .exp()
                - 1.0;
            let mut row = [rf_m; 8];
            row[0] = g_m;
            row[7] = 0.0;
            let rn_ret = vec![row; m];
            let rn_rf = vec![r; m];
            let mut rn_disc = Vec::with_capacity(m + 1);
            let mut cum = 1.0_f64;
            rn_disc.push(cum);
            for _ in 0..m {
                cum *= (-r * dt).exp();
                rn_disc.push(cum);
            }
            let res = run_va_nested_greeks_cpu_f64(
                &[pol],
                &[open],
                &[meta],
                &[],
                &rn_ret,
                &rn_disc,
                Some(&rn_rf),
                1,
                &[],
                &[],
                &cfg,
            )
            .unwrap();
            let node_vega = res.switch_points[0].extra_sensitivities
                [&VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm)]
                .mean;
            weighted_vega += weight * node_vega;
        }
        assert_close(
            &format!("K={strike} BS Vega"),
            weighted_vega,
            bs_vega,
            1e-10,
            1e-10,
        );
    }
}

#[test]
fn va_greeks_vega_crn_mc_black_scholes_matches_fd_and_3sigma_closed_form() {
    let (s0, strike, r, sigma, t_months) = (100_000.0, 105_000.0, 0.04, 0.22, 36_u32);
    let (t_years, dt, sqrt_dt) = (
        f64::from(t_months) / 12.0,
        1.0_f64 / 12.0,
        (1.0_f64 / 12.0).sqrt(),
    );
    let bs_vega = bs_put_vega(s0, strike, r, sigma, t_years);

    // Deterministic Box-Muller antithetic pairs (2048 pairs = 4096 scenarios).
    let num_pairs = 2_048_usize;
    let num_scen = 2 * num_pairs;
    let m = t_months as usize;
    let mut rng_state: u64 = 0x5EED_CAFE_1234_5678;
    let mut next_u01 = || -> f64 {
        rng_state = rng_state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (((rng_state >> 11) as f64) + 0.5) / ((1u64 << 53) as f64)
    };
    let mut z_mat = vec![0.0_f64; num_scen * m];
    for p in 0..num_pairs {
        for t in 0..m {
            let u1 = next_u01();
            let u2 = next_u01();
            let z = (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos();
            z_mat[(2 * p) * m + t] = z;
            z_mat[(2 * p + 1) * m + t] = -z;
        }
    }

    let build_for_sigma = |sig: f64| -> (Vec<[f64; 8]>, Vec<f64>, Vec<f64>) {
        let rf_m = monthly_equivalent(r);
        let mut rn_ret = Vec::with_capacity(num_scen * m);
        let mut rn_disc = Vec::with_capacity(num_scen * (m + 1));
        let rn_rf = vec![r; num_scen * m];
        for n in 0..num_scen {
            let mut cum = 1.0_f64;
            rn_disc.push(cum);
            for t in 0..m {
                let z = z_mat[n * m + t];
                let eq = ((r - 0.5 * sig * sig) * dt + sig * sqrt_dt * z).exp() - 1.0;
                rn_ret.push([eq, rf_m, 0.6 * eq + 0.4 * rf_m, eq, eq, rf_m, eq, 0.0]);
                cum *= (-r * dt).exp();
                rn_disc.push(cum);
            }
        }
        (rn_ret, rn_disc, rn_rf)
    };

    let (rn_ret, rn_disc, rn_rf) = build_for_sigma(sigma);
    let (pol, open) = build_put_va(s0, strike, t_months);
    let meta =
        VaGreeksPolicyMetaF64::from_opening(&pol, &open, DeltaSeedMode::TotalAccountValue, 0.0);
    let nested = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: t_months,
        mort_stride: 0,
        lapse_stride: 0,
        metric: VaValuationMetric::GuaranteeClaimsPv,
    };
    let res = run_va_nested_greeks_cpu_f64(
        &[pol],
        &[open],
        &[meta],
        &[],
        &rn_ret,
        &rn_disc,
        Some(&rn_rf),
        num_scen,
        &[],
        &[],
        &VaGreeksRunConfig {
            nested: nested.clone(),
            delta_mode: Some(DeltaSeedMode::TotalAccountValue),
            rate_rho_mode: RateRhoMode::DiscountOnly,
            fee_target: FeeSensitivityTarget::AllFees,
            compute_mortality: false,
            extra_sensitivities: vec![VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm)],
            is_risk_neutral_gbm: true,
            gbm_vol_meta: Some(VaGbmVolMetadata {
                single_equity_sigma: Some(sigma),
                asset_class_sigmas: [None; AssetClass::COUNT],
            }),
        },
    )
    .unwrap();
    let ad_vega = res.switch_points[0].extra_sensitivities
        [&VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm)]
        .mean;

    // Central FD on exact same CRN shocks: must match AD Vega to < 1e-7 relative.
    let h = 1e-5;
    let (ret_p, disc_p, _) = build_for_sigma(sigma + h);
    let (ret_m, disc_m, _) = build_for_sigma(sigma - h);
    let vp = run_va_nested_cpu_f64(
        &[pol],
        &[open],
        &[],
        &ret_p,
        &disc_p,
        num_scen,
        &[],
        &[],
        &nested,
    );
    let vm = run_va_nested_cpu_f64(
        &[pol],
        &[open],
        &[],
        &ret_m,
        &disc_m,
        num_scen,
        &[],
        &[],
        &nested,
    );
    let fd_vega = (vp.switch_points[0].mean - vm.switch_points[0].mean) / (2.0 * h);
    assert_close("CRN MC Vega vs central FD", ad_vega, fd_vega, 1e-7, 1e-5);

    // Antithetic pair standard error check against exact closed-form Black-Scholes Vega.
    let pair_vegas: Vec<f64> = (0..num_pairs)
        .map(|i| {
            let p_diff = (vp.switch_points[0].scenario_pvs[2 * i]
                - vm.switch_points[0].scenario_pvs[2 * i])
                / (2.0 * h);
            let m_diff = (vp.switch_points[0].scenario_pvs[2 * i + 1]
                - vm.switch_points[0].scenario_pvs[2 * i + 1])
                / (2.0 * h);
            0.5 * (p_diff + m_diff)
        })
        .collect();
    let mean = pair_vegas.iter().sum::<f64>() / pair_vegas.len() as f64;
    let var =
        pair_vegas.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (pair_vegas.len() - 1) as f64;
    let se = (var / pair_vegas.len() as f64).sqrt();
    assert!(
        (ad_vega - bs_vega).abs() <= 3.0 * se,
        "MC Vega {ad_vega:.2} outside 3*SE ({:.2}) of closed-form BS Vega {bs_vega:.2}",
        3.0 * se
    );
}

#[test]
fn va_greeks_vega_all_21_products_central_fd_multiclass_and_gpu_parity() {
    let config = common::va_test_product_mappings();
    let mort = build_mortality_set();
    let (months, num_scen, sigma) = (60_usize, 20_usize, 0.22_f64);
    let (rn_ret, rn_disc, rn_rf) =
        build_single_equity_gbm_scenarios(num_scen, months, 0.035, sigma);
    let h = 1e-5;
    let (rn_ret_p, _, _) = build_single_equity_gbm_scenarios(num_scen, months, 0.035, sigma + h);
    let (rn_ret_m, _, _) = build_single_equity_gbm_scenarios(num_scen, months, 0.035, sigma - h);
    let lapse = vec![monthly_decrement(0.03); 40];

    let nested = VaNestedConfig {
        switch_points: vec![0],
        outer_months: 0,
        max_inner_months: months as u32,
        mort_stride: 40,
        lapse_stride: 40,
        metric: VaValuationMetric::Ag43Gpvad,
    };
    let cfg = VaGreeksRunConfig {
        nested: nested.clone(),
        delta_mode: Some(DeltaSeedMode::EquityOnly),
        rate_rho_mode: RateRhoMode::DiscountOnly,
        fee_target: FeeSensitivityTarget::AllFees,
        compute_mortality: false,
        extra_sensitivities: vec![VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm)],
        is_risk_neutral_gbm: true,
        gbm_vol_meta: Some(VaGbmVolMetadata {
            single_equity_sigma: Some(sigma),
            asset_class_sigmas: [None; AssetClass::COUNT],
        }),
    };

    for code in ALL_19_VA_RIDER_PRODUCTS
        .iter()
        .copied()
        .chain(["VA_GROWTH", "VA_US_S"])
    {
        let tpl = VaProductTemplate::from_section(code, config.products.get(code).unwrap())
            .unwrap()
            .unwrap();
        let spec = tpl.spec_for(58);
        let mort_row = scale_mort_monthly(&build_annual_mort(&mort, spec.issue_age, 40), 1.0);
        let state = funded_state(&spec, 100_000.0);
        let inputs = VaPackInputs {
            spec: &spec,
            allocation: &tpl.default_allocation,
            state: &state,
            clock: PolicyClock {
                policy_month: 1,
                attained_age_months: spec.issue_age * 12,
                issue_year: Some(2025),
            },
            inforce: 1.0,
            single_premium: 0.0,
            withdrawal_utilization: 0.0,
            horizon_months: months as u32,
            mort_cell_idx: 0,
            lapse_cell_idx: 0,
            annuitization_mortality: Some(&mort),
            annuitization_underwriting: None,
            valuation_discount_rate: 0.035,
        };
        let (pol, open) = pack_va_policy(&inputs).unwrap();
        let meta =
            pack_va_policy_greeks_meta(&inputs, &pol, &open, DeltaSeedMode::EquityOnly).unwrap();

        let cpu = run_va_nested_greeks_cpu_f64(
            &[pol],
            &[open],
            &[meta],
            &[],
            &rn_ret,
            &rn_disc,
            Some(&rn_rf),
            num_scen,
            &mort_row,
            &lapse,
            &cfg,
        )
        .unwrap();
        let sp = &cpu.switch_points[0];
        let vega_ad = sp.extra_sensitivities[&VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm)];

        let vp = run_va_nested_cpu_f64(
            &[pol],
            &[open],
            &[],
            &rn_ret_p,
            &rn_disc,
            num_scen,
            &mort_row,
            &lapse,
            &nested,
        );
        let vm = run_va_nested_cpu_f64(
            &[pol],
            &[open],
            &[],
            &rn_ret_m,
            &rn_disc,
            num_scen,
            &mort_row,
            &lapse,
            &nested,
        );
        let fd_cte70 = (vp.switch_points[0].cte70 - vm.switch_points[0].cte70) / (2.0 * h);
        assert_close(
            &format!("{code} Vega CTE70 vs FD"),
            vega_ad.cte70,
            fd_cte70,
            1e-4,
            1e-1,
        );

        #[cfg(feature = "gpu")]
        {
            use actuarial_math::gpu::{
                GPU_VA_GREEKS_ABS_FLOOR, GPU_VA_GREEKS_CTE70_REL_TOL, VaGreeksPolicyGroup,
                run_va_nested_greeks_gpu_grouped,
            };
            let gpu = run_va_nested_greeks_gpu_grouped(
                &[VaGreeksPolicyGroup {
                    policies: &[pol],
                    openings: &[open],
                    policy_meta: &[meta],
                }],
                None,
                &[],
                &rn_ret,
                &rn_disc,
                Some(&rn_rf),
                num_scen,
                &mort_row,
                &lapse,
                &cfg,
                false,
            )
            .unwrap();
            assert!(gpu[0].used_gpu);
            let gpu_vega = gpu[0].switch_points[0].extra_sensitivities
                [&VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm)];
            assert_close(
                &format!("{code} GPU vs CPU Vega CTE70"),
                gpu_vega.cte70,
                vega_ad.cte70,
                GPU_VA_GREEKS_CTE70_REL_TOL,
                GPU_VA_GREEKS_ABS_FLOOR,
            );
        }
    }

    // Multi-class simultaneous 2-Vega chunk: Equity (sigma=0.20) + InternationalEquity (sigma=0.25).
    let (sig_eq, sig_ieq) = (0.20, 0.25);
    let build_mc = |se: f64, si: f64| -> (Vec<[f64; 8]>, Vec<f64>, Vec<f64>) {
        let dt = 1.0_f64 / 12.0;
        let sqrt_dt = dt.sqrt();
        let mut ret = Vec::with_capacity(num_scen * months);
        let mut disc = Vec::with_capacity(num_scen * (months + 1));
        let mut rf_v = Vec::with_capacity(num_scen * months);
        for n in 0..num_scen {
            let mut cum = 1.0_f64;
            disc.push(cum);
            for t in 0..months {
                let rf = 0.035;
                let rf_m = monthly_equivalent(rf);
                let z1 = (n as f64 * 1.31 + t as f64 * 0.53).sin();
                let z2 = (n as f64 * 0.77 - t as f64 * 0.89).cos();
                let re = ((rf - 0.5 * se * se) * dt + se * sqrt_dt * z1).exp() - 1.0;
                let ri = ((rf - 0.5 * si * si) * dt + si * sqrt_dt * z2).exp() - 1.0;
                ret.push([re, rf_m, rf_m, ri, rf_m, rf_m, rf_m, 0.0]);
                rf_v.push(rf);
                cum *= (-rf * dt).exp();
                disc.push(cum);
            }
        }
        (ret, disc, rf_v)
    };
    let (mc_ret, mc_disc, mc_rf) = build_mc(sig_eq, sig_ieq);
    let (mc_ret_ep, _, _) = build_mc(sig_eq + h, sig_ieq);
    let (mc_ret_em, _, _) = build_mc(sig_eq - h, sig_ieq);
    let (mc_ret_ip, _, _) = build_mc(sig_eq, sig_ieq + h);
    let (mc_ret_im, _, _) = build_mc(sig_eq, sig_ieq - h);

    let alloc = HashMap::from([
        (AssetClass::Equity, 0.60),
        (AssetClass::InternationalEquity, 0.40),
    ]);
    let spec = DeferredAnnuitySpec {
        product_code: "VA_MULTICLASS_VEGA".into(),
        issue_age: 60,
        me_rate: 0.011,
        admin_rate: 0.001,
        surrender_charge: vec![0.05, 0.04, 0.03],
        free_withdrawal_pct: 0.10,
        gmdb: None,
        glwb: None,
        gmab: None,
        gmmb: Some(GmmbSpec {
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: 5,
            fee_rate: 0.005,
            fee_basis: FeeBasis::BenefitBase,
            fee_frequency: FeeFrequency::Monthly,
        }),
        gmib: None,
        crediting: Crediting::SeparateAccount {
            options: vec![
                SeparateAccountOption {
                    class: AssetClass::Equity,
                    expense_annual: 0.003,
                    gross_return_annual: 0.06,
                },
                SeparateAccountOption {
                    class: AssetClass::InternationalEquity,
                    expense_annual: 0.004,
                    gross_return_annual: 0.065,
                },
            ],
            rebalancing: RebalancingCadence::Annual,
        },
        floor: None,
    };
    let mut state = funded_state(&spec, 100_000.0);
    state.gmmb_base = 120_000.0;
    state.maturity_month = Some(60);
    state.credit = CreditState::SeparateAccount {
        subaccounts: vec![60_000.0, 40_000.0],
    };
    let mort_row = scale_mort_monthly(&build_annual_mort(&mort, 60, 40), 1.0);
    let inputs = VaPackInputs {
        spec: &spec,
        allocation: &alloc,
        state: &state,
        clock: PolicyClock {
            policy_month: 1,
            attained_age_months: 60 * 12,
            issue_year: Some(2025),
        },
        inforce: 1.0,
        single_premium: 0.0,
        withdrawal_utilization: 0.0,
        horizon_months: months as u32,
        mort_cell_idx: 0,
        lapse_cell_idx: 0,
        annuitization_mortality: Some(&mort),
        annuitization_underwriting: None,
        valuation_discount_rate: 0.035,
    };
    let (pol, open) = pack_va_policy(&inputs).unwrap();
    let meta = pack_va_policy_greeks_meta(&inputs, &pol, &open, DeltaSeedMode::EquityOnly).unwrap();
    let mut class_sigmas = [None; AssetClass::COUNT];
    class_sigmas[AssetClass::Equity.index()] = Some(sig_eq);
    class_sigmas[AssetClass::InternationalEquity.index()] = Some(sig_ieq);
    let mc_cfg = VaGreeksRunConfig {
        nested: nested.clone(),
        delta_mode: Some(DeltaSeedMode::EquityOnly),
        rate_rho_mode: RateRhoMode::DiscountOnly,
        fee_target: FeeSensitivityTarget::AllFees,
        compute_mortality: false,
        extra_sensitivities: vec![
            VaSensitivity::Vega(VegaVolTarget::AssetClassGbm(AssetClass::Equity)),
            VaSensitivity::Vega(VegaVolTarget::AssetClassGbm(
                AssetClass::InternationalEquity,
            )),
        ],
        is_risk_neutral_gbm: false,
        gbm_vol_meta: Some(VaGbmVolMetadata {
            single_equity_sigma: None,
            asset_class_sigmas: class_sigmas,
        }),
    };
    let mc_cpu = run_va_nested_greeks_cpu_f64(
        &[pol],
        &[open],
        &[meta],
        &[],
        &mc_ret,
        &mc_disc,
        Some(&mc_rf),
        num_scen,
        &mort_row,
        &lapse,
        &mc_cfg,
    )
    .unwrap();
    let mc_sp = &mc_cpu.switch_points[0];
    let v_eq = mc_sp.extra_sensitivities
        [&VaSensitivity::Vega(VegaVolTarget::AssetClassGbm(AssetClass::Equity))]
        .cte70;
    let v_ieq = mc_sp.extra_sensitivities[&VaSensitivity::Vega(VegaVolTarget::AssetClassGbm(
        AssetClass::InternationalEquity,
    ))]
        .cte70;
    let fd_eq = (run_va_nested_cpu_f64(
        &[pol],
        &[open],
        &[],
        &mc_ret_ep,
        &mc_disc,
        num_scen,
        &mort_row,
        &lapse,
        &nested,
    )
    .switch_points[0]
        .cte70
        - run_va_nested_cpu_f64(
            &[pol],
            &[open],
            &[],
            &mc_ret_em,
            &mc_disc,
            num_scen,
            &mort_row,
            &lapse,
            &nested,
        )
        .switch_points[0]
            .cte70)
        / (2.0 * h);
    let fd_ieq = (run_va_nested_cpu_f64(
        &[pol],
        &[open],
        &[],
        &mc_ret_ip,
        &mc_disc,
        num_scen,
        &mort_row,
        &lapse,
        &nested,
    )
    .switch_points[0]
        .cte70
        - run_va_nested_cpu_f64(
            &[pol],
            &[open],
            &[],
            &mc_ret_im,
            &mc_disc,
            num_scen,
            &mort_row,
            &lapse,
            &nested,
        )
        .switch_points[0]
            .cte70)
        / (2.0 * h);
    assert_close("MultiClass Equity Vega vs FD", v_eq, fd_eq, 1e-4, 1e-1);
    assert_close(
        "MultiClass IntlEquity Vega vs FD",
        v_ieq,
        fd_ieq,
        1e-4,
        1e-1,
    );

    #[cfg(feature = "gpu")]
    {
        use actuarial_math::gpu::{
            GPU_VA_GREEKS_ABS_FLOOR, GPU_VA_GREEKS_CTE70_REL_TOL, VaGreeksPolicyGroup,
            run_va_nested_greeks_gpu_grouped,
        };
        let mc_gpu = run_va_nested_greeks_gpu_grouped(
            &[VaGreeksPolicyGroup {
                policies: &[pol],
                openings: &[open],
                policy_meta: &[meta],
            }],
            None,
            &[],
            &mc_ret,
            &mc_disc,
            Some(&mc_rf),
            num_scen,
            &mort_row,
            &lapse,
            &mc_cfg,
            false,
        )
        .unwrap();
        assert!(mc_gpu[0].used_gpu);
        let gsp = &mc_gpu[0].switch_points[0];
        assert_close(
            "MultiClass GPU Equity Vega",
            gsp.extra_sensitivities
                [&VaSensitivity::Vega(VegaVolTarget::AssetClassGbm(AssetClass::Equity))]
                .cte70,
            v_eq,
            GPU_VA_GREEKS_CTE70_REL_TOL,
            GPU_VA_GREEKS_ABS_FLOOR,
        );
        assert_close(
            "MultiClass GPU IntlEquity Vega",
            gsp.extra_sensitivities[&VaSensitivity::Vega(VegaVolTarget::AssetClassGbm(
                AssetClass::InternationalEquity,
            ))]
                .cte70,
            v_ieq,
            GPU_VA_GREEKS_CTE70_REL_TOL,
            GPU_VA_GREEKS_ABS_FLOOR,
        );
    }
}

#[test]
fn va_greeks_vega_refuses_real_world_non_gbm_missing_meta_and_invalid_returns() {
    use actuarial_math::scenario::config::{Measure, ScenarioConfig};
    use actuarial_math::scenario::equity_classes::{
        AssetClassReturnModel, AssetClassSpec, MultiAssetClassConfig, Regime,
    };

    // 1. RealWorld scenario config yields empty VaGbmVolMetadata -> refused.
    let mut rw_cfg = ScenarioConfig::goes_style_prescribed();
    rw_cfg.measure = Measure::RealWorld;
    let rw_meta = VaGbmVolMetadata::from_scenario_config(&rw_cfg);
    assert!(
        rw_meta
            .resolve_sigma(VegaVolTarget::SingleEquityGbm)
            .is_err()
    );

    // 2. Multi-class RegimeSwitching class is not GBM -> refused.
    let mut rs_cfg = ScenarioConfig::goes_style_prescribed();
    rs_cfg.measure = Measure::RiskNeutral;
    rs_cfg.equity = None;
    rs_cfg.asset_classes = Some(MultiAssetClassConfig {
        classes: vec![AssetClassSpec {
            class: AssetClass::Equity,
            model: AssetClassReturnModel::RegimeSwitching {
                mu_low: 0.08,
                sigma_low: 0.12,
                mu_high: -0.05,
                sigma_high: 0.30,
                p_low_to_high: 0.05,
                p_high_to_low: 0.15,
                initial_regime: Regime::Low,
            },
            initial_value: 1.0,
            correlation_with_factors: [0.0; 3],
        }],
        class_correlations: vec![vec![1.0]],
    });
    let rs_meta = VaGbmVolMetadata::from_scenario_config(&rs_cfg);
    assert!(
        rs_meta
            .resolve_sigma(VegaVolTarget::AssetClassGbm(AssetClass::Equity))
            .is_err()
    );
    assert!(
        rs_meta
            .resolve_sigma(VegaVolTarget::SingleEquityGbm)
            .is_err()
    );

    // 3. Missing gbm_vol_meta (e.g. external CSV) refused by chunk_plan.
    let run_missing = VaGreeksRunConfig {
        nested: VaNestedConfig {
            switch_points: vec![0],
            outer_months: 0,
            max_inner_months: 12,
            mort_stride: 10,
            lapse_stride: 10,
            metric: VaValuationMetric::Ag43Gpvad,
        },
        delta_mode: Some(DeltaSeedMode::EquityOnly),
        rate_rho_mode: RateRhoMode::DiscountOnly,
        fee_target: FeeSensitivityTarget::AllFees,
        compute_mortality: false,
        extra_sensitivities: vec![VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm)],
        is_risk_neutral_gbm: true,
        gbm_vol_meta: None,
    };
    assert!(run_missing.chunk_plan().is_err());

    // 4. Non-positive sigma and non-positive (1 + R_t) refused loudly.
    let zero_sig = VaGbmVolMetadata {
        single_equity_sigma: Some(0.0),
        asset_class_sigmas: [None; AssetClass::COUNT],
    };
    assert!(
        compute_va_vega_return_tangents(
            &[[0.01; 8]],
            &[0.03],
            1,
            1,
            VegaVolTarget::SingleEquityGbm,
            &zero_sig,
        )
        .is_err()
    );
    let ok_meta = VaGbmVolMetadata {
        single_equity_sigma: Some(0.20),
        asset_class_sigmas: [None; AssetClass::COUNT],
    };
    assert!(
        compute_va_vega_return_tangents(
            &[[-1.0; 8]],
            &[0.03],
            1,
            1,
            VegaVolTarget::SingleEquityGbm,
            &ok_meta,
        )
        .is_err()
    );

    // 5. Canonical key round-trip for Vega variants.
    for key in [
        VaSensitivity::Vega(VegaVolTarget::SingleEquityGbm),
        VaSensitivity::Vega(VegaVolTarget::AssetClassGbm(
            AssetClass::InternationalEquity,
        )),
    ] {
        assert_eq!(VaSensitivity::from_key_str(&key.key_str()).unwrap(), key);
    }
}
