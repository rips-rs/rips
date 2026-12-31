//! Registered Index-Linked Annuity (RILA / NAIC ILVA) crediting strategies and
//! AG 54 Hypothetical Portfolio interim value (`spec/rila`, issue #158).
//!
//! Ported from JIPF's RILA implementation (`docs/rila.md`, `rila-v1.md`,
//! `rila-ag54-interim.md`, `rila-step-edge.md`):
//! - Four term-end payoff strategies (`BufferCap`, `FloorCap`, `BufferStep`,
//!   `BufferEdge`) that can pass negative index credits.
//! - Zero-dependency European Black–Scholes call, put, and cash-or-nothing
//!   binary call pricers (reusing `scenario::riskneutral::norm_cdf`).
//! - AG 54 Hypothetical Portfolio interim value (lifelib family-(a) closed-form
//!   implementation, not a regulatory filing certification).

use crate::error::{ActuarialError, ActuarialResult};
use crate::scenario::riskneutral::norm_cdf;

/// RILA term-end index crediting strategy (`spec/rila` REQ-101).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RilaStrategy {
    /// Upside capped at `cap` (or uncapped when `None`); downside absorbed by
    /// `buffer` (`b > 0`), loss beyond buffer passed to holder:
    /// - `R >= 0`: `min(R, c)` (or `R` if uncapped)
    /// - `R < 0`: `min(0, R + b)`
    BufferCap { cap: Option<f64>, buffer: f64 },
    /// Upside capped at `cap` (or uncapped when `None`); downside passed up to
    /// floor depth `floor` (`f > 0`):
    /// - `R >= 0`: `min(R, c)` (or `R` if uncapped)
    /// - `R < 0`: `max(-f, R)`
    FloorCap { cap: Option<f64>, floor: f64 },
    /// Fixed `step_rate` on any non-negative return (`R >= 0`, closed set);
    /// buffer downside `min(0, R + b)` for `R < 0`.
    BufferStep { step_rate: f64, buffer: f64 },
    /// Fixed `edge_rate` whenever return stays within the buffer (`R >= -b`,
    /// closed set); beyond the buffer (`R < -b`), loss is `R + b`.
    BufferEdge { edge_rate: f64, buffer: f64 },
}

impl RilaStrategy {
    /// Term-end credited rate `g` for realized index return `r` over the term.
    #[inline]
    pub fn credit_rate(self, r: f64) -> f64 {
        match self {
            Self::BufferCap { cap, buffer } => {
                if r >= 0.0 {
                    cap.map_or(r, |c| r.min(c))
                } else {
                    (r + buffer).min(0.0)
                }
            }
            Self::FloorCap { cap, floor } => {
                if r >= 0.0 {
                    cap.map_or(r, |c| r.min(c))
                } else {
                    r.max(-floor)
                }
            }
            Self::BufferStep { step_rate, buffer } => {
                if r >= 0.0 {
                    step_rate
                } else {
                    (r + buffer).min(0.0)
                }
            }
            Self::BufferEdge { edge_rate, buffer } => {
                if r >= -buffer {
                    edge_rate
                } else {
                    r + buffer
                }
            }
        }
    }

    /// Validate strategy parameters.
    pub fn validate(self, context: &str) -> ActuarialResult<()> {
        let bad = |msg: String| ActuarialError::Validation(format!("{context}: {msg}"));
        match self {
            Self::BufferCap { cap, buffer } => {
                if !buffer.is_finite() || buffer <= 0.0 || buffer > 1.0 {
                    return Err(bad(format!("RILA buffer {buffer} outside (0, 1]")));
                }
                if let Some(c) = cap
                    && (!c.is_finite() || c < 0.0)
                {
                    return Err(bad(format!("RILA cap {c} must be finite and >= 0")));
                }
            }
            Self::FloorCap { cap, floor } => {
                if !floor.is_finite() || floor <= 0.0 || floor > 1.0 {
                    return Err(bad(format!("RILA floor {floor} outside (0, 1]")));
                }
                if let Some(c) = cap
                    && (!c.is_finite() || c < 0.0)
                {
                    return Err(bad(format!("RILA cap {c} must be finite and >= 0")));
                }
            }
            Self::BufferStep { step_rate, buffer } => {
                if !buffer.is_finite() || buffer <= 0.0 || buffer > 1.0 {
                    return Err(bad(format!("RILA buffer {buffer} outside (0, 1]")));
                }
                if !step_rate.is_finite() || step_rate < 0.0 {
                    return Err(bad(format!(
                        "RILA step_rate {step_rate} must be finite and >= 0"
                    )));
                }
            }
            Self::BufferEdge { edge_rate, buffer } => {
                if !buffer.is_finite() || buffer <= 0.0 || buffer > 1.0 {
                    return Err(bad(format!("RILA buffer {buffer} outside (0, 1]")));
                }
                if !edge_rate.is_finite() || edge_rate < 0.0 {
                    return Err(bad(format!(
                        "RILA edge_rate {edge_rate} must be finite and >= 0"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// NAIC AG 54 Hypothetical Portfolio parameters (`spec/rila` REQ-104/105).
///
/// Uses flat Black–Scholes assumptions for deterministic/reproducible modeling
/// (lifelib / JIPF family-(a) implementation, not a filing certification).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ag54Params {
    /// Annualized implied volatility `sigma` (> 0).
    pub vol: f64,
    /// Continuous annual dividend yield `q_cc`.
    pub div_yield: f64,
    /// Default Market Value Rate `r` used when no dynamic market rate is
    /// supplied via [`crate::policy_month::deferred_annuity::CreditingTerms::IndexLinked`].
    pub mvr: f64,
    /// Trading cost factor `kappa` applied to `sum |option legs|` (default `0.001`).
    pub trading_cost_kappa: f64,
    /// Optional transfer-period window in months from term start during which
    /// mid-term interim value holds at `V = IA` (default `0`, off).
    pub transfer_period_months: u32,
}

impl Default for Ag54Params {
    fn default() -> Self {
        Self {
            vol: 0.15,
            div_yield: 0.0,
            mvr: 0.03,
            trading_cost_kappa: 0.001,
            transfer_period_months: 0,
        }
    }
}

impl Ag54Params {
    pub fn validate(self, context: &str) -> ActuarialResult<()> {
        let bad = |msg: String| ActuarialError::Validation(format!("{context}: {msg}"));
        if !self.vol.is_finite() || self.vol <= 0.0 {
            return Err(bad(format!(
                "AG 54 vol {} must be finite and > 0",
                self.vol
            )));
        }
        if !self.div_yield.is_finite() || self.div_yield < 0.0 {
            return Err(bad(format!(
                "AG 54 div_yield {} must be finite and >= 0",
                self.div_yield
            )));
        }
        if !self.mvr.is_finite() || self.mvr <= -1.0 {
            return Err(bad(format!(
                "AG 54 mvr {} must be finite and > -1",
                self.mvr
            )));
        }
        if !self.trading_cost_kappa.is_finite() || self.trading_cost_kappa < 0.0 {
            return Err(bad(format!(
                "AG 54 trading_cost_kappa {} must be finite and >= 0",
                self.trading_cost_kappa
            )));
        }
        Ok(())
    }
}

/// RILA index-linked crediting specification (`Crediting::IndexLinked`).
#[derive(Debug, Clone, PartialEq)]
pub struct RilaCrediting {
    pub strategy: RilaStrategy,
    /// Term length `N` in years (default `1`; e.g. `1`, `3`, `6`).
    pub term_years: u32,
    /// Optional Return-of-Premium death benefit floor (`default: true`).
    pub rop_death: bool,
    /// Maximum issue age eligible for ROP death benefit (`default: 80`).
    pub rop_max_age: u32,
    /// Optional AG 54 Hypothetical Portfolio interim value configuration.
    /// `None` = Book AV settlement (with optional Model #805 MGSV floor).
    pub ag54: Option<Ag54Params>,
    /// Deterministic per-term index returns (one entry per term; repeats last
    /// entry or `0.0` when exhausted). Overridden when a scenario path supplies
    /// monthly `AssetClass::Equity` returns.
    pub index_returns: Vec<f64>,
    /// Optional explicit deterministic monthly index returns for intra-term
    /// AG 54 index level evolution. When empty, intra-term monthly return is
    /// derived smoothly from the current term's annual return in `index_returns`.
    pub monthly_index_returns: Vec<f64>,
}

impl RilaCrediting {
    /// Term length in months (`12 * term_years`).
    #[inline]
    pub const fn term_months(&self) -> u32 {
        self.term_years * 12
    }

    /// Deterministic term return for 0-based `term_index`.
    #[inline]
    pub fn deterministic_term_return(&self, term_index: u32) -> f64 {
        if self.index_returns.is_empty() {
            return 0.0;
        }
        let idx = (term_index as usize).min(self.index_returns.len() - 1);
        self.index_returns[idx]
    }

    /// Deterministic monthly index return for 1-based `policy_month` and
    /// 0-based `term_index`.
    #[inline]
    pub fn deterministic_monthly_return(&self, policy_month: u32, term_index: u32) -> f64 {
        if !self.monthly_index_returns.is_empty() {
            let idx =
                (policy_month.saturating_sub(1) as usize).min(self.monthly_index_returns.len() - 1);
            return self.monthly_index_returns[idx];
        }
        let r_term = self.deterministic_term_return(term_index);
        let n = self.term_months().max(1) as f64;
        if r_term <= -1.0 {
            -1.0
        } else {
            crate::common::det_math::pow(1.0 + r_term, 1.0 / n) - 1.0
        }
    }

    pub fn validate(&self, context: &str) -> ActuarialResult<()> {
        let bad = |msg: String| ActuarialError::Validation(format!("{context}: {msg}"));
        if self.term_years == 0 {
            return Err(bad("RILA term_years must be >= 1".into()));
        }
        self.strategy.validate(context)?;
        if let Some(ag54) = self.ag54 {
            ag54.validate(context)?;
        }
        if let Some(&r) = self.index_returns.iter().find(|r| !r.is_finite()) {
            return Err(bad(format!("non-finite RILA index_return {r}")));
        }
        if let Some(&r) = self.monthly_index_returns.iter().find(|r| !r.is_finite()) {
            return Err(bad(format!("non-finite RILA monthly_index_return {r}")));
        }
        Ok(())
    }
}

/// European Black–Scholes call price with continuous dividend yield `q`.
#[inline]
pub fn bs_call(s: f64, k: f64, tau: f64, r: f64, q: f64, sigma: f64) -> f64 {
    if k <= 0.0 {
        return (s * crate::common::det_math::exp(-q * tau.max(0.0))).max(0.0);
    }
    if tau <= 0.0 || sigma <= 0.0 || s <= 0.0 {
        let t = tau.max(0.0);
        return (s * crate::common::det_math::exp(-q * t)
            - k * crate::common::det_math::exp(-r * t))
        .max(0.0);
    }
    let sqrt_t = tau.sqrt();
    let d1 = (crate::common::det_math::ln(s / k) + (r - q + 0.5 * sigma * sigma) * tau)
        / (sigma * sqrt_t);
    let d2 = d1 - sigma * sqrt_t;
    (s * crate::common::det_math::exp(-q * tau) * norm_cdf(d1)
        - k * crate::common::det_math::exp(-r * tau) * norm_cdf(d2))
    .max(0.0)
}

/// European Black–Scholes put price with continuous dividend yield `q`.
#[inline]
pub fn bs_put(s: f64, k: f64, tau: f64, r: f64, q: f64, sigma: f64) -> f64 {
    if k <= 0.0 {
        return 0.0;
    }
    if tau <= 0.0 || sigma <= 0.0 || s <= 0.0 {
        let t = tau.max(0.0);
        return (k * crate::common::det_math::exp(-r * t)
            - s * crate::common::det_math::exp(-q * t))
        .max(0.0);
    }
    let sqrt_t = tau.sqrt();
    let d1 = (crate::common::det_math::ln(s / k) + (r - q + 0.5 * sigma * sigma) * tau)
        / (sigma * sqrt_t);
    let d2 = d1 - sigma * sqrt_t;
    (k * crate::common::det_math::exp(-r * tau) * norm_cdf(-d2)
        - s * crate::common::det_math::exp(-q * tau) * norm_cdf(-d1))
    .max(0.0)
}

/// European cash-or-nothing binary call paying `1.0` at maturity if `S_T >= K`
/// (closed set at `tau <= 0`, matching `spec/rila` REQ-104).
#[inline]
pub fn bs_binary_call(s: f64, k: f64, tau: f64, r: f64, q: f64, sigma: f64) -> f64 {
    if tau <= 0.0 || sigma <= 0.0 {
        return if s >= k { 1.0 } else { 0.0 };
    }
    if s <= 0.0 {
        return if k <= 0.0 {
            crate::common::det_math::exp(-r * tau)
        } else {
            0.0
        };
    }
    if k <= 0.0 {
        return crate::common::det_math::exp(-r * tau);
    }
    let sqrt_t = tau.sqrt();
    let d2 = (crate::common::det_math::ln(s / k) + (r - q - 0.5 * sigma * sigma) * tau)
        / (sigma * sqrt_t);
    crate::common::det_math::exp(-r * tau) * norm_cdf(d2)
}

/// AG 54 family-(a) Derivative Asset Proxy per unit notional `Pi(I, tau)` and
/// trading-cost leg sum `sum |option legs| / I_s`.
pub fn derivative_proxy(
    strategy: RilaStrategy,
    index_level: f64,
    term_start_level: f64,
    tau: f64,
    ag54: Ag54Params,
) -> (f64, f64) {
    if term_start_level <= 0.0 {
        return (0.0, 0.0);
    }
    let s = index_level;
    let i_s = term_start_level;
    let r = ag54.mvr;
    let q = ag54.div_yield;
    let sig = ag54.vol;

    match strategy {
        RilaStrategy::BufferCap { cap, buffer } => {
            let c_atm = bs_call(s, i_s, tau, r, q, sig);
            let c_cap = cap.map_or(0.0, |c| bs_call(s, i_s * (1.0 + c), tau, r, q, sig));
            let p_buf = bs_put(s, i_s * (1.0 - buffer), tau, r, q, sig);
            let pi = (c_atm - c_cap - p_buf) / i_s;
            let legs = (c_atm.abs() + c_cap.abs() + p_buf.abs()) / i_s;
            (pi, legs)
        }
        RilaStrategy::FloorCap { cap, floor } => {
            let c_atm = bs_call(s, i_s, tau, r, q, sig);
            let c_cap = cap.map_or(0.0, |c| bs_call(s, i_s * (1.0 + c), tau, r, q, sig));
            let p_atm = bs_put(s, i_s, tau, r, q, sig);
            let p_flr = bs_put(s, i_s * (1.0 - floor), tau, r, q, sig);
            let pi = (c_atm - c_cap - p_atm + p_flr) / i_s;
            let legs = (c_atm.abs() + c_cap.abs() + p_atm.abs() + p_flr.abs()) / i_s;
            (pi, legs)
        }
        RilaStrategy::BufferStep { step_rate, buffer } => {
            let q_step = step_rate * i_s * bs_binary_call(s, i_s, tau, r, q, sig);
            let p_buf = bs_put(s, i_s * (1.0 - buffer), tau, r, q, sig);
            let pi = (q_step - p_buf) / i_s;
            let legs = (q_step.abs() + p_buf.abs()) / i_s;
            (pi, legs)
        }
        RilaStrategy::BufferEdge { edge_rate, buffer } => {
            let k_buf = i_s * (1.0 - buffer);
            let q_edge = edge_rate * i_s * bs_binary_call(s, k_buf, tau, r, q, sig);
            let p_buf = bs_put(s, k_buf, tau, r, q, sig);
            let pi = (q_edge - p_buf) / i_s;
            let legs = (q_edge.abs() + p_buf.abs()) / i_s;
            (pi, legs)
        }
    }
}

/// AG 54 Hypothetical Portfolio interim value `V(t) = max(F(t) + D(t) - TC(t), 0)`
/// (`spec/rila` REQ-104/105).
///
/// - At `months_elapsed == 0` (`tau == T`), `F + D == IA` exactly (when `mvr_0 == mvr_t`).
/// - At `months_elapsed >= term_months` (`tau == 0`), `TC == 0` and `V == IA * (1 + g)`.
/// - When `ag54.transfer_period_months > 0` and `0 < months_elapsed <= transfer_period_months`
///   and `months_elapsed < term_months`, returns `ia` (Transfer Period stub).
#[allow(clippy::too_many_arguments)]
pub fn ag54_interim_value(
    strategy: RilaStrategy,
    ia: f64,
    initial_beta: f64,
    index_level: f64,
    term_start_level: f64,
    months_elapsed: u32,
    term_months: u32,
    mvr_0: f64,
    mvr_t: f64,
    ag54: Ag54Params,
) -> f64 {
    if ia <= 0.0 || term_months == 0 {
        return 0.0;
    }
    if ag54.transfer_period_months > 0
        && months_elapsed > 0
        && months_elapsed <= ag54.transfer_period_months
        && months_elapsed < term_months
    {
        return ia;
    }
    let remaining_months = term_months.saturating_sub(months_elapsed);
    let tau = f64::from(remaining_months) / 12.0;
    let term_years = f64::from(term_months) / 12.0;

    let b_t = initial_beta * ia * (tau / term_years);
    let rate_factor = if (mvr_0 - mvr_t).abs() < 1e-15 || tau <= 0.0 {
        1.0
    } else {
        crate::common::det_math::pow((1.0 + mvr_0) / (1.0 + mvr_t), tau)
    };
    let f_t = (ia - b_t) * rate_factor;
    let (pi, legs) = derivative_proxy(strategy, index_level, term_start_level, tau, ag54);
    let d_t = ia * pi;
    let tc_t = if tau <= 0.0 {
        0.0
    } else {
        ag54.trading_cost_kappa * ia * legs
    };
    (f_t + d_t - tc_t).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifelib_jipf_golden_payoff_table() {
        let buf_cap = RilaStrategy::BufferCap {
            cap: Some(0.12),
            buffer: 0.10,
        };
        assert!((buf_cap.credit_rate(0.20) - 0.12).abs() < 1e-12);
        assert!((buf_cap.credit_rate(0.08) - 0.08).abs() < 1e-12);
        assert!((buf_cap.credit_rate(-0.05) - 0.00).abs() < 1e-12);
        assert!((buf_cap.credit_rate(-0.15) - (-0.05)).abs() < 1e-12);

        let flr_cap = RilaStrategy::FloorCap {
            cap: Some(0.12),
            floor: 0.10,
        };
        assert!((flr_cap.credit_rate(0.20) - 0.12).abs() < 1e-12);
        assert!((flr_cap.credit_rate(-0.05) - (-0.05)).abs() < 1e-12);
        assert!((flr_cap.credit_rate(-0.25) - (-0.10)).abs() < 1e-12);

        let buf_step = RilaStrategy::BufferStep {
            step_rate: 0.08,
            buffer: 0.10,
        };
        assert!((buf_step.credit_rate(0.20) - 0.08).abs() < 1e-12);
        assert!((buf_step.credit_rate(0.00) - 0.08).abs() < 1e-12);
        assert!((buf_step.credit_rate(-0.05) - 0.00).abs() < 1e-12);
        assert!((buf_step.credit_rate(-0.15) - (-0.05)).abs() < 1e-12);

        let buf_edge = RilaStrategy::BufferEdge {
            edge_rate: 0.06,
            buffer: 0.10,
        };
        assert!((buf_edge.credit_rate(0.20) - 0.06).abs() < 1e-12);
        assert!((buf_edge.credit_rate(-0.10) - 0.06).abs() < 1e-12);
        assert!((buf_edge.credit_rate(-0.15) - (-0.05)).abs() < 1e-12);
    }

    #[test]
    fn ag54_boundary_identities_hold_for_all_four_strategies() {
        let ag54 = Ag54Params {
            vol: 0.18,
            div_yield: 0.015,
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
                cap: Some(0.12),
                floor: 0.10,
            },
            RilaStrategy::BufferStep {
                step_rate: 0.08,
                buffer: 0.10,
            },
            RilaStrategy::BufferEdge {
                edge_rate: 0.06,
                buffer: 0.10,
            },
        ];
        let ia = 100_000.0;
        let i_s = 100.0;
        let term_months = 12;

        for strategy in strategies {
            let (beta, _) = derivative_proxy(strategy, i_s, i_s, 1.0, ag54);

            // Term start (tau = T, zero trading cost check): F + D == IA exactly.
            let ag54_no_tc = Ag54Params {
                trading_cost_kappa: 0.0,
                ..ag54
            };
            let v_start = ag54_interim_value(
                strategy,
                ia,
                beta,
                i_s,
                i_s,
                0,
                term_months,
                ag54.mvr,
                ag54.mvr,
                ag54_no_tc,
            );
            assert!(
                (v_start - ia).abs() < 1e-9,
                "{strategy:?} term-start F+D={v_start} != IA={ia}"
            );

            // Term end (tau = 0): TC = 0 and V == IA * (1 + g) across all return regimes.
            for r in [-0.25, -0.15, -0.10, -0.05, 0.0, 0.08, 0.20] {
                let i_t = i_s * (1.0 + r);
                let v_end = ag54_interim_value(
                    strategy,
                    ia,
                    beta,
                    i_t,
                    i_s,
                    term_months,
                    term_months,
                    ag54.mvr,
                    ag54.mvr,
                    ag54,
                );
                let expected = (ia * (1.0 + strategy.credit_rate(r))).max(0.0);
                assert!(
                    (v_end - expected).abs() < 1e-9,
                    "{strategy:?} r={r}: term-end V={v_end} != expected {expected}"
                );
            }
        }
    }
}
