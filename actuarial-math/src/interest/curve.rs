//! Spot-rate (zero-coupon) curve for discounting cash flows on inner-loop
//! valuation bases.
//!
//! This module is the pure-math substrate for spot-rate-curve discounting
//! (spec: `spec/spot-rate-discount/`). It provides:
//!
//! - [`SpotCurve`] — a zero-coupon curve with log-linear interpolation on
//!   discount factors and flat extrapolation past the last node.
//! - [`bootstrap_par_to_spot`] — converts a par yield curve to zero/spot rates
//!   via the recursive par-bond bootstrap (configurable coupon frequency).
//! - [`SpotCurveJacobian`] / [`bootstrap_par_to_spot_jacobian`] — single-pass
//!   forward-mode AD par-to-spot bootstrap returning exact discount factors and
//!   per-par-tenor partial derivatives `∂DF(t)/∂y_k` (`spec/pathwise-ad-greeks`).
//! - [`DiscountSource`] — the resolved per-valuation-step discount input passed
//!   into `compute_cash_flow_prospective`; its `Flat` variant is bit-identical
//!   to the pre-feature scalar discounting path.
//!
//! # Shared substrate
//!
//! `insurance-core`'s `YieldCurve` wraps [`SpotCurve`] directly so both crates
//! share one log-linear discount-factor implementation. Linear curve
//! interpolation across `actuarial-math`, `flexible-engine`, and
//! `insurance-core` likewise delegates to [`interpolate_linear_indexed`],
//! [`interpolate_linear_months`], and [`interpolate_linear_f64`].
//!
//! # Compounding convention
//!
//! Stored rates are **annual effective**: `DF(t) = (1 + rate)^(-t/12)`. The
//! par-bond bootstrap is inherently a periodic (nominal) calculation, so a flat
//! *par* curve at nominal rate `c` (coupon frequency `f`) bootstraps to a flat
//! *spot* curve at the annual-effective equivalent `(1 + c/f)^f − 1` — equal to
//! `c` only when `f == 1`. This is correct bond math: the discount factors are
//! the par-bond DFs regardless of how the rate is labelled.

use serde::{Deserialize, Serialize};

use crate::ad::{Dual, DualScalar};
use crate::error::{ActuarialError, ActuarialResult};

/// A spot-rate (zero-coupon) curve defined by annual effective rates at
/// discrete tenors.
///
/// Tenors are in months; rates are annual effective.
///
/// # Interpolation
///
/// Between defined nodes: log-linear interpolation on discount factors
/// (standard market practice — produces smooth forward rates). Linear in
/// `ln(DF)` space:
///
/// ```text
/// alpha = (t - t1) / (t2 - t1)            // in years
/// ln_DF = ln_DF1 + alpha * (ln_DF2 - ln_DF1)
/// DF(t) = exp(ln_DF)
/// ```
///
/// # Extrapolation
///
/// Flat beyond the shortest and longest node — the nearest node's rate is held
/// constant. This implements "hold the rate constant past the last treasury
/// data point (20/30 years)".
///
/// # Discount factor
///
/// `DF(t) = (1 + spot_rate)^(-t / 12)`, with `DF(0) = 1`. Rates are **not
/// floored**: at a negative spot rate this yields `DF > 1`, which is correct (a
/// negative-rate zero-coupon bond trades above par). This matters for the
/// negative-rate-capable curve builders (Smith-Wilson, NS/NSS) in
/// [`super::smith_wilson`] / [`super::nelson_siegel`] (esg-curve-construction S1).
#[derive(Debug, Clone)]
pub struct SpotCurve {
    /// Sorted `(tenor_months, annual_spot_rate)` pairs.
    nodes: Vec<(u32, f64)>,
    /// Precomputed `ln(1 + r_i)` per node (eliminates `ln()` on every lookup).
    ln_one_plus_r: Vec<f64>,
    /// Precomputed `ln(DF_i) = -(t_i / 12) * ln(1 + r_i)` per node.
    ln_dfs: Vec<f64>,
}

impl SpotCurve {
    /// Construct from `(tenor_months, annual_spot_rate)` pairs. Nodes are
    /// sorted by tenor on construction.
    pub fn new(mut nodes: Vec<(u32, f64)>) -> Self {
        nodes.sort_by_key(|&(t, _)| t);
        let mut ln_one_plus_r = Vec::with_capacity(nodes.len());
        let mut ln_dfs = Vec::with_capacity(nodes.len());
        for &(t, r) in &nodes {
            let l = crate::common::det_math::ln(1.0 + r);
            ln_one_plus_r.push(l);
            ln_dfs.push(-(t as f64 / 12.0) * l);
        }
        Self {
            nodes,
            ln_one_plus_r,
            ln_dfs,
        }
    }

    /// The underlying sorted `(tenor_months, annual_spot_rate)` nodes, for
    /// inspection and audit.
    pub fn nodes(&self) -> &[(u32, f64)] {
        &self.nodes
    }

    /// Precondition: `self.nodes` is non-empty and `tenor_months > 0`.
    #[inline]
    fn ln_discount_factor(&self, tenor_months: u32) -> f64 {
        let tf = tenor_months as f64 / 12.0;
        if tenor_months <= self.nodes[0].0 {
            return -tf * self.ln_one_plus_r[0];
        }
        let last = self.nodes.len() - 1;
        if tenor_months >= self.nodes[last].0 {
            return -tf * self.ln_one_plus_r[last];
        }
        let upper = self.nodes.partition_point(|&(t, _)| t < tenor_months);
        if self.nodes[upper].0 == tenor_months {
            return self.ln_dfs[upper];
        }
        let t1 = self.nodes[upper - 1].0 as f64;
        let t2 = self.nodes[upper].0 as f64;
        let alpha = (tenor_months as f64 - t1) / (t2 - t1);
        let ln_df1 = self.ln_dfs[upper - 1];
        let ln_df2 = self.ln_dfs[upper];
        ln_df1 + alpha * (ln_df2 - ln_df1)
    }

    /// Discount factor for a tenor in months.
    ///
    /// Returns `1.0` for `tenor_months == 0` and for an empty curve (no time
    /// value). Uses flat extrapolation outside the curve's node range.
    #[inline]
    pub fn discount_factor(&self, tenor_months: u32) -> f64 {
        if tenor_months == 0 || self.nodes.is_empty() {
            return 1.0;
        }
        crate::common::det_math::exp(self.ln_discount_factor(tenor_months))
    }

    /// Annual effective spot rate at a tenor (months), via the curve's
    /// log-linear interpolation with flat extrapolation. Returns `0.0` for an
    /// empty curve (no rate information). Public accessor over the internal
    /// interpolation, used by curve consumers that need the rate (not the DF) —
    /// e.g. the prescribed VM-20 Scenario-12 grade (esg-vm20-prescribed S3).
    pub fn spot_rate(&self, tenor_months: u32) -> f64 {
        if self.nodes.is_empty() {
            return 0.0;
        }
        self.spot_rate_at(tenor_months)
    }

    /// Annual effective spot rate at an arbitrary tenor (months), via
    /// log-linear interpolation on discount factors with flat extrapolation.
    ///
    /// Precondition: `self.nodes` is non-empty.
    fn spot_rate_at(&self, tenor_months: u32) -> f64 {
        // Flat extrapolation below the shortest node.
        if tenor_months <= self.nodes[0].0 {
            return self.nodes[0].1;
        }
        // Flat extrapolation above the longest node.
        let last = self.nodes.len() - 1;
        if tenor_months >= self.nodes[last].0 {
            return self.nodes[last].1;
        }
        // Bracketing nodes via binary search.
        let upper = self.nodes.partition_point(|&(t, _)| t < tenor_months);
        if self.nodes[upper].0 == tenor_months {
            return self.nodes[upper].1;
        }
        let t1 = self.nodes[upper - 1].0 as f64;
        let t2 = self.nodes[upper].0 as f64;
        let alpha = (tenor_months as f64 - t1) / (t2 - t1);
        let ln_df1 = self.ln_dfs[upper - 1];
        let ln_df2 = self.ln_dfs[upper];
        let ln_df = ln_df1 + alpha * (ln_df2 - ln_df1);
        let tf = tenor_months as f64 / 12.0;

        crate::common::det_math::exp(-ln_df / tf) - 1.0
    }
}

/// Bootstrap a par yield curve to spot (zero-coupon) rates.
///
/// # Algorithm
///
/// 1. Pre-interpolate `par_nodes` onto a coupon-period grid using
///    linear-on-par-rate interpolation.
/// 2. Front-end nodes at or below one coupon period
///    (`tenor_months <= 12 / coupon_frequency`) are treated as zero-coupon:
///    `DF = 1 / (1 + par_rate * tenor/12)`.
/// 3. Longer nodes use the recursive par-bond bootstrap:
///    `DF_n = (1 - (par_n / f) * Σ DF_k) / (1 + par_n / f)`, the sum over all
///    coupon dates prior to maturity, `f = coupon_frequency`.
/// 4. Each `DF_n` is converted to an annual effective spot rate:
///    `r_n = DF_n^(-12 / tenor_months) - 1`.
///
/// # Parameters
///
/// - `par_nodes`: `(tenor_months, annual_par_rate)` pairs (sorted internally).
/// - `coupon_frequency`: coupons per year; must evenly divide 12
///   (1, 2, 3, 4, 6, or 12). Default for callers is `2` (semiannual), matching
///   US Treasury / investment-grade convention.
///
/// # Flat par → flat spot
///
/// A flat par curve at nominal rate `c` produces a flat spot curve at the
/// annual-effective equivalent `(1 + c/f)^f − 1` (equal to `c` only when
/// `f == 1`). The discount factors are the par-bond DFs in every case.
/// Linear interpolation over sorted `(tenor_months, value)` pairs for any
/// [`DualScalar`], flat-extrapolating outside the node range.
fn interpolate_linear_scalar<S: DualScalar>(nodes: &[(u32, S)], x: f64) -> Option<S> {
    let len = nodes.len();
    if len == 0 {
        return None;
    }
    let (t0, y0) = (nodes[0].0 as f64, nodes[0].1);
    if x <= t0 || len == 1 {
        return Some(y0);
    }
    let (t_last, y_last) = (nodes[len - 1].0 as f64, nodes[len - 1].1);
    if x >= t_last {
        return Some(y_last);
    }
    let mut lo = 0usize;
    let mut hi = len - 1;
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if (nodes[mid].0 as f64) < x {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let (t1, r1) = (nodes[lo].0 as f64, nodes[lo].1);
    let (t2, r2) = (nodes[hi].0 as f64, nodes[hi].1);
    if (t2 - t1).abs() < f64::EPSILON {
        return Some(r1);
    }
    if x == t2 {
        return Some(r2);
    }
    let frac = (x - t1) / (t2 - t1);
    Some(r1 + (r2 - r1) * frac)
}

/// Core par-to-spot recursive bootstrap generic over [`DualScalar`].
///
/// `sorted` must be sorted ascending by tenor, and `coupon_frequency` must
/// evenly divide 12.
fn bootstrap_par_to_spot_scalar<S: DualScalar>(
    sorted: &[(u32, S)],
    coupon_frequency: u32,
) -> Vec<(u32, S)> {
    if sorted.is_empty() {
        return Vec::new();
    }
    let coupon_months = 12 / coupon_frequency;
    let max_tenor = sorted.last().unwrap().0;
    if max_tenor < coupon_months {
        return sorted.to_vec();
    }

    let grid_len = (max_tenor / coupon_months) as usize;
    let f = coupon_frequency as f64;
    let mut spot_nodes: Vec<(u32, S)> = Vec::with_capacity(grid_len);
    let mut coupon_sum = S::zero();

    for k in 1..=grid_len {
        let tenor = (k as u32) * coupon_months;
        let par_n = interpolate_linear_scalar(sorted, tenor as f64).unwrap_or_else(S::zero);
        let df_n = if tenor <= coupon_months {
            // Zero-coupon front end.
            S::one() / (S::one() + par_n * (tenor as f64 / 12.0))
        } else {
            let par_per_period = par_n / f;
            (S::one() - par_per_period * coupon_sum) / (S::one() + par_per_period)
        };
        coupon_sum += df_n;
        let years = tenor as f64 / 12.0;
        spot_nodes.push((tenor, df_n.powf_const(-1.0 / years) - S::one()));
    }

    spot_nodes
}

pub fn bootstrap_par_to_spot(par_nodes: &[(u32, f64)], coupon_frequency: u32) -> SpotCurve {
    if par_nodes.is_empty() {
        return SpotCurve::new(vec![]);
    }
    assert!(
        coupon_frequency != 0 && 12_u32.is_multiple_of(coupon_frequency),
        "coupon_frequency must evenly divide 12 (got {coupon_frequency})"
    );

    // Work on a sorted copy so interpolation sees ascending tenors.
    let mut sorted = par_nodes.to_vec();
    sorted.sort_by_key(|&(t, _)| t);

    let spot_nodes = bootstrap_par_to_spot_scalar(&sorted, coupon_frequency);
    SpotCurve::new(spot_nodes)
}

/// Primal [`SpotCurve`] paired with exact forward-mode AD derivatives of
/// `ln(DF)` and `ln(1 + r)` with respect to each input par-curve tenor
/// (`spec/pathwise-ad-greeks` REQ-103).
///
/// Enables O(T × K) single-pass key-rate DV01 and key-rate duration evaluation
/// across arbitrary tenor counts `K` without repeating `2K + 1` curve
/// bootstraps or projections.
#[derive(Debug, Clone)]
pub struct SpotCurveJacobian {
    spot_curve: SpotCurve,
    /// Sorted ascending input par tenors (months), length `K`.
    par_tenors: Vec<u32>,
    /// Row-major `(num_spot_nodes × K)` matrix of `∂ln(1 + r_i) / ∂y_k`.
    d_ln_one_plus_r: Vec<f64>,
    /// Row-major `(num_spot_nodes × K)` matrix of `∂ln(DF_i) / ∂y_k`.
    d_ln_dfs: Vec<f64>,
}

impl SpotCurveJacobian {
    /// Borrow the underlying primal [`SpotCurve`].
    #[inline]
    pub fn spot_curve(&self) -> &SpotCurve {
        &self.spot_curve
    }

    /// Sorted input par tenors (months) corresponding to derivative columns `0..K`.
    #[inline]
    pub fn par_tenors(&self) -> &[u32] {
        &self.par_tenors
    }

    /// Number of input par tenors `K`.
    #[inline]
    pub fn num_par_tenors(&self) -> usize {
        self.par_tenors.len()
    }

    /// Compute `DF(tenor_months)` and write `∂DF(tenor_months) / ∂y_k` for
    /// every par tenor `k = 0..K` into `out_partials` (which must have length
    /// `self.num_par_tenors()`).
    ///
    /// Returns `DF(tenor_months)`. Uses the exact same log-linear interpolation
    /// and flat left/right extrapolation as [`SpotCurve::discount_factor`].
    ///
    /// # Panics
    /// Panics if `out_partials.len() != self.num_par_tenors()`.
    pub fn discount_factor_and_partials_into(
        &self,
        tenor_months: u32,
        out_partials: &mut [f64],
    ) -> f64 {
        let k = self.par_tenors.len();
        assert_eq!(
            out_partials.len(),
            k,
            "out_partials length {} must equal num_par_tenors {}",
            out_partials.len(),
            k
        );
        if tenor_months == 0 || self.spot_curve.nodes.is_empty() {
            out_partials.fill(0.0);
            return 1.0;
        }
        let df = self.spot_curve.discount_factor(tenor_months);
        let tf = tenor_months as f64 / 12.0;

        if tenor_months <= self.spot_curve.nodes[0].0 {
            let row = &self.d_ln_one_plus_r[0..k];
            let scale = -tf * df;
            for (dst, &d_lr) in out_partials.iter_mut().zip(row) {
                *dst = scale * d_lr;
            }
            return df;
        }
        let last = self.spot_curve.nodes.len() - 1;
        if tenor_months >= self.spot_curve.nodes[last].0 {
            let row = &self.d_ln_one_plus_r[last * k..(last + 1) * k];
            let scale = -tf * df;
            for (dst, &d_lr) in out_partials.iter_mut().zip(row) {
                *dst = scale * d_lr;
            }
            return df;
        }
        let upper = self
            .spot_curve
            .nodes
            .partition_point(|&(t, _)| t < tenor_months);
        if self.spot_curve.nodes[upper].0 == tenor_months {
            let row = &self.d_ln_dfs[upper * k..(upper + 1) * k];
            for (dst, &d_ldf) in out_partials.iter_mut().zip(row) {
                *dst = df * d_ldf;
            }
            return df;
        }
        let t1 = self.spot_curve.nodes[upper - 1].0 as f64;
        let t2 = self.spot_curve.nodes[upper].0 as f64;
        let alpha = (tenor_months as f64 - t1) / (t2 - t1);
        let row1 = &self.d_ln_dfs[(upper - 1) * k..upper * k];
        let row2 = &self.d_ln_dfs[upper * k..(upper + 1) * k];
        for j in 0..k {
            let d_ldf = row1[j] + alpha * (row2[j] - row1[j]);
            out_partials[j] = df * d_ldf;
        }
        df
    }

    /// Compute `(DF(tenor_months), vec![∂DF/∂y_0, ..., ∂DF/∂y_{K-1}])`.
    pub fn discount_factor_and_partials(&self, tenor_months: u32) -> (f64, Vec<f64>) {
        let mut partials = vec![0.0; self.par_tenors.len()];
        let df = self.discount_factor_and_partials_into(tenor_months, &mut partials);
        (df, partials)
    }

    /// Compute `(DF(tenor_months), ∂DF(tenor_months) / ∂y_parallel)` via the
    /// exact partition-of-unity sum `Σ_k ∂DF(t)/∂y_k`.
    pub fn discount_factor_and_parallel_partial(&self, tenor_months: u32) -> (f64, f64) {
        let (df, partials) = self.discount_factor_and_partials(tenor_months);
        (df, partials.into_iter().sum())
    }

    /// Compute present value and exact per-tenor partial derivatives
    /// `(PV, vec![(tenor_months, ∂PV / ∂y_k)])` for a stream of `(tenor_months, cash_flow)`
    /// entries in a single pass.
    pub fn key_rate_partials_from_cash_flows(
        &self,
        cash_flows: &[(u32, f64)],
    ) -> (f64, Vec<(u32, f64)>) {
        let k = self.par_tenors.len();
        let mut pv = 0.0_f64;
        let mut dpv = vec![0.0_f64; k];
        let mut row = vec![0.0_f64; k];
        for &(tenor, cf) in cash_flows {
            if cf == 0.0 {
                continue;
            }
            let df = self.discount_factor_and_partials_into(tenor, &mut row);
            pv += cf * df;
            for j in 0..k {
                dpv[j] += cf * row[j];
            }
        }
        let keyed = self.par_tenors.iter().copied().zip(dpv).collect();
        (pv, keyed)
    }

    /// Compute `(PV, vec![(tenor_months, KRD_k)])` where `KRD_k = -(∂PV / ∂y_k) / PV`
    /// (in years). Returns `None` if `PV == 0.0` or non-finite.
    pub fn key_rate_durations_from_cash_flows(
        &self,
        cash_flows: &[(u32, f64)],
    ) -> Option<(f64, Vec<(u32, f64)>)> {
        let (pv, partials) = self.key_rate_partials_from_cash_flows(cash_flows);
        if !pv.is_finite() || pv == 0.0 {
            return None;
        }
        let inv_neg_pv = -1.0 / pv;
        let krds = partials
            .into_iter()
            .map(|(t, dp)| (t, dp * inv_neg_pv))
            .collect();
        Some((pv, krds))
    }

    /// Compute spread-adjusted spot PV and exact per-par-tenor dollar derivatives
    /// `(PV, vec![(tenor_months, ∂PV / ∂y_k)])` for a cash-flow stream discounted at
    /// `DF_s(t) = (1 + r_spot(t) + spread)^(-t / 12)` (`spec/krd-reinvestment-optimizer`
    /// REQ-202).
    ///
    /// Differentiating `DF_s(t)` with respect to par node `y_k` via
    /// `ln DF_spot(t) = -(t / 12) ln(1 + r_spot(t))` yields:
    ///
    /// ```text
    /// ∂DF_s(t) / ∂y_k = DF_s(t) * ((1 + r_spot(t)) / (1 + r_spot(t) + spread))
    ///                   * (1 / DF_spot(t)) * (∂DF_spot(t) / ∂y_k)
    /// ```
    ///
    /// At `spread == 0.0`, this reduces identically to
    /// [`Self::key_rate_partials_from_cash_flows`]. Returns `Err` if `spread` is
    /// non-finite, any cash flow is non-finite, or `1 + r_spot(t) + spread <= 0`
    /// for a nonzero cash flow.
    pub fn spread_adjusted_pv_and_par_partials(
        &self,
        cash_flows: &[(u32, f64)],
        spread: f64,
    ) -> ActuarialResult<(f64, Vec<(u32, f64)>)> {
        if !spread.is_finite() {
            return Err(ActuarialError::InvalidParameter {
                name: "spread",
                value: spread.to_string(),
                reason: "credit spread must be finite".to_string(),
            });
        }
        let k = self.par_tenors.len();
        let mut pv = 0.0_f64;
        let mut dpv = vec![0.0_f64; k];
        let mut row = vec![0.0_f64; k];
        for &(tenor, cf) in cash_flows {
            if !cf.is_finite() {
                return Err(ActuarialError::InvalidParameter {
                    name: "cash_flow",
                    value: cf.to_string(),
                    reason: format!("cash flow at tenor {tenor}m must be finite"),
                });
            }
            if cf == 0.0 {
                continue;
            }
            if tenor == 0 {
                pv += cf;
                continue;
            }
            if self.spot_curve.nodes.is_empty() {
                let base_adj = 1.0 + spread;
                if !base_adj.is_finite() || base_adj <= 0.0 {
                    return Err(ActuarialError::Numerical(format!(
                        "non-positive spread-adjusted discount base {base_adj} at tenor {tenor}m"
                    )));
                }
                pv += cf * crate::common::det_math::pow(base_adj, -(tenor as f64 / 12.0));
                continue;
            }
            let df_spot = self.discount_factor_and_partials_into(tenor, &mut row);
            if spread == 0.0 {
                pv += cf * df_spot;
                for j in 0..k {
                    dpv[j] += cf * row[j];
                }
            } else {
                let r_spot = self.spot_curve.spot_rate(tenor);
                let base_spot = 1.0 + r_spot;
                let base_adj = base_spot + spread;
                if !base_adj.is_finite()
                    || base_adj <= 0.0
                    || !df_spot.is_finite()
                    || df_spot <= 0.0
                {
                    return Err(ActuarialError::Numerical(format!(
                        "invalid spread-adjusted discount base {base_adj} (df_spot={df_spot}) at tenor {tenor}m"
                    )));
                }
                let df_s = crate::common::det_math::pow(base_adj, -(tenor as f64 / 12.0));
                let scale = (df_s / df_spot) * (base_spot / base_adj);
                pv += cf * df_s;
                for j in 0..k {
                    dpv[j] += cf * scale * row[j];
                }
            }
        }
        if !pv.is_finite() || dpv.iter().any(|v| !v.is_finite()) {
            return Err(ActuarialError::Numerical(
                "non-finite PV or par-key-rate partial in spread_adjusted_pv_and_par_partials"
                    .to_string(),
            ));
        }
        let keyed = self.par_tenors.iter().copied().zip(dpv).collect();
        Ok((pv, keyed))
    }
}

/// Bootstrap a par yield curve to a [`SpotCurveJacobian`] carrying both the
/// exact primal [`SpotCurve`] and per-par-tenor discount-factor derivatives
/// `∂DF(t) / ∂y_k` (`spec/pathwise-ad-greeks` REQ-103).
///
/// Works for any number of par tenors `K` (processed in strips of 8 dual lanes
/// so no tenor is ever truncated). Rejects invalid `coupon_frequency`,
/// duplicate tenors, non-finite inputs, or non-finite bootstrapped values.
pub fn bootstrap_par_to_spot_jacobian(
    par_nodes: &[(u32, f64)],
    coupon_frequency: u32,
) -> ActuarialResult<SpotCurveJacobian> {
    if coupon_frequency == 0 || !12_u32.is_multiple_of(coupon_frequency) {
        return Err(ActuarialError::InvalidParameter {
            name: "coupon_frequency",
            value: coupon_frequency.to_string(),
            reason: "coupon_frequency must evenly divide 12".to_string(),
        });
    }
    if par_nodes.is_empty() {
        return Ok(SpotCurveJacobian {
            spot_curve: SpotCurve::new(vec![]),
            par_tenors: vec![],
            d_ln_one_plus_r: vec![],
            d_ln_dfs: vec![],
        });
    }

    let mut sorted = par_nodes.to_vec();
    sorted.sort_by_key(|&(t, _)| t);

    for (idx, &(t, r)) in sorted.iter().enumerate() {
        if !r.is_finite() {
            return Err(ActuarialError::InvalidParameter {
                name: "par_nodes",
                value: format!("({t}, {r})"),
                reason: "par yield curve rates must be finite".to_string(),
            });
        }
        if idx > 0 && sorted[idx - 1].0 == t {
            return Err(ActuarialError::InvalidParameter {
                name: "par_nodes",
                value: format!("duplicate tenor {t}"),
                reason: "par yield curve tenors must be strictly distinct".to_string(),
            });
        }
    }

    const STRIP: usize = 8;
    let k = sorted.len();
    let par_tenors: Vec<u32> = sorted.iter().map(|&(t, _)| t).collect();

    let mut primal_spot_nodes: Vec<(u32, f64)> = Vec::new();
    let mut d_ln_one_plus_r: Vec<f64> = Vec::new();
    let mut d_ln_dfs: Vec<f64> = Vec::new();

    for chunk_start in (0..k).step_by(STRIP) {
        let chunk_end = (chunk_start + STRIP).min(k);
        let strip_len = chunk_end - chunk_start;

        let dual_par: Vec<(u32, Dual<f64, STRIP>)> = sorted
            .iter()
            .enumerate()
            .map(|(idx, &(t, r))| {
                let d = if idx >= chunk_start && idx < chunk_end {
                    Dual::variable(r, idx - chunk_start)
                } else {
                    Dual::constant(r)
                };
                (t, d)
            })
            .collect();

        let dual_spot = bootstrap_par_to_spot_scalar(&dual_par, coupon_frequency);
        let num_grid = dual_spot.len();
        if chunk_start == 0 {
            primal_spot_nodes = Vec::with_capacity(num_grid);
            d_ln_one_plus_r = vec![0.0; num_grid * k];
            d_ln_dfs = vec![0.0; num_grid * k];
        }

        for (g, &(tenor, spot_d)) in dual_spot.iter().enumerate() {
            let ln_one_plus_r = (Dual::one() + spot_d).ln();
            let ln_df = ln_one_plus_r * (-(tenor as f64 / 12.0));
            if !spot_d.is_finite_all() || !ln_one_plus_r.is_finite_all() || !ln_df.is_finite_all() {
                return Err(ActuarialError::Numerical(format!(
                    "non-finite bootstrapped spot rate or Jacobian at tenor {tenor}m"
                )));
            }
            if chunk_start == 0 {
                primal_spot_nodes.push((tenor, spot_d.val));
            }
            let row_off = g * k + chunk_start;
            d_ln_one_plus_r[row_off..row_off + strip_len]
                .copy_from_slice(&ln_one_plus_r.d[..strip_len]);
            d_ln_dfs[row_off..row_off + strip_len].copy_from_slice(&ln_df.d[..strip_len]);
        }
    }

    Ok(SpotCurveJacobian {
        spot_curve: SpotCurve::new(primal_spot_nodes),
        par_tenors,
        d_ln_one_plus_r,
        d_ln_dfs,
    })
}

/// Linear interpolation over `len` sorted `(x, y)` points supplied by an O(1)
/// indexed accessor, flat-extrapolating outside `[x_0, x_{len-1}]`.
///
/// Returns `None` when `len == 0`. Uses binary search (`O(log len)`) and
/// returns exact node values without floating-point drift on node hits.
pub fn interpolate_linear_indexed<F>(len: usize, mut point: F, x: f64) -> Option<f64>
where
    F: FnMut(usize) -> (f64, f64),
{
    if len == 0 {
        return None;
    }
    let (x0, y0) = point(0);
    if x <= x0 || len == 1 {
        return Some(y0);
    }
    let (x_last, y_last) = point(len - 1);
    if x >= x_last {
        return Some(y_last);
    }
    // Binary search maintaining `point(lo).0 < x <= point(hi).0`.
    let mut lo = 0usize;
    let mut hi = len - 1;
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if point(mid).0 < x {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let (t1, r1) = point(lo);
    let (t2, r2) = point(hi);
    if (t2 - t1).abs() < f64::EPSILON {
        return Some(r1);
    }
    if x == t2 {
        return Some(r2);
    }
    let frac = (x - t1) / (t2 - t1);
    Some(r1 + frac * (r2 - r1))
}

/// Linear interpolation of a sorted `(tenor_months, rate)` curve at
/// `tenor_months`, flat-extrapolating outside the node range. Returns `None`
/// for an empty curve.
#[inline]
pub fn interpolate_linear_months(nodes: &[(u32, f64)], tenor_months: f64) -> Option<f64> {
    interpolate_linear_indexed(
        nodes.len(),
        |i| (nodes[i].0 as f64, nodes[i].1),
        tenor_months,
    )
}

/// Linear interpolation of a sorted `(x, y)` curve at `x`, flat-extrapolating
/// outside the node range. Returns `None` for an empty curve.
#[inline]
pub fn interpolate_linear_f64(nodes: &[(f64, f64)], x: f64) -> Option<f64> {
    interpolate_linear_indexed(nodes.len(), |i| nodes[i], x)
}

/// Method used to compute liability Key-Rate Durations (`spec/pathwise-ad-greeks` REQ-302).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyRateMethod {
    /// Legacy `2K + 1` bump-and-revalue central finite differences per policy.
    /// Retained as the tracked fallback for curve-coupled UL blocks and explicit
    /// differential verification until curve-coupled UL AD retires it.
    #[default]
    BumpAndRevalue,
    /// Single-pass forward-mode AD using [`SpotCurveJacobian`] (`1` projection per
    /// policy for fixed, cash-flow-invariant UL, and VA blocks).
    AdSinglePass,
}

/// Resolved discount source for a single valuation step.
///
/// Constructed upstream (engine binary / ALM setup) from a discount spec and
/// passed by reference into the cash-flow prospective reserve calculation.
///
/// - [`DiscountSource::Flat`] — scalar annual rate; reproduces the original
///   `v_monthly^t` discount factors **bit-for-bit** (see
///   [`DiscountSource::discount_factor_at_offset`]).
/// - [`DiscountSource::Curve`] — a fully resolved [`SpotCurve`]; a cash flow at
///   month `t` from the valuation date is discounted at `curve.discount_factor(t)`.
#[derive(Debug, Clone)]
pub enum DiscountSource {
    /// Scalar annual discount rate (the pre-feature behavior).
    Flat(f64),
    /// Spot-rate curve; cash flow at tenor `t` months discounted at
    /// `curve.discount_factor(t)`, flat-extrapolated past the last node.
    Curve(SpotCurve),
    /// Precomputed cumulative discount factors per month offset from valuation
    /// (`D[0] = 1.0`, `D[t+1] = D[t] / (1 + r_t)^(1/12)`), paired with the
    /// terminal monthly discount factor `1 / (1 + r_last)^(1/12)` for flat-forward
    /// extrapolation beyond the series length. Supports unfloored negative
    /// forward rates (`r_t < 0` => `D[t+1] > D[t]`, VM-20 Practice Note Q 5.6).
    ForwardSeries {
        cumulative_factors: std::sync::Arc<Vec<f64>>,
        terminal_monthly_df: f64,
    },
}

impl DiscountSource {
    /// Build a [`DiscountSource::ForwardSeries`] from per-month annual forward
    /// rates (`r_t` in decimal, e.g. `0.0425` or `-0.005`). Does NOT floor
    /// negative rates above `-0.999999` (VM-20 §7.H.3 / Practice Note Q 5.6).
    /// An empty slice produces a constant `1.0` discount factor (`r = 0.0`).
    pub fn from_forward_annual_rates(annual_rates: &[f64]) -> Self {
        let mut cumulative = Vec::with_capacity(annual_rates.len() + 1);
        let mut df = 1.0_f64;
        cumulative.push(df);
        let mut last_monthly_df = 1.0_f64;
        for &r in annual_rates {
            let clamped = r.max(-0.999_999);
            let monthly_df = 1.0 / crate::common::det_math::pow(1.0 + clamped, 1.0 / 12.0);
            df *= monthly_df;
            cumulative.push(df);
            last_monthly_df = monthly_df;
        }
        DiscountSource::ForwardSeries {
            cumulative_factors: std::sync::Arc::new(cumulative),
            terminal_monthly_df: last_monthly_df,
        }
    }

    /// Discount factor for `offset_months` elapsed since the valuation date.
    ///
    /// For `Flat(r)` the factor is computed as
    /// `monthly_discount_factor.powi(offset)` where
    /// `monthly_discount_factor = 1 / (1 + r)^(1/12)` — the **exact** formula
    /// used by the pre-feature implementation at `dispatch.rs:1188-1195`.
    /// Reformulating as `powf(-offset/12)` would change the IEEE-754 bit
    /// pattern and break the flat-mode bit-equivalence gate (NFR-001), so it is
    /// deliberately kept as `powi`.
    ///
    /// For `Curve(c)` the factor is `c.discount_factor(offset)`.
    /// For `ForwardSeries` the factor is `cumulative_factors[offset]`,
    /// extrapolated past the end via `terminal_monthly_df`.
    #[inline]
    pub fn discount_factor_at_offset(&self, offset_months: usize) -> f64 {
        match self {
            DiscountSource::Flat(r) => {
                let monthly = 1.0 / crate::common::det_math::pow(1.0 + r, 1.0 / 12.0);
                monthly.powi(offset_months as i32)
            }
            DiscountSource::Curve(c) => c.discount_factor(offset_months as u32),
            DiscountSource::ForwardSeries {
                cumulative_factors,
                terminal_monthly_df,
            } => {
                if let Some(&df) = cumulative_factors.get(offset_months) {
                    df
                } else {
                    let last_idx = cumulative_factors.len().saturating_sub(1);
                    let base = cumulative_factors.last().copied().unwrap_or(1.0);
                    let extra = (offset_months - last_idx) as i32;
                    base * terminal_monthly_df.powi(extra)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- SpotCurve (T-1.1) ----

    #[test]
    fn spot_curve_interpolation_log_linear_on_df() {
        // Two-node curve; interpolate at the midpoint tenor (in year-space).
        let curve = SpotCurve::new(vec![(60, 0.04), (120, 0.06)]);
        // Hand calc: ln_DF60 = -5*ln(1.04), ln_DF120 = -10*ln(1.06),
        // alpha = 0.5, DF(90) = exp(ln_DF60 + 0.5*(ln_DF120 - ln_DF60)) ≈ 0.6774.
        let df90 = curve.discount_factor(90);
        assert!((df90 - 0.6774).abs() < 1e-4, "df(90) = {df90}");
        // Monotone decrease across tenor.
        assert!(curve.discount_factor(60) > df90);
        assert!(df90 > curve.discount_factor(120));
    }

    #[test]
    fn spot_curve_flat_extrapolation_below_shortest() {
        let curve = SpotCurve::new(vec![(12, 0.04)]);
        let expected = (1.04_f64).powf(-3.0 / 12.0);
        assert!((curve.discount_factor(3) - expected).abs() < 1e-10);
        assert!((curve.discount_factor(0) - 1.0).abs() < 1e-10);
    }

    #[test]
    fn spot_curve_flat_extrapolation_above_longest() {
        let curve = SpotCurve::new(vec![(360, 0.05)]);
        let expected = (1.05_f64).powf(-40.0); // 480 months = 40 years
        assert!((curve.discount_factor(480) - expected).abs() < 1e-10);
    }

    #[test]
    fn spot_curve_single_node_returns_correct_df() {
        let curve = SpotCurve::new(vec![(60, 0.04)]);
        for t in [12_u32, 60, 120] {
            let expected = (1.04_f64).powf(-(t as f64) / 12.0);
            assert!(
                (curve.discount_factor(t) - expected).abs() < 1e-10,
                "tenor {t}"
            );
        }
    }

    #[test]
    fn spot_curve_negative_rate_discount_factor_exceeds_one() {
        // Negative spot rates are not floored: DF > 1 (REQ-021, esg-curve S1).
        let curve = SpotCurve::new(vec![(12, -0.005), (120, -0.002)]);
        assert!(
            curve.discount_factor(12) > 1.0,
            "DF(12) = {}",
            curve.discount_factor(12)
        );
        assert!(
            curve.discount_factor(60) > 1.0,
            "DF(60) = {}",
            curve.discount_factor(60)
        );
        // Exact at a node: (1 + -0.005)^(-1) > 1.
        let expected = (1.0 + -0.005_f64).powf(-1.0);
        assert!((curve.discount_factor(12) - expected).abs() < 1e-12);
    }

    #[test]
    fn spot_curve_discount_factor_zero_tenor() {
        let curve = SpotCurve::new(vec![(12, 0.03), (60, 0.04)]);
        assert_eq!(curve.discount_factor(0), 1.0);
        // Empty curve also yields no time value.
        assert_eq!(SpotCurve::new(vec![]).discount_factor(36), 1.0);
    }

    #[test]
    fn spot_curve_exact_node_hit() {
        let curve = SpotCurve::new(vec![(12, 0.03), (60, 0.04), (120, 0.045)]);
        let expected = (1.04_f64).powf(-60.0 / 12.0);
        assert!((curve.discount_factor(60) - expected).abs() < 1e-10);
    }

    #[test]
    fn spot_curve_discount_factor_matches_spot_rate_identity() {
        let curve = SpotCurve::new(vec![(12, 0.030), (60, 0.035), (120, 0.040), (360, 0.045)]);
        for tenor in [0_u32, 1, 6, 12, 13, 36, 60, 90, 120, 240, 360, 480] {
            let df = curve.discount_factor(tenor);
            let legacy = if tenor == 0 {
                1.0
            } else {
                let r = curve.spot_rate(tenor);
                (1.0 + r).powf(-(tenor as f64 / 12.0))
            };
            assert!(
                (df - legacy).abs() < 1e-14,
                "tenor {tenor}: df={df}, legacy={legacy}"
            );
        }
    }

    #[test]
    fn spot_curve_new_sorts_nodes() {
        let curve = SpotCurve::new(vec![(120, 0.045), (12, 0.03), (60, 0.04)]);
        let nodes = curve.nodes();
        assert_eq!(nodes[0].0, 12);
        assert_eq!(nodes[1].0, 60);
        assert_eq!(nodes[2].0, 120);
    }

    // ---- bootstrap_par_to_spot (T-1.3) ----

    #[test]
    fn bootstrap_flat_par_produces_flat_spot() {
        // Flat par at 4% semiannual. A flat par curve bootstraps to a flat spot
        // curve at the annual-EFFECTIVE equivalent (1 + c/f)^f - 1, NOT the
        // nominal par rate. For c=0.04, f=2 that is (1.02)^2 - 1 = 0.0404.
        //
        // NOTE: this corrects spec TST-004, which asserted 0.04. The discount
        // factors are the par-bond DFs in both readings; only the rate label
        // differs by the nominal->effective compounding gap.
        let par: Vec<(u32, f64)> = [6, 12, 24, 60, 120, 240, 360]
            .iter()
            .map(|&t| (t, 0.04))
            .collect();
        let curve = bootstrap_par_to_spot(&par, 2);
        let expected = (1.0 + 0.04 / 2.0_f64).powi(2) - 1.0; // 0.0404
        for &(t, r) in curve.nodes() {
            assert!((r - expected).abs() < 1e-9, "tenor {t}: spot {r}");
        }
    }

    #[test]
    fn bootstrap_annual_coupon_frequency() {
        // With annual coupons (f=1), nominal == effective, so a flat 5% par
        // curve bootstraps to a flat 5% spot curve exactly.
        let par: Vec<(u32, f64)> = [12, 60, 120, 360].iter().map(|&t| (t, 0.05)).collect();
        let curve = bootstrap_par_to_spot(&par, 1);
        for &(t, r) in curve.nodes() {
            assert!((r - 0.05).abs() < 1e-9, "tenor {t}: spot {r}");
        }
    }

    #[test]
    fn bootstrap_upward_sloping_par_spot_exceeds_par() {
        let par = vec![(12, 0.03), (24, 0.035), (60, 0.04)];
        let curve = bootstrap_par_to_spot(&par, 2);

        // Hand-checked front nodes (semiannual, coupon_months = 6):
        //   t=6  (<= one period, zero-coupon): par flat-extrapolated = 0.03,
        //        DF = 1/(1+0.03*0.5) = 0.9852217, spot = DF^(-2) - 1 = 0.030225.
        //   t=12 (2 periods): coupon 0.015, DF6 = 0.9852217,
        //        DF12 = (1 - 0.015*DF6)/1.015 = 0.9706623, spot = 1/DF12 - 1 = 0.030225.
        let node = |months: u32| curve.nodes().iter().find(|&&(t, _)| t == months).unwrap().1;
        assert!((node(6) - 0.030225).abs() < 1e-6, "spot(6) = {}", node(6));
        assert!(
            (node(12) - 0.030225).abs() < 1e-6,
            "spot(12) = {}",
            node(12)
        );

        // Upward-sloping par => spot strictly exceeds the interpolated par rate
        // at every node with tenor >= 12 months (textbook result; the
        // nominal->effective bump reinforces it).
        for &(t, spot) in curve.nodes() {
            if t >= 12 {
                let par_t = interpolate_linear_months(&par, t as f64).unwrap_or(0.0);
                assert!(spot > par_t, "tenor {t}: spot {spot} !> par {par_t}");
            }
        }

        // Spot curve is monotone increasing for an upward-sloping par input.
        let nodes = curve.nodes();
        for [a, b] in nodes.array_windows() {
            assert!(b.1 >= a.1, "non-monotone at {:?} -> {:?}", a, b);
        }
    }

    #[test]
    fn bootstrap_front_end_zero_coupon_treatment() {
        // Single node at exactly one coupon period (6 months, semiannual) is
        // treated as zero-coupon: DF = 1/(1 + 0.035*0.5).
        let curve = bootstrap_par_to_spot(&[(6, 0.035)], 2);
        let expected_df = 1.0 / (1.0 + 0.035 * 0.5);
        assert!((curve.discount_factor(6) - expected_df).abs() < 1e-10);
    }

    #[test]
    fn bootstrap_empty_input_returns_empty_curve() {
        let curve = bootstrap_par_to_spot(&[], 2);
        assert!(curve.nodes().is_empty());
    }

    // ---- DiscountSource ----

    #[test]
    fn discount_source_flat_matches_legacy_formula() {
        // Flat branch must reproduce the dispatch.rs:1188-1195 arithmetic exactly.
        let r = 0.045;
        let src = DiscountSource::Flat(r);
        let monthly = 1.0 / (1.0 + r).powf(1.0 / 12.0);
        for offset in [0_usize, 1, 12, 120, 360] {
            let expected = monthly.powi(offset as i32);
            assert_eq!(
                src.discount_factor_at_offset(offset),
                expected,
                "offset {offset}"
            );
        }
    }

    #[test]
    fn discount_source_curve_delegates_to_spot_curve() {
        let curve = SpotCurve::new(vec![(12, 0.03), (120, 0.05)]);
        let src = DiscountSource::Curve(curve.clone());
        for offset in [0_usize, 6, 60, 240] {
            assert_eq!(
                src.discount_factor_at_offset(offset),
                curve.discount_factor(offset as u32)
            );
        }
    }

    #[test]
    fn discount_source_forward_series_unfloored_negative_rates_and_extrapolation() {
        // Negative forward rate (-1.2% annual) must NOT be floored at 0:
        // discount factor grows above 1.0 (VM-20 Practice Note Q 5.6).
        let rates = vec![-0.012, -0.012, 0.036];
        let src = DiscountSource::from_forward_annual_rates(&rates);
        assert_eq!(src.discount_factor_at_offset(0), 1.0);
        assert!(src.discount_factor_at_offset(1) > 1.0);
        assert!(src.discount_factor_at_offset(2) > src.discount_factor_at_offset(1));
        assert!(src.discount_factor_at_offset(3) < src.discount_factor_at_offset(2));
        // Extrapolates past len using terminal_monthly_df (0.036 annual).
        let step_ratio = src.discount_factor_at_offset(5) / src.discount_factor_at_offset(3);
        let expected = (1.0 / (1.0 + 0.036_f64).powf(1.0 / 12.0)).powi(2);
        assert!((step_ratio - expected).abs() < 1e-12);
    }

    #[test]
    fn interpolate_linear_months_handles_empty_edges_exact_and_interior() {
        assert_eq!(interpolate_linear_months(&[], 12.0), None);
        assert_eq!(interpolate_linear_months(&[(12, 0.03)], 60.0), Some(0.03));

        let curve = [(12, 0.03), (60, 0.04), (120, 0.055)];
        // Flat extrapolation outside endpoints
        assert_eq!(interpolate_linear_months(&curve, 0.0), Some(0.03));
        assert_eq!(interpolate_linear_months(&curve, 6.0), Some(0.03));
        assert_eq!(interpolate_linear_months(&curve, 360.0), Some(0.055));
        // Exact node hits
        assert_eq!(interpolate_linear_months(&curve, 12.0), Some(0.03));
        assert_eq!(interpolate_linear_months(&curve, 60.0), Some(0.04));
        assert_eq!(interpolate_linear_months(&curve, 120.0), Some(0.055));
        // Interior interpolation (integer and fractional tenor)
        assert!((interpolate_linear_months(&curve, 36.0).unwrap() - 0.035).abs() < 1e-15);
        assert!((interpolate_linear_months(&curve, 90.0).unwrap() - 0.0475).abs() < 1e-15);
        assert!((interpolate_linear_months(&curve, 24.0).unwrap() - 0.0325).abs() < 1e-15);
    }

    #[test]
    fn interpolate_linear_f64_handles_duplicate_x_and_interior() {
        assert_eq!(interpolate_linear_f64(&[], 1.0), None);
        let curve = [(0.5, 0.02), (1.0, 0.03), (1.0, 0.03), (5.0, 0.05)];
        assert_eq!(interpolate_linear_f64(&curve, 0.25), Some(0.02));
        assert_eq!(interpolate_linear_f64(&curve, 1.0), Some(0.03));
        assert!((interpolate_linear_f64(&curve, 3.0).unwrap() - 0.04).abs() < 1e-15);
        assert_eq!(interpolate_linear_f64(&curve, 10.0), Some(0.05));
    }

    // ---- SpotCurveJacobian (spec/pathwise-ad-greeks PR 1, REQ-103) ----

    #[test]
    fn jacobian_primal_matches_bootstrap_par_to_spot_and_partition_of_unity() {
        // Test 6-tenor, 8-tenor, and 12-tenor curves (exercises K > STRIP=8 chunking).
        let curves: &[Vec<(u32, f64)>] = &[
            vec![
                (6, 0.035),
                (12, 0.038),
                (24, 0.040),
                (60, 0.044),
                (120, 0.048),
                (360, 0.052),
            ],
            vec![
                (3, 0.032),
                (6, 0.035),
                (12, 0.038),
                (24, 0.041),
                (60, 0.044),
                (120, 0.047),
                (240, 0.050),
                (360, 0.051),
            ],
            vec![
                (3, 0.030),
                (6, 0.033),
                (12, 0.036),
                (24, 0.039),
                (36, 0.041),
                (60, 0.043),
                (84, 0.045),
                (120, 0.047),
                (180, 0.049),
                (240, 0.050),
                (300, 0.051),
                (360, 0.052),
            ],
        ];

        for par in curves {
            let primal = bootstrap_par_to_spot(par, 2);
            let jac = bootstrap_par_to_spot_jacobian(par, 2).expect("valid curve");
            assert_eq!(jac.num_par_tenors(), par.len());

            // Primal nodes match bootstrap_par_to_spot bit-for-bit.
            assert_eq!(jac.spot_curve().nodes().len(), primal.nodes().len());
            for (&(t1, r1), &(t2, r2)) in jac.spot_curve().nodes().iter().zip(primal.nodes()) {
                assert_eq!(t1, t2);
                assert_eq!(r1.to_bits(), r2.to_bits());
            }

            // Check partition-of-unity against direct 1-lane parallel Dual bootstrap
            // at below-shortest, exact grid, interior, and past-longest tenors.
            let parallel_dual: Vec<(u32, Dual<f64, 1>)> = par
                .iter()
                .map(|&(t, r)| (t, Dual::variable(r, 0)))
                .collect();
            let parallel_spot = bootstrap_par_to_spot_scalar(&parallel_dual, 2);

            for &check_t in &[0u32, 2, 6, 15, 60, 90, 120, 210, 360, 420] {
                let (df_jac, sum_partials) = jac.discount_factor_and_parallel_partial(check_t);
                assert_eq!(df_jac.to_bits(), primal.discount_factor(check_t).to_bits());

                // Evaluate DF(check_t) directly on the 1-lane parallel Dual spot curve.
                let expected_parallel_d = if check_t == 0 {
                    0.0
                } else {
                    let tf = check_t as f64 / 12.0;
                    let ln_df_d = if check_t <= parallel_spot[0].0 {
                        (Dual::one() + parallel_spot[0].1).ln() * (-tf)
                    } else if check_t >= parallel_spot.last().unwrap().0 {
                        (Dual::one() + parallel_spot.last().unwrap().1).ln() * (-tf)
                    } else {
                        let upper = parallel_spot.partition_point(|&(t, _)| t < check_t);
                        if parallel_spot[upper].0 == check_t {
                            (Dual::one() + parallel_spot[upper].1).ln() * (-tf)
                        } else {
                            let (t1, s1) = parallel_spot[upper - 1];
                            let (t2, s2) = parallel_spot[upper];
                            let alpha = (check_t as f64 - t1 as f64) / (t2 as f64 - t1 as f64);
                            let l1 = (Dual::one() + s1).ln() * (-(t1 as f64 / 12.0));
                            let l2 = (Dual::one() + s2).ln() * (-(t2 as f64 / 12.0));
                            l1 + (l2 - l1) * alpha
                        }
                    };
                    ln_df_d.exp().d[0]
                };

                assert!(
                    (sum_partials - expected_parallel_d).abs() < 1e-12,
                    "partition-of-unity failed for K={}, t={check_t}: sum={sum_partials}, parallel={expected_parallel_d}",
                    par.len()
                );
            }
        }
    }

    #[test]
    fn jacobian_matches_central_finite_differences_and_par_bond_closed_form() {
        let par = vec![
            (6, 0.032),
            (12, 0.036),
            (24, 0.040),
            (60, 0.044),
            (120, 0.048),
            (360, 0.052),
        ];
        let jac = bootstrap_par_to_spot_jacobian(&par, 2).expect("valid curve");

        // 1. Exact closed-form par-bond identity at every par tenor node:
        //    A semiannual par bond maturing at node T_m with coupon = y_m has
        //    PV = 100.0, off-diagonal KRD_k == 0 (k != m), and diagonal
        //    KRD_m == (1 / 2) * sum_{j=1}^{2*T_m} DF(6*j).
        for (m, &(mat_months, par_rate)) in par.iter().enumerate() {
            let n_coupons = mat_months / 6;
            let coupon = 100.0 * par_rate / 2.0;
            let mut cfs = Vec::with_capacity(n_coupons as usize);
            let mut annuity_sum = 0.0;
            for j in 1..=n_coupons {
                let t = j * 6;
                annuity_sum += jac.spot_curve().discount_factor(t);
                let amt = if j == n_coupons {
                    100.0 + coupon
                } else {
                    coupon
                };
                cfs.push((t, amt));
            }
            let (pv, krds) = jac
                .key_rate_durations_from_cash_flows(&cfs)
                .expect("non-zero PV");
            assert!((pv - 100.0).abs() < 1e-12, "par bond PV={pv}");
            let expected_diag_krd = 0.5 * annuity_sum;
            for (k, &(tenor_k, krd_k)) in krds.iter().enumerate() {
                if k == m {
                    assert!(
                        (krd_k - expected_diag_krd).abs() < 1e-12,
                        "par bond mat={mat_months}m diagonal KRD mismatch: got {krd_k}, expected {expected_diag_krd}"
                    );
                } else {
                    assert!(
                        krd_k.abs() < 1e-12,
                        "par bond mat={mat_months}m off-diagonal KRD at {tenor_k}m = {krd_k} (expected 0)"
                    );
                }
            }
        }

        // 2. Central finite differences on DF(t) for every (k, check_t).
        let h = 1e-6_f64;
        for &check_t in &[3u32, 18, 60, 90, 240, 420] {
            let (_df, partials) = jac.discount_factor_and_partials(check_t);
            for k in 0..par.len() {
                let mut up = par.clone();
                let mut dn = par.clone();
                up[k].1 += h;
                dn[k].1 -= h;
                let fd = (bootstrap_par_to_spot(&up, 2).discount_factor(check_t)
                    - bootstrap_par_to_spot(&dn, 2).discount_factor(check_t))
                    / (2.0 * h);
                assert!(
                    (partials[k] - fd).abs() < 1e-9,
                    "FD mismatch at t={check_t}, k={k}: ad={}, fd={fd}",
                    partials[k]
                );
            }
        }
    }

    #[test]
    fn jacobian_rejects_invalid_inputs_and_handles_empty_and_short_curves() {
        assert!(bootstrap_par_to_spot_jacobian(&[(12, 0.04)], 0).is_err());
        assert!(bootstrap_par_to_spot_jacobian(&[(12, 0.04)], 5).is_err());
        assert!(bootstrap_par_to_spot_jacobian(&[(12, f64::NAN)], 2).is_err());
        assert!(bootstrap_par_to_spot_jacobian(&[(12, f64::INFINITY)], 2).is_err());
        assert!(bootstrap_par_to_spot_jacobian(&[(12, 0.04), (12, 0.05)], 2).is_err());

        // Empty curve returns DF = 1.0 and empty partials.
        let empty = bootstrap_par_to_spot_jacobian(&[], 2).unwrap();
        assert_eq!(empty.discount_factor_and_partials(60), (1.0, vec![]));
        assert_eq!(empty.key_rate_durations_from_cash_flows(&[(12, 0.0)]), None);

        // Short curve (`max_tenor < coupon_months`).
        let short = bootstrap_par_to_spot_jacobian(&[(3, 0.04)], 2).unwrap();
        let (df, partials) = short.discount_factor_and_partials(6);
        let expected_df = 1.04_f64.powf(-0.5);
        let expected_d = -0.5 * 1.04_f64.powf(-1.5);
        assert!((df - expected_df).abs() < 1e-14);
        assert!((partials[0] - expected_d).abs() < 1e-13);
    }

    #[test]
    fn spread_adjusted_zero_coupon_matches_closed_form() {
        // REQ-204: zero-coupon bond on a flat semiannual par curve y_par = 0.05.
        // Effective annual spot rate on a flat semiannual par curve is
        // r_eff = (1 + y_par/2)^2 - 1, and dr_eff / dy_par = 1 + y_par/2.
        // Wait: at a flat curve y_par, sum_k ∂DF_s(T)/∂y_k equals the exact parallel
        // derivative of (1 + r_eff + s)^(-T/12) with respect to y_par:
        //   d/dy_par [(1 + r_eff + s)^(-T/12)]
        //     = -(T/12) * DF_s(T) / (1 + r_eff + s) * (1 + y_par / 2)
        // And at the shortest par node T0 = 6m (<= 1 coupon period), r_eff = (1+y/2)^2 - 1
        // depends ONLY on the 6m par node, so KRD_k = 0 for all k > 0!
        let y_par = 0.05_f64;
        let par = vec![
            (6, y_par),
            (12, y_par),
            (24, y_par),
            (60, y_par),
            (120, y_par),
        ];
        let jac = bootstrap_par_to_spot_jacobian(&par, 2).expect("flat curve");
        let r_eff = (1.0 + y_par / 2.0).powi(2) - 1.0;
        let dr_eff_dy = 1.0 + y_par / 2.0;

        for &spread in &[0.0_f64, 0.0175] {
            // Zero-coupon maturing at 6m (shortest node)
            let (pv6, dp6) = jac
                .spread_adjusted_pv_and_par_partials(&[(6, 100.0)], spread)
                .expect("6m zero");
            let expected_pv6 = 100.0 * (1.0 + r_eff + spread).powf(-0.5);
            assert!(
                (pv6 - expected_pv6).abs() < 1e-11,
                "pv6={pv6} vs {expected_pv6}"
            );
            let expected_krd6 = 0.5 * dr_eff_dy / (1.0 + r_eff + spread);
            assert!(
                (-dp6[0].1 / pv6 - expected_krd6).abs() < 1e-11,
                "6m KRD={} vs {expected_krd6}",
                -dp6[0].1 / pv6
            );
            for &(t, d) in &dp6[1..] {
                assert!(
                    d.abs() < 1e-13,
                    "6m zero should have 0 KRD at {t}m, got {d}"
                );
            }

            // Zero-coupon maturing at 10y (120m): sum_k KRD_k == closed-form parallel KRD
            let (pv120, dp120) = jac
                .spread_adjusted_pv_and_par_partials(&[(120, 100.0)], spread)
                .expect("120m zero");
            let expected_pv120 = 100.0 * (1.0 + r_eff + spread).powf(-10.0);
            assert!((pv120 - expected_pv120).abs() < 1e-10);
            let krd_sum: f64 = dp120.iter().map(|&(_, d)| -d / pv120).sum();
            let expected_sum = 10.0 * dr_eff_dy / (1.0 + r_eff + spread);
            assert!(
                (krd_sum - expected_sum).abs() < 1e-10,
                "120m zero sum KRD={krd_sum} vs {expected_sum} (spread={spread})"
            );
        }
    }

    #[test]
    fn spread_adjusted_par_partials_match_independent_fd_rebootstrap() {
        // REQ-204: non-flat curve, coupon bond + interior tenors, spread = 0 and spread = 215bp.
        let par = vec![
            (3, 0.036),
            (12, 0.034),
            (24, 0.0365),
            (60, 0.041),
            (120, 0.0465),
            (360, 0.051),
        ];
        let jac = bootstrap_par_to_spot_jacobian(&par, 2).expect("steep curve");

        // 7-year semiannual 5.5% coupon bond (off-node maturity 84m + intermediate coupons)
        let mut cfs: Vec<(u32, f64)> = (1..=14).map(|k| (k * 6, 2.75)).collect();
        cfs.last_mut().unwrap().1 += 100.0;
        // Also include an odd interior cash flow at 17m
        cfs.push((17, 1.25));

        let dy = 1e-4_f64; // 1 bp
        for &spread in &[0.0_f64, 0.0215] {
            let (pv, partials) = jac
                .spread_adjusted_pv_and_par_partials(&cfs, spread)
                .expect("spread-adjusted partials");

            // At spread == 0, must match key_rate_partials_from_cash_flows bit-for-bit.
            if spread == 0.0 {
                let (pv0, p0) = jac.key_rate_partials_from_cash_flows(&cfs);
                assert_eq!(pv, pv0);
                assert_eq!(partials, p0);
            }

            let reval = |nodes: &[(u32, f64)]| -> f64 {
                let spot = bootstrap_par_to_spot(nodes, 2);
                cfs.iter()
                    .map(|&(t, cf)| {
                        let r = spot.spot_rate(t);
                        cf * (1.0 + r + spread).powf(-(t as f64 / 12.0))
                    })
                    .sum()
            };

            let pv_reval = reval(&par);
            assert!(
                (pv - pv_reval).abs() < 1e-11,
                "PV mismatch at spread={spread}: {pv} vs {pv_reval}"
            );

            for (k, &(tenor, ad_dp)) in partials.iter().enumerate() {
                let mut up = par.clone();
                let mut dn = par.clone();
                up[k].1 += dy;
                dn[k].1 -= dy;
                let fd_dp = (reval(&up) - reval(&dn)) / (2.0 * dy);
                let scale = 1.0_f64.max(fd_dp.abs());
                assert!(
                    (ad_dp - fd_dp).abs() < 1e-6 * scale,
                    "FD mismatch at tenor={tenor}m spread={spread}: ad={ad_dp} fd={fd_dp}"
                );
            }
        }

        // Error rejections
        assert!(
            jac.spread_adjusted_pv_and_par_partials(&cfs, f64::NAN)
                .is_err()
        );
        assert!(
            jac.spread_adjusted_pv_and_par_partials(&[(12, f64::INFINITY)], 0.01)
                .is_err()
        );
        assert!(
            jac.spread_adjusted_pv_and_par_partials(&[(12, 100.0)], -1.5)
                .is_err()
        );
    }
}
