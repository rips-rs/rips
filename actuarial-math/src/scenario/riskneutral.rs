//! Risk-neutral / market-consistent pricing & validation (esg-risk-neutral S6).
//!
//! Pure-math utilities that consume generated **Q-measure** scenarios (see
//! [`super::config::Measure::RiskNeutral`]) to validate market-consistency and
//! price simple instruments:
//!
//! - **Martingale tests** — the equity index discounted at the risk-free rate is
//!   a martingale (`E^Q[DF·S_T/S_0] = 1`); discounted zero-coupon bonds reprice
//!   the initial curve (`E^Q[DF(T)] = P(0,T)`, added in a later PR).
//! - **Equity options** — an in-crate Black-Scholes European pricer and a
//!   Monte-Carlo pricer over the scenarios; for a flat-rate GBM Q-batch they
//!   agree within Monte-Carlo error.
//! - **Calibration** — `calibrate_equity_vol` bisects the Black-Scholes price to a
//!   target (single strike/maturity).
//!
//! # Scope (scaffold boundary)
//!
//! This is a market-consistent **scaffold**, not a production calibration engine:
//!
//! - **Rate dynamics are unchanged between `P` and `Q`.** The CIR factor SDE is
//!   the same under both measures; the `Q` mode reinterprets the CIR params as
//!   risk-neutral (the user calibrates them to reprice the curve). A genuine
//!   market-price-of-risk `P↔Q` drift transform is **out of scope**;
//!   [`bond_martingale_test`] is the consistency check that the simulated
//!   discount factors reprice the (analytic CIR or market) curve.
//! - **Q-equity is GBM-only** (the equity drift becomes the risk-free rate);
//!   RegimeSwitching / StochasticVolJumps under `Q` are rejected at validation.
//! - **Calibration is single-point** ([`calibrate_equity_vol`]), not a vol surface.
//!
//! The martingale tests are the market-consistency evidence.

use super::cir::{self, CirFactor};
use super::config::ScenarioConfig;
use super::generator::{GeneratedMonth, GeneratedScenario};

/// Monthly timestep in years.
const DT: f64 = 1.0 / 12.0;

/// A martingale / repricing diagnostic: an `empirical` Monte-Carlo estimate
/// against a `target`, with the relative error.
#[derive(Debug, Clone)]
pub struct MartingaleReport {
    /// What was tested (`"equity"` or a bond tenor label).
    pub label: String,
    /// The theoretical target (1.0 for equity; `P(0,T)` for a bond).
    pub target: f64,
    /// The Monte-Carlo estimate over the scenarios.
    pub empirical: f64,
    /// `|empirical − target| / |target|`.
    pub rel_error: f64,
}

impl MartingaleReport {
    fn new(label: impl Into<String>, target: f64, empirical: f64) -> Self {
        let rel_error = if target != 0.0 {
            (empirical - target).abs() / target.abs()
        } else {
            (empirical - target).abs()
        };
        Self {
            label: label.into(),
            target,
            empirical,
            rel_error,
        }
    }
}

/// European option type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionKind {
    /// Call (right to buy).
    Call,
    /// Put (right to sell).
    Put,
}

/// Standard-normal CDF via the Abramowitz-Stegun 7.1.26 `erf` approximation
/// (in-crate, no dependency; |error| < 1.5e-7).
pub fn norm_cdf(x: f64) -> f64 {
    0.5 * (1.0 + erf(x / std::f64::consts::SQRT_2))
}

fn erf(x: f64) -> f64 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let x = x.abs();
    let t = 1.0 / (1.0 + 0.3275911 * x);
    let y = 1.0
        - (((((1.061405429 * t - 1.453152027) * t) + 1.421413741) * t - 0.284496736) * t
            + 0.254829592)
            * t
            * crate::common::det_math::exp(-x * x);
    sign * y
}

/// Black-Scholes European call price (continuous risk-free rate `r`, no dividend).
#[inline]
pub fn bs_call_price(s0: f64, k: f64, r: f64, sigma: f64, t: f64) -> f64 {
    crate::annuity::rila::bs_call(s0, k, t, r, 0.0, sigma)
}

/// Black-Scholes European put price (via put-call parity).
pub fn bs_put_price(s0: f64, k: f64, r: f64, sigma: f64, t: f64) -> f64 {
    bs_call_price(s0, k, r, sigma, t) - s0 + k * crate::common::det_math::exp(-r * t)
}

/// The discounted terminal equity index `(S_T/S_0, DF_T)` over the first
/// `horizon` months of a scenario (`S_0 = 1`). `None` if `horizon == 0`, the
/// scenario is shorter than `horizon`, any month lacks an `equity_return`, or
/// any input is non-finite. `DF_T = exp(−Σ r_u·dt)`; `S_T = ∏(1 + equity_return_u)`.
fn terminal_index_and_df(scn: &GeneratedScenario, horizon: usize) -> Option<(f64, f64)> {
    if horizon == 0 || scn.months.len() < horizon {
        return None;
    }
    let mut s = 1.0;
    let mut rate_sum = 0.0;
    for m in &scn.months[..horizon] {
        let er = m.equity_return?;
        if !er.is_finite() || !m.risk_free_rate.is_finite() {
            return None;
        }
        s *= 1.0 + er;
        rate_sum += m.risk_free_rate * DT;
    }
    Some((s, crate::common::det_math::exp(-rate_sum)))
}

/// Equity martingale test (esg-risk-neutral REQ-010): the mean of the discounted
/// terminal equity index over the scenarios, against the target `1.0`. The
/// horizon is the (common) scenario length. Returns `empirical = NaN` if no
/// scenario carries a complete finite equity path.
pub fn equity_martingale_test(scenarios: &[GeneratedScenario]) -> MartingaleReport {
    let horizon = scenarios.first().map(|s| s.months.len()).unwrap_or(0);
    let mut sum = 0.0;
    let mut n = 0u64;
    for s in scenarios {
        if let Some((st, df)) = terminal_index_and_df(s, horizon) {
            sum += df * st;
            n += 1;
        }
    }
    let empirical = if n > 0 { sum / n as f64 } else { f64::NAN };
    MartingaleReport::new("equity", 1.0, empirical)
}

/// Monte-Carlo price of a European equity option over the scenarios
/// (esg-risk-neutral REQ-021): the mean discounted payoff at `maturity_months`,
/// with `S_0 = 1` (express `strike` relative to the initial index). Returns
/// `NaN` when no valid scenario reaches `maturity_months`.
pub fn mc_equity_option_price(
    scenarios: &[GeneratedScenario],
    strike: f64,
    maturity_months: usize,
    kind: OptionKind,
) -> f64 {
    if !strike.is_finite() {
        return f64::NAN;
    }
    let mut sum = 0.0;
    let mut n = 0u64;
    for s in scenarios {
        if let Some((st, df)) = terminal_index_and_df(s, maturity_months) {
            let payoff = match kind {
                OptionKind::Call => (st - strike).max(0.0),
                OptionKind::Put => (strike - st).max(0.0),
            };
            sum += df * payoff;
            n += 1;
        }
    }
    if n > 0 { sum / n as f64 } else { f64::NAN }
}

/// The **continuous** instantaneous short rate for a month — the sum of the CIR
/// factors. (`GeneratedMonth.risk_free_rate` is the *effective* rate
/// `exp(continuous) − 1`; the analytic CIR bond price discounts the continuous
/// rate, so the martingale test must use this.)
fn continuous_short_rate(m: &GeneratedMonth) -> f64 {
    m.factor_values.iter().sum()
}

/// Bond martingale / curve-repricing test (esg-risk-neutral REQ-011): for each
/// target `(tenor_months, P(0,T))`, the mean over scenarios of the empirical
/// discount factor `exp(−Σ_{m<T} r_m·dt)` (continuous short rate) against the
/// target zero-coupon bond price, with the relative error. Under a consistent
/// `Q` simulation the empirical discounted ZCB reprices the curve within
/// Monte-Carlo + Euler-discretization error. Returns `empirical = NaN` if no
/// scenario reaches `tenor_months`.
pub fn bond_martingale_test(
    scenarios: &[GeneratedScenario],
    targets: &[(u32, f64)],
) -> Vec<MartingaleReport> {
    targets
        .iter()
        .map(|&(tenor, target)| {
            let horizon = tenor as usize;
            let mut sum = 0.0;
            let mut n = 0u64;
            for s in scenarios {
                if horizon > 0 && s.months.len() >= horizon {
                    let rate_sum: f64 = s.months[..horizon]
                        .iter()
                        .map(|m| continuous_short_rate(m) * DT)
                        .sum();
                    if rate_sum.is_finite() {
                        sum += crate::common::det_math::exp(-rate_sum);
                        n += 1;
                    }
                }
            }
            let empirical = if n > 0 { sum / n as f64 } else { f64::NAN };
            MartingaleReport::new(format!("bond_{tenor}m"), target, empirical)
        })
        .collect()
}

/// Analytic CIR zero-coupon bond prices `P(0,T)` from a config's initial factors
/// (esg-risk-neutral REQ-011) — the default targets for [`bond_martingale_test`]
/// (the model repricing itself). Pass caller-supplied `(tenor, price)` targets
/// instead to validate against a market curve (S1).
pub fn cir_zcb_prices(config: &ScenarioConfig, tenors: &[u32]) -> Vec<(u32, f64)> {
    let factors = [
        CirFactor::from(&config.factors[0]),
        CirFactor::from(&config.factors[1]),
        CirFactor::from(&config.factors[2]),
    ];
    tenors
        .iter()
        .map(|&t| {
            (
                t,
                cir::total_bond_price(&factors, &config.initial_factors, t as f64 / 12.0),
            )
        })
        .collect()
}

/// Black-76 European **payer** swaption price (esg-risk-neutral REQ-030).
/// `forward` is the forward swap rate, `strike` the fixed rate, `sigma` the
/// (lognormal) swap-rate volatility, `expiry` the option expiry in years, and
/// `annuity` the PV of the swap's fixed leg (level / PVBP).
pub fn black_swaption_price(
    forward: f64,
    strike: f64,
    sigma: f64,
    expiry: f64,
    annuity: f64,
) -> f64 {
    if expiry <= 0.0 || sigma <= 0.0 || forward <= 0.0 || strike <= 0.0 {
        return annuity * (forward - strike).max(0.0);
    }
    let sqrt_t = expiry.sqrt();
    let d1 = (crate::common::det_math::ln(forward / strike) + 0.5 * sigma * sigma * expiry)
        / (sigma * sqrt_t);
    let d2 = d1 - sigma * sqrt_t;
    annuity * (forward * norm_cdf(d1) - strike * norm_cdf(d2))
}

/// Monte-Carlo price of a European **payer** swaption over the scenarios
/// (esg-risk-neutral REQ-031). At `expiry_months`, each path's yield curve gives
/// the forward swap rate and annuity of a swap of `tenor_months` (annual fixed
/// payments); the payer payoff `annuity·max(S − strike, 0)` is discounted to today
/// by that path's discount factor and averaged. Swap discounting uses the curve's
/// annual-effective rates; the time-0 discount uses the continuous short rate
/// (consistent with [`bond_martingale_test`]).
pub fn mc_swaption_price(
    scenarios: &[GeneratedScenario],
    expiry_months: u32,
    tenor_months: u32,
    strike: f64,
) -> f64 {
    let exp_idx = expiry_months as usize;
    if !strike.is_finite() {
        return f64::NAN;
    }
    if exp_idx == 0 || tenor_months == 0 {
        return 0.0;
    }
    let n_pay = (tenor_months / 12) as usize;
    if n_pay == 0 {
        return f64::NAN;
    }
    let mut sum = 0.0;
    let mut n = 0u64;
    for s in scenarios {
        if s.months.len() < exp_idx {
            continue;
        }
        let curve = &s.months[exp_idx - 1].yield_curve;
        if curve.is_empty() {
            continue;
        }
        // Fixed-leg annuity + final discount factor, from the expiry curve.
        let mut annuity = 0.0;
        let mut last_df = 1.0;
        for i in 1..=n_pay {
            let y = crate::interest::interpolate_linear_months(curve, ((i as u32) * 12) as f64)
                .unwrap_or(0.0);
            let df = crate::common::det_math::pow(1.0 + y, -(i as f64));
            annuity += df;
            last_df = df;
        }
        if !annuity.is_finite() || annuity <= 0.0 || !last_df.is_finite() {
            continue;
        }
        let forward = (1.0 - last_df) / annuity;
        let payoff = annuity * (forward - strike).max(0.0);
        let rate_sum: f64 = s.months[..exp_idx]
            .iter()
            .map(|m| continuous_short_rate(m) * DT)
            .sum();
        if rate_sum.is_finite() {
            sum += crate::common::det_math::exp(-rate_sum) * payoff;
            n += 1;
        }
    }
    if n > 0 { sum / n as f64 } else { f64::NAN }
}

/// Calibrate the Black-Scholes volatility that reproduces `target_price` for a
/// single European option (esg-risk-neutral REQ-023). Bisection on `[1e-4, 5.0]`
/// (BS price is monotone increasing in `sigma`); deterministic, ~1e-7 precision.
/// Returns `NaN` when inputs are invalid or `target_price` is outside the
/// `[sigma = 1e-4, sigma = 5.0]` price bracket.
pub fn calibrate_equity_vol(
    target_price: f64,
    s0: f64,
    k: f64,
    r: f64,
    t: f64,
    kind: OptionKind,
) -> f64 {
    if !target_price.is_finite()
        || !s0.is_finite()
        || !k.is_finite()
        || !r.is_finite()
        || !t.is_finite()
        || s0 <= 0.0
        || k <= 0.0
        || t <= 0.0
    {
        return f64::NAN;
    }
    let price = |sigma: f64| match kind {
        OptionKind::Call => bs_call_price(s0, k, r, sigma, t),
        OptionKind::Put => bs_put_price(s0, k, r, sigma, t),
    };
    let (mut lo, mut hi) = (1e-4, 5.0);
    let p_lo = price(lo);
    let p_hi = price(hi);
    if target_price < p_lo || target_price > p_hi {
        return f64::NAN;
    }
    for _ in 0..100 {
        let mid = 0.5 * (lo + hi);
        if price(mid) < target_price {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_cdf_accuracy() {
        assert!((norm_cdf(0.0) - 0.5).abs() < 1e-9);
        // Symmetry: Φ(−x) = 1 − Φ(x).
        for x in [0.3, 1.0, 1.96, 2.5] {
            assert!((norm_cdf(-x) - (1.0 - norm_cdf(x))).abs() < 1e-6);
        }
        // Known value: Φ(1.96) ≈ 0.975.
        assert!((norm_cdf(1.96) - 0.975).abs() < 1e-3);
        assert!(norm_cdf(6.0) > 0.999999);
    }

    #[test]
    fn put_call_parity_holds() {
        let (s0, k, r, sigma, t) = (1.0, 1.05, 0.03, 0.2, 1.0);
        let c = bs_call_price(s0, k, r, sigma, t);
        let p = bs_put_price(s0, k, r, sigma, t);
        // c − p = s0 − k·e^{−rt}
        assert!((c - p - (s0 - k * (-r * t).exp())).abs() < 1e-12);
    }

    #[test]
    fn black_swaption_monotone_and_positive() {
        let (f, k, expiry, annuity) = (0.04, 0.04, 2.0, 3.8);
        let lo = black_swaption_price(f, k, 0.10, expiry, annuity);
        let hi = black_swaption_price(f, k, 0.30, expiry, annuity);
        assert!(lo > 0.0, "ATM payer swaption has positive time value");
        assert!(hi > lo, "swaption price increases in vol: {lo} → {hi}");
        // σ → 0 ATM ⇒ zero intrinsic.
        assert!(black_swaption_price(f, k, 0.0, expiry, annuity).abs() < 1e-12);
        // In-the-money intrinsic floor (low vol).
        let itm = black_swaption_price(0.05, 0.04, 1e-6, expiry, annuity);
        assert!((itm - annuity * 0.01).abs() < 1e-6);
    }

    #[test]
    fn calibrate_equity_vol_recovers_known_vol() {
        let (s0, k, r, t) = (1.0, 1.0, 0.02, 1.0);
        let true_vol = 0.23;
        let target = bs_call_price(s0, k, r, true_vol, t);
        let recovered = calibrate_equity_vol(target, s0, k, r, t, OptionKind::Call);
        assert!(
            (recovered - true_vol).abs() < 1e-5,
            "recovered {recovered} vs true {true_vol}"
        );

        // Unbracketed or invalid targets return NaN instead of silently clamping.
        assert!(calibrate_equity_vol(-0.01, s0, k, r, t, OptionKind::Call).is_nan());
        assert!(calibrate_equity_vol(2.0, s0, k, r, t, OptionKind::Call).is_nan());
        assert!(calibrate_equity_vol(f64::NAN, s0, k, r, t, OptionKind::Call).is_nan());
    }

    #[test]
    fn martingale_and_mc_pricers_return_nan_on_empty_or_incomplete_scenarios() {
        assert!(equity_martingale_test(&[]).empirical.is_nan());
        assert!(mc_equity_option_price(&[], 1.0, 12, OptionKind::Call).is_nan());
        assert!(mc_swaption_price(&[], 12, 60, 0.03).is_nan());
        assert_eq!(mc_swaption_price(&[], 12, 0, 0.03), 0.0);
        let bond = bond_martingale_test(&[], &[(12, 0.97)]);
        assert!(bond[0].empirical.is_nan());
        assert!(bond[0].rel_error.is_nan());
    }
}
