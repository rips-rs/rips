//! Independent verification suite for `actuarial-math::hedging` (`T-102`).

use crate::gpu::{DeltaSeedMode, RateRhoMode, VaGreeksConfig, VaSensitivity};
use crate::interest::bootstrap_par_to_spot;
use crate::scenario::AssetClass;

use super::*;

fn valid_va_greeks() -> VaGreeksConfig {
    VaGreeksConfig {
        enabled: true,
        delta_mode: Some(DeltaSeedMode::EquityOnly),
        ..Default::default()
    }
}

fn valid_hedge_cfg() -> DynamicHedgeConfig {
    DynamicHedgeConfig {
        enabled: true,
        greek_target: Some(HedgeGreekTarget::Cte70),
        error_factor_e: Some(0.05),
        ..Default::default()
    }
}

#[test]
fn config_validation_enforces_required_fields_and_delta_mode_alignment() {
    assert!(DynamicHedgeConfig::default().validate().is_err());

    let mut cfg = valid_hedge_cfg();
    cfg.greek_target = None;
    assert!(cfg.validate().unwrap_err().contains("greek_target"));

    let mut cfg = valid_hedge_cfg();
    cfg.error_factor_e = None;
    assert!(cfg.validate().unwrap_err().contains("error_factor_e"));

    for bad in [-0.01, 1.01, f64::NAN, f64::INFINITY] {
        let mut c = valid_hedge_cfg();
        c.error_factor_e = Some(bad);
        assert!(c.validate().is_err());
    }
    let mut bad_tenor = valid_hedge_cfg();
    bad_tenor.swap_tenor_months = 6;
    assert!(bad_tenor.validate().is_err());

    let mut bad_tc = valid_hedge_cfg();
    bad_tc.futures_transaction_cost_bps = -0.5;
    assert!(bad_tc.validate().is_err());

    let cfg = valid_hedge_cfg();
    assert!(cfg.validate_with_va_greeks(None).is_err());
    assert!(
        cfg.validate_with_va_greeks(Some(&VaGreeksConfig::default()))
            .is_err()
    );

    let vg_total = VaGreeksConfig {
        enabled: true,
        delta_mode: Some(DeltaSeedMode::TotalAccountValue),
        ..Default::default()
    };
    assert!(
        cfg.validate_with_va_greeks(Some(&vg_total))
            .unwrap_err()
            .contains("equity_only")
    );

    let mut rate_only = valid_hedge_cfg();
    rate_only.target_delta_ratio = 0.0;
    assert!(rate_only.validate_with_va_greeks(Some(&vg_total)).is_ok());

    let mut ac_cfg = valid_hedge_cfg();
    ac_cfg.delta_source = HedgeDeltaSource::AssetClassEquity;
    assert!(ac_cfg.validate_with_va_greeks(Some(&vg_total)).is_err());
    let mut vg_ac = vg_total;
    vg_ac
        .extra_sensitivities
        .push(VaSensitivity::AssetClassDelta(AssetClass::Equity));
    assert!(ac_cfg.validate_with_va_greeks(Some(&vg_ac)).is_ok());

    let params = cfg
        .validate_with_va_greeks(Some(&valid_va_greeks()))
        .unwrap();
    assert_eq!(params.greek_target, HedgeGreekTarget::Cte70);
    assert_eq!(params.error_factor_e, 0.05);

    let parsed: DynamicHedgeConfig = serde_json::from_str(
        r#"{"enabled": true, "greek_target": "mean", "hedge_effectiveness_e": 0.10}"#,
    )
    .unwrap();
    assert_eq!(parsed.error_factor_e, Some(0.10));
    assert!(
        serde_json::from_str::<DynamicHedgeConfig>(
            r#"{"enabled": true, "greek_target": "cte70", "error_factor_e": 0.05, "bogus": 1}"#
        )
        .is_err()
    );
}

#[test]
fn equity_future_risk_neutral_gbm_martingale_and_costs() {
    let (r_c, sigma, dt) = (0.04_f64, 0.20_f64, 1.0_f64 / 12.0);
    let annual_eff = r_c.exp_m1();
    let (drift, vol_step) = ((r_c - 0.5 * sigma * sigma) * dt, sigma * dt.sqrt());

    let n_paths = 20_000usize;
    let mut state = 0xDEAD_BEEF_CAFE_BABEu64;
    let mut next_u01 = || -> f64 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((state >> 11) as f64 / ((1u64 << 53) as f64)).clamp(1e-12, 1.0 - 1e-12)
    };

    let pos = EquityFuturePosition::new(-1_000_000.0);
    let pnls: Vec<f64> = (0..n_paths)
        .map(|_| {
            let z = (-2.0 * next_u01().ln()).sqrt() * (std::f64::consts::TAU * next_u01()).cos();
            pos.settle_month(1, (drift + vol_step * z).exp_m1(), annual_eff, 0.0)
                .variation_margin_pnl
        })
        .collect();
    let mean = pnls.iter().sum::<f64>() / n_paths as f64;
    let se = (pnls.iter().map(|x| (x - mean).powi(2)).sum::<f64>()
        / ((n_paths - 1) * n_paths) as f64)
        .sqrt();
    assert!(
        mean.abs() < 3.0 * se,
        "mean={mean:.2}, 3*SE={:.2}",
        3.0 * se
    );

    let drop = pos.settle_month(3, -0.05, 0.04, 0.5);
    assert!(drop.variation_margin_pnl > 0.0);
    assert!((drop.roll_cost - 50.0).abs() < 1e-9);
    assert_eq!(pos.settle_month(2, -0.05, 0.04, 0.5).roll_cost, 0.0);

    let mut p_mut = EquityFuturePosition::new(-1_000_000.0);
    assert!((p_mut.rebalance(-1_250_000.0, 1.0) - 25.0).abs() < 1e-9);
    assert_eq!(p_mut.notional, -1_250_000.0);
}

#[test]
fn par_swap_has_exact_zero_day0_mtm_and_continuous_unit_rho_matches_fd() {
    let tenors = [3u32, 12, 60, 120, 360];
    let curves = [
        ("flat", [0.04, 0.04, 0.04, 0.04, 0.04]),
        ("upward", [0.02, 0.025, 0.038, 0.046, 0.052]),
        ("inverted", [0.055, 0.050, 0.040, 0.036, 0.034]),
    ];
    let (notional, tenor, eps) = (50_000_000.0, 120u32, 1e-6_f64);

    for (label, rates) in curves {
        let par_nodes: Vec<(u32, f64)> = tenors.into_iter().zip(rates).collect();
        let spot = bootstrap_par_to_spot(&par_nodes, 2);
        let swap = RateSwapHedgePosition::open_at_par(notional, tenor, &spot).unwrap();
        let day0_mtm = swap_mtm_rf(swap.notional, swap.fixed_rate, swap.remaining_months, &spot);
        assert!(day0_mtm.abs() < 1e-11 * notional, "{label}: {day0_mtm:.3e}");

        let unit_rho = swap_unit_rho_continuous(swap.fixed_rate, tenor, &spot);
        assert!(unit_rho < 0.0);
        let mtm_shift = |dr: f64| -> f64 {
            let ann: f64 = (1..=tenor)
                .map(|j| spot.discount_factor(j) * (-dr * j as f64 / 12.0).exp())
                .sum::<f64>()
                / 12.0;
            swap.fixed_rate * ann + spot.discount_factor(tenor) * (-dr * tenor as f64 / 12.0).exp()
                - 1.0
        };
        let fd_rho = (mtm_shift(eps) - mtm_shift(-eps)) / (2.0 * eps);
        let rel_err = (unit_rho - fd_rho).abs() / fd_rho.abs();
        assert!(
            rel_err < 1e-10,
            "{label}: {unit_rho} vs {fd_rho} ({rel_err:.3e})"
        );
    }

    let (flat_spot, used_fb) = spot_curve_from_par_or_flat(None, 0.045);
    assert!(used_fb);
    for m in [1u32, 12, 60, 120] {
        assert!((flat_spot.discount_factor(m) - (-0.045 * m as f64 / 12.0).exp()).abs() < 1e-12);
    }
}

fn mkt<'a>(month: u32, eq: Option<f64>, par: &'a [(u32, f64)]) -> HedgeMonthMarket<'a> {
    HedgeMonthMarket {
        month,
        equity_return: eq,
        rf_annual: par[0].1,
        float_rate_3m_annual: par[0].1,
        par_curve: Some(par),
    }
}

fn sig(dd: f64, rho: f64, mode: RateRhoMode, res: f64) -> HedgeGreekSignal {
    HedgeGreekSignal {
        dollar_delta: dd,
        rho,
        rate_rho_mode: mode,
        target_reserve: res,
    }
}

#[test]
fn hedge_book_reconciles_cash_plus_mtm_identity_across_monthly_and_quarterly() {
    let base = vec![
        (3, 0.030),
        (12, 0.032),
        (60, 0.038),
        (120, 0.042),
        (360, 0.045),
    ];
    let shock = vec![
        (3, 0.025),
        (12, 0.027),
        (60, 0.033),
        (120, 0.037),
        (360, 0.040),
    ];
    let mode = RateRhoMode::RiskNeutralGbmDrift;

    for freq in [RebalanceFrequency::Monthly, RebalanceFrequency::Quarterly] {
        let mut cfg = valid_hedge_cfg();
        cfg.rebalance_frequency = freq;
        cfg.swap_roll_cost_bps = 0.25;

        let s0 = sig(-2_000_000.0, -5_000_000.0, mode, 500_000.0);
        let (mut book, fin0) = HedgeBookState::establish_inception(
            &cfg,
            HedgeGreekTarget::Cte70,
            mkt(0, None, &base),
            Some(s0),
            500_000.0,
        );
        assert!(
            fin0.attribution.rebalanced
                && book.futures.notional < 0.0
                && book.swap.unwrap().notional > 0.0
        );

        let mut cum_cash = fin0.rebalance_cash_delta;
        let mut cum_net = fin0.attribution.hedge_net_pnl;
        let mut cum_lpnl = fin0.attribution.hedge_realized_cash_pnl;
        let mut cum_lcost = fin0.attribution.transaction_costs + fin0.attribution.roll_costs;

        for month in 1..=6u32 {
            let par = if month % 2 == 1 { &shock } else { &base };
            let m = mkt(month, Some(if month % 2 == 1 { -0.04 } else { 0.03 }), par);
            let step = book.settle_month(&cfg, m);
            let s = sig(
                -2_100_000.0 - 50_000.0 * month as f64,
                -5_200_000.0 - 100_000.0 * month as f64,
                mode,
                510_000.0 + 10_000.0 * month as f64,
            );
            let fin =
                book.finish_month_and_rebalance(&cfg, m, step, Some(s), s.target_reserve, 1_500.0);
            cum_cash += step.phase3_cash_delta + fin.rebalance_cash_delta;
            cum_net += fin.attribution.hedge_net_pnl;
            cum_lpnl += fin.attribution.hedge_realized_cash_pnl;
            cum_lcost += fin.attribution.transaction_costs + fin.attribution.roll_costs;
            assert!(((cum_cash + book.open_swap_mtm()) - cum_net).abs() < 1e-7);
            assert!(((cum_lpnl - cum_lcost) - cum_cash).abs() < 1e-7);
        }

        let summary = book.summary();
        let expected_reb = if freq == RebalanceFrequency::Monthly {
            7
        } else {
            3
        };
        assert_eq!(
            (summary.rebalanced_months, summary.skipped_rebalance_months),
            (expected_reb, 0)
        );
        assert!((summary.total_hedge_net_pnl - cum_net).abs() < 1e-7);
    }
}

#[test]
fn missing_greeks_halts_rebalance_and_null_ratios_are_zero_bookkeeping() {
    let curve = vec![(3, 0.03), (120, 0.04)];
    let (m0, m1) = (mkt(0, None, &curve), mkt(1, Some(-0.02), &curve));
    let s0 = sig(
        -1_000_000.0,
        -2_000_000.0,
        RateRhoMode::DiscountOnly,
        200_000.0,
    );

    let cfg = valid_hedge_cfg();
    let (mut book, _) =
        HedgeBookState::establish_inception(&cfg, HedgeGreekTarget::Cte70, m0, Some(s0), 200_000.0);
    let (init_fut, init_swap) = (book.futures.notional, book.swap.unwrap().notional);
    let step1 = book.settle_month(&cfg, m1);
    let fin1 = book.finish_month_and_rebalance(&cfg, m1, step1, None, 210_000.0, 0.0);
    assert!(!fin1.attribution.rebalanced && fin1.fallback_reason == Some("missing_greeks"));
    assert_eq!(
        (book.futures.notional, book.swap.unwrap().notional),
        (init_fut, init_swap)
    );
    assert_eq!(
        (book.skipped_rebalance_months, book.greeks_age_months),
        (1, 1)
    );

    let mut null_cfg = valid_hedge_cfg();
    null_cfg.target_delta_ratio = 0.0;
    null_cfg.target_rho_ratio = 0.0;
    let (mut nb, nf0) = HedgeBookState::establish_inception(
        &null_cfg,
        HedgeGreekTarget::Cte70,
        m0,
        Some(s0),
        200_000.0,
    );
    assert!(nb.swap.is_none() && nb.futures.notional == 0.0 && nf0.rebalance_cash_delta == 0.0);
    let ns1 = nb.settle_month(&null_cfg, m1);
    let nf1 = nb.finish_month_and_rebalance(&null_cfg, m1, ns1, Some(s0), 210_000.0, 0.0);
    assert_eq!(ns1.phase3_cash_delta, 0.0);
    assert_eq!(nf1.rebalance_cash_delta, 0.0);
    assert_eq!(nf1.attribution.hedge_net_pnl, 0.0);
    assert_eq!(nf1.attribution.hedge_realized_cash_pnl, 0.0);
    assert_eq!(
        nf1.attribution.transaction_costs + nf1.attribution.roll_costs,
        0.0
    );
}

#[test]
fn hedge_effectiveness_report_cte_monotonicity_and_no_vm21_labels() {
    let outcomes: Vec<ScenarioHedgeOutcome> = (1..=10)
        .map(|i| {
            let (u, h) = (i as f64 * 100_000.0, i as f64 * 30_000.0);
            ScenarioHedgeOutcome {
                unhedged_guarantee_cost_pv: u,
                hedged_guarantee_cost_pv: h,
                unhedged_terminal_surplus_change: -u,
                hedged_terminal_surplus_change: -h,
                total_transaction_costs: 2_000.0,
                total_roll_costs: 500.0,
                abs_basis_risk_residual: 15_000.0,
            }
        })
        .collect();
    let rep = |e| {
        HedgeEffectivenessReport::from_outcomes(HedgeGreekTarget::Cte70, "ag43_cte70", e, &outcomes)
    };
    let (r0, r05, r1) = (rep(0.0), rep(0.05), rep(1.0));
    assert!((r05.unhedged_guarantee_cost.cte70 - 900_000.0).abs() < 1e-6);
    assert!((r05.hedged_guarantee_cost.cte70 - 270_000.0).abs() < 1e-6);
    assert!((r0.error_factor_adjusted_cost.cte70 - 270_000.0).abs() < 1e-6);
    assert!((r05.error_factor_adjusted_cost.cte70 - 301_500.0).abs() < 1e-6);
    assert!((r1.error_factor_adjusted_cost.cte70 - 900_000.0).abs() < 1e-6);
    assert!((r05.hedge_effectiveness_ratio_cte70 - 0.70).abs() < 1e-9);

    let worse = vec![ScenarioHedgeOutcome {
        unhedged_guarantee_cost_pv: 100.0,
        hedged_guarantee_cost_pv: 150.0,
        ..Default::default()
    }];
    let rw =
        HedgeEffectivenessReport::from_outcomes(HedgeGreekTarget::Mean, "ag43_cte70", 0.5, &worse);
    assert!((rw.error_factor_adjusted_cost.cte70 - 150.0).abs() < 1e-9);

    let json = serde_json::to_string(&r05).unwrap().to_ascii_lowercase();
    assert!(!json.contains("vm21") && !json.contains("vm-21"));
}
