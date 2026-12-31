//! Multi-tenor dollar-KRD reinvestment optimizer (`spec/krd-reinvestment-optimizer`, #449).
//!
//! Uses one canonical rate shock on both liabilities and assets: a shift `∂/∂y_k`
//! of par Treasury node `k` followed by semiannual par-to-spot bootstrapping via
//! [`actuarial_math::interest::SpotCurveJacobian`]. Solves the strictly convex
//! post-purchase dollar-duration QP via [`actuarial_math::optimization::solve_convex_qp`]
//! over `purchase_slice` linear constraints.

use std::collections::{BTreeMap, HashMap};

use actuarial_math::interest::{SpotCurveJacobian, bootstrap_par_to_spot_jacobian};
use actuarial_math::optimization::{QpError, QpOptions, QpProblem, solve_convex_qp};
use nalgebra::{DMatrix, DVector};

use crate::alm::bond_portfolio::BondHolding;
use crate::alm::credit_spread::GradedCreditSpreads;
use crate::alm::mbs::{DefaultModel, MbsHolding};
use crate::alm::reinvestment::{
    AllocationBucket, AssetClassSpec, CashFlowStructure, KrdCandidate, KrdFallbackReason,
    KrdImmunizationConfig, KrdOptimizationEvent, LiabilityKrdSource, LiquidityTier,
    PublishedLiabilityKrd, ReinvestmentStrategy,
};
use crate::alm::types::{AssetPortfolio, MonthlyEconomicData};
use crate::alm::yield_curve::YieldCurve;

/// Inputs required to solve one month's KRD-immunizing reinvestment allocation.
pub struct KrdOptimizeInput<'a> {
    pub config: &'a KrdImmunizationConfig,
    pub strategy: &'a ReinvestmentStrategy,
    pub asset_classes: &'a BTreeMap<String, AssetClassSpec>,
    pub credit_spreads: Option<&'a GradedCreditSpreads>,
    pub portfolio: &'a AssetPortfolio,
    pub published_krd: Option<&'a PublishedLiabilityKrd>,
    pub available_cash: f64,
    pub curve: &'a YieldCurve,
    pub economic_data: &'a MonthlyEconomicData,
    pub spread_delta: f64,
    pub projection_month: u32,
}

/// Result of attempting KRD-immunizing reinvestment optimization for one month.
#[derive(Debug, Clone, PartialEq)]
pub enum KrdOptimizeOutcome {
    /// No liability KRD has been published yet (pre-first-firing); fall through to `rules > default`.
    PreFirstFiring,
    /// Optimization succeeded; `buckets` sum to `1.0` and flow through the R2–R4 purchase loop.
    Optimized {
        buckets: Vec<AllocationBucket>,
        event: KrdOptimizationEvent,
        /// `Some((covered, total, excluded_products))` when optimizing under
        /// `allow_partial_coverage == true` with incomplete block coverage.
        partial_coverage_warning: Option<(usize, usize, Vec<String>)>,
        /// `true` when consuming VA discount-only `krd_profile` (REQ-504).
        is_va_discount_only: bool,
    },
    /// Optimizer refused or failed; caller falls back to `rules > default` and
    /// emits a `Warning` diagnostic folded into `RunManifest.degradation_counts`.
    Fallback { reason: KrdFallbackReason },
}

/// Candidate-level par-shock dollar KRD, AG 53 net yield, and constraint metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateMetrics {
    pub spot_pv_per_par: f64,
    /// Unit-par dollar KRD `-∂V_spot(par=1) / ∂y_k` keyed by par tenor.
    pub dollar_krd_per_par: Vec<(u32, f64)>,
    pub net_yield: f64,
    pub rating: String,
    pub class_key: String,
    pub is_liquid: bool,
}

/// Scheduled `(month, cash_flow)` entries for a bullet or floating bond (REQ-203).
///
/// - **Bullet (`reset_interval_months == None`):** semiannual coupons + maturity par.
/// - **Floating (`reset_interval_months == Some(n)`):** coupon accrued to next reset + par at reset.
pub fn bond_cash_flows_raw(
    par_value: f64,
    coupon_rate: f64,
    remaining_months: u32,
    reset_interval_months: Option<u32>,
) -> Vec<(u32, f64)> {
    if remaining_months == 0 || par_value == 0.0 {
        return Vec::new();
    }
    if let Some(reset) = reset_interval_months {
        let step = reset.max(1);
        let to_reset = match remaining_months % step {
            0 => step,
            r => r,
        }
        .min(remaining_months);
        let cf = par_value * (1.0 + coupon_rate * (f64::from(to_reset) / 12.0));
        return vec![(to_reset, cf)];
    }
    let semiannual_coupon = par_value * coupon_rate / 2.0;
    let m_next = match remaining_months % 6 {
        0 => 6,
        r => r,
    };
    let mut cfs = Vec::with_capacity(((remaining_months - m_next) / 6 + 1) as usize);
    let mut m = m_next;
    while m <= remaining_months {
        let cf = semiannual_coupon
            + if m == remaining_months {
                par_value
            } else {
                0.0
            };
        cfs.push((m, cf));
        m += 6;
    }
    if cfs.last().is_none_or(|&(t, _)| t != remaining_months) {
        cfs.push((remaining_months, par_value));
    }
    cfs
}

/// Extract scheduled `(month, cash_flow)` entries for an existing [`BondHolding`] (REQ-203).
pub fn bond_cash_flows(holding: &BondHolding) -> Vec<(u32, f64)> {
    bond_cash_flows_raw(
        holding.par_value,
        holding.coupon_rate,
        holding.remaining_months,
        holding.reset_interval_months,
    )
}

/// Extract base-PSA `(month, cash_flow)` entries for an [`MbsHolding`] (REQ-203).
pub fn mbs_cash_flows(holding: &MbsHolding) -> Vec<(u32, f64)> {
    holding
        .project_base_cash_flows()
        .into_iter()
        .enumerate()
        .filter_map(|(idx, cf)| (cf != 0.0).then_some(((idx + 1) as u32, cf)))
        .collect()
}

/// Resolve the valuation spread for an existing holding, mirroring
/// `BondPortfolioAssetModel::valuation_spread`.
pub fn resolve_valuation_spread(
    credit_spreads: Option<&GradedCreditSpreads>,
    asset_classes: &BTreeMap<String, AssetClassSpec>,
    rating: &str,
    asset_class: &str,
    tenor_months: u32,
    month: u32,
    purchase_spread: f64,
) -> f64 {
    let Some(cs) = credit_spreads else {
        return if asset_classes.contains_key(asset_class) {
            purchase_spread
        } else {
            0.0
        };
    };
    if let Some(spread) = cs.try_spread(rating, asset_class, tenor_months, month) {
        return spread;
    }
    if asset_classes.contains_key(asset_class) {
        purchase_spread
    } else {
        cs.spread(rating, asset_class, tenor_months, month)
    }
}

/// Compute existing invested portfolio spot PV `A_0` (**cash excluded**) and exact
/// par-curve dollar KRD vector `D_0 = -∂V_0^spot / ∂y` via [`SpotCurveJacobian`]
/// (REQ-201, REQ-202, REQ-301).
pub fn portfolio_par_dollar_krd(
    portfolio: &AssetPortfolio,
    jac: &SpotCurveJacobian,
    credit_spreads: Option<&GradedCreditSpreads>,
    asset_classes: &BTreeMap<String, AssetClassSpec>,
    month: u32,
) -> Result<(f64, Vec<(u32, f64)>), String> {
    let tenors = jac.par_tenors();
    let mut a0_pv = 0.0_f64;
    let mut d0 = vec![0.0_f64; tenors.len()];
    let mut accum = |label: &str, cfs: &[(u32, f64)], spread: f64| -> Result<(), String> {
        if cfs.is_empty() {
            return Ok(());
        }
        let (pv, partials) = jac
            .spread_adjusted_pv_and_par_partials(cfs, spread)
            .map_err(|e| format!("{label} par-KRD failed: {e}"))?;
        a0_pv += pv;
        for (dst, &(_, dp)) in d0.iter_mut().zip(&partials) {
            *dst += -dp;
        }
        Ok(())
    };
    for b in &portfolio.bonds {
        let sp = resolve_valuation_spread(
            credit_spreads,
            asset_classes,
            &b.rating,
            &b.asset_class,
            b.remaining_months,
            month,
            b.purchase_spread,
        );
        accum(&format!("bond '{}'", b.holding_id), &bond_cash_flows(b), sp)?;
    }
    for m in &portfolio.mbs {
        let sp = resolve_valuation_spread(
            credit_spreads,
            asset_classes,
            &m.rating,
            &m.asset_class,
            m.remaining_months,
            month,
            m.purchase_spread,
        );
        accum(&format!("MBS '{}'", m.holding_id), &mbs_cash_flows(m), sp)?;
    }
    Ok((a0_pv, tenors.iter().copied().zip(d0).collect()))
}

/// Compute unit-par (`par = 1.0`) par-shock dollar KRD, AG 53 net yield, and
/// constraint metadata for a single reinvestment [`KrdCandidate`] (REQ-202, REQ-203).
#[allow(clippy::too_many_arguments)]
pub fn candidate_unit_par_krd_and_yield(
    candidate: &KrdCandidate,
    strategy: &ReinvestmentStrategy,
    asset_classes: &BTreeMap<String, AssetClassSpec>,
    credit_spreads: Option<&GradedCreditSpreads>,
    curve: &YieldCurve,
    jac: &SpotCurveJacobian,
    economic_data: &MonthlyEconomicData,
    spread_delta: f64,
    projection_month: u32,
) -> Result<CandidateMetrics, String> {
    let tenor = candidate.tenor_months;
    let base_rate = curve.rate_at(tenor);

    let (cfs, spread, net_yield, rating, class_key, is_liquid) = match candidate
        .class
        .as_deref()
        .and_then(|name| asset_classes.get(name).map(|spec| (name, spec)))
    {
        Some((name, spec)) => {
            let spliced = spec.spliced_spread_at(tenor, spread_delta);
            let is_liquid = spec.liquidity_tier == LiquidityTier::Liquid;
            let charges = spec.default_charge() + spec.investment_expense;
            let (cfs, gross_y) = match &spec.structure {
                CashFlowStructure::Amortizing {
                    prepayment,
                    ramp_months,
                    recovery_lag_months,
                    max_cdr,
                } => {
                    let mut m = MbsHolding::new(
                        1.0,
                        1.0,
                        base_rate + spliced,
                        tenor,
                        tenor,
                        &spec.rating,
                        name,
                    );
                    m.prepayment_model = prepayment.clone();
                    m.default_model = (spec.p_default > 0.0).then(|| {
                        let d = DefaultModel::default();
                        DefaultModel {
                            base_cdr: spec.p_default,
                            loss_severity: 1.0 - spec.recovery,
                            ramp_months: ramp_months.unwrap_or(d.ramp_months),
                            recovery_lag_months: recovery_lag_months
                                .unwrap_or(d.recovery_lag_months),
                            max_cdr: max_cdr.unwrap_or(d.max_cdr),
                        }
                    });
                    m.projection_month = projection_month;
                    m.purchase_spread = spliced;
                    m.purchase_month = projection_month;
                    (mbs_cash_flows(&m), base_rate + spliced)
                }
                CashFlowStructure::Floating {
                    reset_interval_months,
                } => {
                    let cpn = economic_data.risk_free_rate + spliced;
                    (
                        bond_cash_flows_raw(1.0, cpn, tenor, Some(*reset_interval_months)),
                        cpn,
                    )
                }
                CashFlowStructure::Bullet => {
                    let cpn = base_rate + spliced;
                    (bond_cash_flows_raw(1.0, cpn, tenor, None), cpn)
                }
            };
            (
                cfs,
                spliced,
                gross_y - charges,
                spec.rating.clone(),
                name.to_string(),
                is_liquid,
            )
        }
        None => {
            let sp = credit_spreads.map_or(0.0, |cs| {
                cs.spread(
                    &strategy.purchase_rating,
                    &strategy.purchase_asset_class,
                    tenor,
                    projection_month,
                )
            });
            let cpn = base_rate + sp;
            (
                bond_cash_flows_raw(1.0, cpn, tenor, None),
                sp,
                cpn,
                strategy.purchase_rating.clone(),
                strategy.purchase_asset_class.clone(),
                true,
            )
        }
    };

    let (pv, partials) = jac
        .spread_adjusted_pv_and_par_partials(&cfs, spread)
        .map_err(|e| format!("candidate '{class_key}@{tenor}m' par-KRD failed: {e}"))?;
    Ok(CandidateMetrics {
        spot_pv_per_par: pv,
        dollar_krd_per_par: partials.into_iter().map(|(t, dp)| (t, -dp)).collect(),
        net_yield,
        rating,
        class_key,
        is_liquid,
    })
}

/// Solve one month's multi-tenor dollar-KRD reinvestment allocation
/// (`spec/krd-reinvestment-optimizer` REQ-205, REQ-301–303, REQ-502–505).
pub fn optimize_krd_reinvestment(input: &KrdOptimizeInput<'_>) -> KrdOptimizeOutcome {
    let Some(published) = input.published_krd else {
        return KrdOptimizeOutcome::PreFirstFiring;
    };
    let cfg = input.config;

    // 1. Freshness guard (REQ-502).
    let age_months = input.projection_month.saturating_sub(published.as_of_month);
    if let Some(max_age) = cfg.max_krd_age_months
        && age_months > max_age
    {
        return KrdOptimizeOutcome::Fallback {
            reason: KrdFallbackReason::StaleLiabilityKrd {
                age_months,
                max_age_months: max_age,
            },
        };
    }

    // 2. Full-block coverage guard (REQ-503).
    let mut partial_coverage_warning = None;
    let mut partial_coverage_ratio = None;
    if published.covered_policies < published.total_inforce_policies {
        if !cfg.allow_partial_coverage {
            return KrdOptimizeOutcome::Fallback {
                reason: KrdFallbackReason::PartialLiabilityCoverage {
                    covered: published.covered_policies,
                    total: published.total_inforce_policies,
                },
            };
        }
        partial_coverage_ratio =
            Some((published.covered_policies, published.total_inforce_policies));
        partial_coverage_warning = Some((
            published.covered_policies,
            published.total_inforce_policies,
            published.excluded_products.clone(),
        ));
    }

    // 3. Validate liability inputs & investable cash (REQ-505).
    if !(published.liability_pv.is_finite() && published.liability_pv > 0.0)
        || published.key_rate.is_empty()
        || published.key_rate.iter().any(|&(_, v)| !v.is_finite())
        || !(input.available_cash.is_finite() && input.available_cash > 0.0)
    {
        return KrdOptimizeOutcome::Fallback {
            reason: KrdFallbackReason::InvalidLiabilityInput {
                detail: format!(
                    "liability_pv={}, tenors={}, available_cash={}",
                    published.liability_pv,
                    published.key_rate.len(),
                    input.available_cash
                ),
            },
        };
    }

    // 4. Unified par-to-spot Jacobian on live month curve (REQ-201).
    let jac = match bootstrap_par_to_spot_jacobian(input.curve.tenors(), 2) {
        Ok(j) => j,
        Err(e) => {
            return KrdOptimizeOutcome::Fallback {
                reason: KrdFallbackReason::CurveBootstrapError {
                    detail: e.to_string(),
                },
            };
        }
    };

    // 5. Exact tenor alignment by u32 (REQ-205 — never positional zip).
    let curve_idx_map: HashMap<u32, usize> = jac
        .par_tenors()
        .iter()
        .enumerate()
        .map(|(idx, &t)| (t, idx))
        .collect();
    let mut matched: Vec<(u32, usize, f64)> = Vec::new();
    let mut unmatched_liability_tenors: Vec<u32> = Vec::new();
    for &(tenor, krd) in &published.key_rate {
        if let Some(&cidx) = curve_idx_map.get(&tenor) {
            matched.push((tenor, cidx, krd));
        } else {
            unmatched_liability_tenors.push(tenor);
        }
    }
    matched.sort_by_key(|&(t, _, _)| t);
    unmatched_liability_tenors.sort_unstable();
    if matched.is_empty() {
        return KrdOptimizeOutcome::Fallback {
            reason: KrdFallbackReason::NoMatchedTenors,
        };
    }

    // 6. Existing portfolio spot PV A_0 (cash excluded) & dollar KRD D_0.
    let (a0, d0_full) = match portfolio_par_dollar_krd(
        input.portfolio,
        &jac,
        input.credit_spreads,
        input.asset_classes,
        input.projection_month,
    ) {
        Ok(v) => v,
        Err(detail) => {
            return KrdOptimizeOutcome::Fallback {
                reason: KrdFallbackReason::SolverError { detail },
            };
        }
    };

    // 7. Candidate unit-par dollar KRD columns and AG 53 net yields.
    let n = cfg.candidates.len();
    let m = matched.len();
    let mut candidates_meta = Vec::with_capacity(n);
    for cand in &cfg.candidates {
        match candidate_unit_par_krd_and_yield(
            cand,
            input.strategy,
            input.asset_classes,
            input.credit_spreads,
            input.curve,
            &jac,
            input.economic_data,
            input.spread_delta,
            input.projection_month,
        ) {
            Ok(meta) => candidates_meta.push(meta),
            Err(detail) => {
                return KrdOptimizeOutcome::Fallback {
                    reason: KrdFallbackReason::SolverError { detail },
                };
            }
        }
    }

    // 8. Dollar-duration QP (REQ-301):
    //    r(w) = (D_0 + dA * K_cand * w - L * K_liab) / A_inv = alpha * K_cand * w - d_need
    let da = input.available_cash;
    let a_inv = a0 + da;
    let alpha = da / a_inv;
    let d0 = DVector::from_iterator(m, matched.iter().map(|&(_, idx, _)| d0_full[idx].1));
    let d_liab = DVector::from_iterator(
        m,
        matched
            .iter()
            .map(|&(_, _, krd)| published.liability_pv * krd),
    );
    let d_need = (&d_liab - &d0) / a_inv;

    let k_cand = DMatrix::from_fn(m, n, |r, c| {
        candidates_meta[c].dollar_krd_per_par[matched[r].1].1
    });
    let y_vec = DVector::from_iterator(n, candidates_meta.iter().map(|c| c.net_yield));
    let wk = DMatrix::from_fn(m, n, |r, c| {
        // allow-silent-default: omitted tenor weights default to uniform 1.0 (REQ-301)
        let wt = cfg.tenor_weights.get(&matched[r].0).copied().unwrap_or(1.0);
        k_cand[(r, c)] * wt
    });
    let h = k_cand.transpose() * &wk * (2.0 * alpha * alpha)
        + DMatrix::identity(n, n) * (2.0 * cfg.regularization);
    let g = -(wk.transpose() * &d_need) * (2.0 * alpha) - &y_vec * (cfg.yield_weight * alpha);

    // 9. Build purchase_slice linear inequalities with audit labels (REQ-303).
    let lower = DVector::from_iterator(
        n,
        cfg.candidates.iter().map(|c| {
            // allow-silent-default: omitted candidate lower bound defaults to simplex 0.0 (REQ-302)
            c.min_weight.unwrap_or(0.0)
        }),
    );
    let upper = DVector::from_iterator(
        n,
        cfg.candidates.iter().map(|c| {
            // allow-silent-default: omitted candidate upper bound defaults to simplex 1.0 (REQ-302)
            c.max_weight.unwrap_or(1.0)
        }),
    );

    let mut ineq_rows: Vec<(Vec<f64>, f64, String)> = Vec::new();
    for (rating, &cap) in &cfg.max_rating_weights {
        let row: Vec<f64> = candidates_meta
            .iter()
            .map(|c| if c.rating == *rating { 1.0 } else { 0.0 })
            .collect();
        if row.iter().any(|&v| v != 0.0) {
            ineq_rows.push((row, cap, format!("rating_cap:{rating}")));
        }
    }
    let mut class_caps = cfg.max_class_weights.clone();
    if let Some(uniform) = cfg.max_single_class_weight {
        for meta in &candidates_meta {
            class_caps
                .entry(meta.class_key.clone())
                .and_modify(|c| *c = c.min(uniform))
                .or_insert(uniform);
        }
    }
    for (class, cap) in class_caps {
        let row: Vec<f64> = candidates_meta
            .iter()
            .map(|c| if c.class_key == class { 1.0 } else { 0.0 })
            .collect();
        if row.iter().any(|&v| v != 0.0) {
            ineq_rows.push((row, cap, format!("class_cap:{class}")));
        }
    }
    if let Some(min_liq) = cfg.min_liquid_weight {
        let row: Vec<f64> = candidates_meta
            .iter()
            .map(|c| if c.is_liquid { -1.0 } else { 0.0 })
            .collect();
        if !row.iter().any(|&v| v != 0.0) && min_liq > 0.0 {
            return KrdOptimizeOutcome::Fallback {
                reason: KrdFallbackReason::Infeasible {
                    detail: format!("min_liquid_weight={min_liq} but no liquid candidates exist"),
                },
            };
        }
        if row.iter().any(|&v| v != 0.0) {
            ineq_rows.push((row, -min_liq, "min_liquid_weight".to_string()));
        }
    }
    if let Some(max_illiq) = cfg.max_illiquid_weight {
        let row: Vec<f64> = candidates_meta
            .iter()
            .map(|c| if !c.is_liquid { 1.0 } else { 0.0 })
            .collect();
        if row.iter().any(|&v| v != 0.0) {
            ineq_rows.push((row, max_illiq, "max_illiquid_weight".to_string()));
        }
    }
    if let Some(min_y) = cfg.min_net_yield {
        ineq_rows.push((
            y_vec.iter().map(|&yv| -yv).collect(),
            -min_y,
            "min_net_yield".to_string(),
        ));
    }

    let prob = QpProblem {
        h,
        g,
        eq_a: DMatrix::from_element(1, n, 1.0),
        eq_b: DVector::from_element(1, 1.0),
        ineq_a: DMatrix::from_fn(ineq_rows.len(), n, |r, c| ineq_rows[r].0[c]),
        ineq_b: DVector::from_iterator(ineq_rows.len(), ineq_rows.iter().map(|r| r.1)),
        lower: Some(lower),
        upper: Some(upper),
    };

    let sol = match solve_convex_qp(&prob, QpOptions::default()) {
        Ok(s) => s,
        Err(QpError::Infeasible(detail)) => {
            return KrdOptimizeOutcome::Fallback {
                reason: KrdFallbackReason::Infeasible { detail },
            };
        }
        Err(e) => {
            return KrdOptimizeOutcome::Fallback {
                reason: KrdFallbackReason::SolverError {
                    detail: e.to_string(),
                },
            };
        }
    };

    let mut w = sol.w.clone();
    for j in 0..n {
        if w[j] < 0.0 && w[j] >= -1e-9 {
            w[j] = 0.0;
        }
    }
    let w_sum: f64 = w.iter().sum();
    if !(w_sum.is_finite() && w_sum > 0.0) {
        return KrdOptimizeOutcome::Fallback {
            reason: KrdFallbackReason::SolverError {
                detail: format!("invalid normalized weight sum {w_sum}"),
            },
        };
    }
    w /= w_sum;

    // 10. Pre/post residuals, binding constraints, and synthetic AllocationBuckets.
    let pre_dollar_gap = &d0 - &d_liab;
    let post_dollar_gap = &d0 + (&k_cand * &w) * da - &d_liab;
    let mut binding_constraints: Vec<String> = sol
        .active_inequalities
        .iter()
        .map(|&i| ineq_rows[i].2.clone())
        .collect();
    for &j in &sol.active_lower_bounds {
        if cfg.candidates[j].min_weight.is_some_and(|lw| lw > 0.0) {
            binding_constraints.push(format!(
                "min_weight:{}@{}m",
                candidates_meta[j].class_key, cfg.candidates[j].tenor_months
            ));
        }
    }
    for &j in &sol.active_upper_bounds {
        if cfg.candidates[j].max_weight.is_some_and(|uw| uw < 1.0) {
            binding_constraints.push(format!(
                "max_weight:{}@{}m",
                candidates_meta[j].class_key, cfg.candidates[j].tenor_months
            ));
        }
    }

    let buckets: Vec<AllocationBucket> = cfg
        .candidates
        .iter()
        .enumerate()
        .filter(|&(j, _)| w[j] > 1e-12)
        .map(|(j, cand)| AllocationBucket {
            tenor_months: cand.tenor_months,
            weight: w[j],
            label: None,
            class: cand.class.clone(),
        })
        .collect();

    let event = KrdOptimizationEvent::Optimized {
        month: input.projection_month,
        krd_as_of_month: published.as_of_month,
        krd_age_months: age_months,
        source: published.source,
        pre_l2_mismatch: (&pre_dollar_gap / a_inv).norm(),
        post_l2_mismatch: (&post_dollar_gap / a_inv).norm(),
        pre_dv01_mismatch: pre_dollar_gap.norm() * 1e-4,
        post_dv01_mismatch: post_dollar_gap.norm() * 1e-4,
        residual_dv01_by_tenor: matched
            .iter()
            .enumerate()
            .map(|(i, &(t, _, _))| (t, post_dollar_gap[i] * 1e-4))
            .collect(),
        unmatched_liability_tenors,
        expected_net_yield: y_vec.dot(&w),
        binding_constraints,
        partial_coverage_ratio,
    };

    KrdOptimizeOutcome::Optimized {
        buckets,
        event,
        partial_coverage_warning,
        is_va_discount_only: published.source == LiabilityKrdSource::VaDiscountOnly,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alm::mbs::PrepaymentModel;
    use crate::alm::reinvestment::TenorSpread;
    use actuarial_math::interest::bootstrap_par_to_spot;

    fn base_par_nodes() -> Vec<(u32, f64)> {
        vec![
            (3, 0.036),
            (12, 0.035),
            (24, 0.037),
            (60, 0.041),
            (120, 0.046),
            (360, 0.050),
        ]
    }

    fn base_econ(nodes: Vec<(u32, f64)>) -> (YieldCurve, MonthlyEconomicData) {
        let curve = YieldCurve::new(nodes);
        let econ = MonthlyEconomicData {
            month: 1,
            risk_free_rate: 0.036,
            credit_spread: 0.012,
            yield_curve: Some(curve.clone()),
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        };
        (curve, econ)
    }

    fn cand(tenor_months: u32, class: Option<&str>) -> KrdCandidate {
        KrdCandidate {
            tenor_months,
            class: class.map(String::from),
            min_weight: None,
            max_weight: None,
        }
    }

    fn make_class(
        rating: &str,
        spreads: &[(u32, f64)],
        p_def: f64,
        rec: f64,
        exp: f64,
        tier: LiquidityTier,
        structure: CashFlowStructure,
    ) -> AssetClassSpec {
        AssetClassSpec {
            rating: rating.into(),
            entry_spreads: spreads
                .iter()
                .map(|&(tenor_months, spread)| TenorSpread {
                    tenor_months,
                    spread,
                })
                .collect(),
            p_default: p_def,
            recovery: rec,
            investment_expense: exp,
            equity_like: false,
            liquidity_tier: tier,
            spread_beta: 0.8,
            spread_floor: None,
            spread_cap: None,
            structure,
            pik: None,
        }
    }

    fn sample_classes() -> BTreeMap<String, AssetClassSpec> {
        BTreeMap::from([
            (
                "public_ig".into(),
                make_class(
                    "1",
                    &[(12, 0.008), (360, 0.012)],
                    0.0005,
                    0.45,
                    0.0010,
                    LiquidityTier::Liquid,
                    CashFlowStructure::Bullet,
                ),
            ),
            (
                "direct_lending".into(),
                make_class(
                    "2",
                    &[(60, 0.028)],
                    0.0040,
                    0.40,
                    0.0035,
                    LiquidityTier::StressUnsellable,
                    CashFlowStructure::Floating {
                        reset_interval_months: 3,
                    },
                ),
            ),
            (
                "private_abf".into(),
                make_class(
                    "2",
                    &[(120, 0.022)],
                    0.0020,
                    0.50,
                    0.0025,
                    LiquidityTier::Restricted,
                    CashFlowStructure::Amortizing {
                        prepayment: PrepaymentModel::default(),
                        ramp_months: None,
                        recovery_lag_months: None,
                        max_cdr: None,
                    },
                ),
            ),
        ])
    }

    fn empty_portfolio(cash: f64) -> AssetPortfolio {
        AssetPortfolio {
            cash,
            book_value: cash,
            market_value: cash,
            bonds: vec![],
            mbs: vec![],
            swaps: vec![],
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: vec![],
            sale_events: vec![],
            liquidation_shortfalls: vec![],
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: vec![],
            allocation_source: None,
            dynamic_events: vec![],
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        }
    }

    fn sample_krd_config() -> KrdImmunizationConfig {
        KrdImmunizationConfig {
            candidates: [12, 24, 60, 120, 360]
                .into_iter()
                .map(|t| cand(t, Some("public_ig")))
                .collect(),
            key_rate: None,
            yield_weight: 0.0,
            regularization: 1e-10,
            tenor_weights: BTreeMap::new(),
            max_rating_weights: BTreeMap::new(),
            max_class_weights: BTreeMap::new(),
            max_single_class_weight: None,
            min_liquid_weight: None,
            max_illiquid_weight: None,
            min_net_yield: None,
            max_krd_age_months: Some(12),
            allow_partial_coverage: false,
        }
    }

    fn run_opt(
        cfg: &KrdImmunizationConfig,
        classes: &BTreeMap<String, AssetClassSpec>,
        port: &AssetPortfolio,
        pk: Option<&PublishedLiabilityKrd>,
        available_cash: f64,
        econ: &MonthlyEconomicData,
        month: u32,
    ) -> KrdOptimizeOutcome {
        optimize_krd_reinvestment(&KrdOptimizeInput {
            config: cfg,
            strategy: &ReinvestmentStrategy::standard(),
            asset_classes: classes,
            credit_spreads: None,
            portfolio: port,
            published_krd: pk,
            available_cash,
            curve: econ.yield_curve.as_ref().expect("econ has curve"),
            economic_data: econ,
            spread_delta: 0.0,
            projection_month: month,
        })
    }

    #[test]
    fn candidate_par_krd_matches_zero_coupon_closed_form_and_independent_fd() {
        let par = base_par_nodes();
        let (curve, econ) = base_econ(par.clone());
        let jac = bootstrap_par_to_spot_jacobian(&par, 2).unwrap();
        let classes = sample_classes();
        let strategy = ReinvestmentStrategy::standard();
        let dy = 1e-4_f64;

        // 1. Zero-coupon closed form on flat curve.
        let flat = vec![(6, 0.045), (24, 0.045), (60, 0.045)];
        let flat_jac = bootstrap_par_to_spot_jacobian(&flat, 2).unwrap();
        let mut zcb_port = empty_portfolio(0.0);
        zcb_port.bonds.push(BondHolding {
            holding_id: "zcb".into(),
            par_value: 100.0,
            coupon_rate: 0.0,
            remaining_months: 60,
            purchase_yield: 0.045,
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
        let (z_pv, z_dkrd) =
            portfolio_par_dollar_krd(&zcb_port, &flat_jac, None, &classes, 0).unwrap();
        let r_eff = (1.0 + 0.045_f64 / 2.0).powi(2) - 1.0;
        let expected_sum_krd = 5.0 * (1.0 + 0.045 / 2.0) / (1.0 + r_eff);
        let actual_sum_krd: f64 = z_dkrd.iter().map(|&(_, d)| d / z_pv).sum();
        assert!((actual_sum_krd - expected_sum_krd).abs() < 1e-10);

        // 2. Bullet, Floating (3m reset), and Amortizing candidate columns vs FD re-bootstrap.
        for (c, label) in [
            (cand(120, Some("public_ig")), "bullet"),
            (cand(60, Some("direct_lending")), "floating"),
            (cand(120, Some("private_abf")), "amortizing"),
        ] {
            let meta = candidate_unit_par_krd_and_yield(
                &c, &strategy, &classes, None, &curve, &jac, &econ, 0.0, 1,
            )
            .expect(label);
            let spec = &classes[c.class.as_ref().unwrap()];
            let spread = spec.spliced_spread_at(c.tenor_months, 0.0);
            let cfs = match &spec.structure {
                CashFlowStructure::Bullet => bond_cash_flows_raw(
                    1.0,
                    curve.rate_at(c.tenor_months) + spread,
                    c.tenor_months,
                    None,
                ),
                CashFlowStructure::Floating {
                    reset_interval_months,
                } => bond_cash_flows_raw(
                    1.0,
                    econ.risk_free_rate + spread,
                    c.tenor_months,
                    Some(*reset_interval_months),
                ),
                CashFlowStructure::Amortizing { prepayment, .. } => {
                    let mut m = MbsHolding::new(
                        1.0,
                        1.0,
                        curve.rate_at(c.tenor_months) + spread,
                        c.tenor_months,
                        c.tenor_months,
                        &spec.rating,
                        label,
                    );
                    m.prepayment_model = prepayment.clone();
                    m.default_model = Some(DefaultModel {
                        base_cdr: spec.p_default,
                        loss_severity: 1.0 - spec.recovery,
                        ..DefaultModel::default()
                    });
                    mbs_cash_flows(&m)
                }
            };
            let reval = |nodes: &[(u32, f64)]| -> f64 {
                let spot = bootstrap_par_to_spot(nodes, 2);
                cfs.iter()
                    .map(|&(t, cf)| {
                        cf * (1.0 + spot.spot_rate(t) + spread).powf(-(f64::from(t) / 12.0))
                    })
                    .sum()
            };
            for (k, &(tenor, ad_dkrd)) in meta.dollar_krd_per_par.iter().enumerate() {
                let (mut up, mut dn) = (par.clone(), par.clone());
                up[k].1 += dy;
                dn[k].1 -= dy;
                let fd_dkrd = -(reval(&up) - reval(&dn)) / (2.0 * dy);
                assert!(
                    (ad_dkrd - fd_dkrd).abs() < 1e-5 * 1.0_f64.max(fd_dkrd.abs()),
                    "{label} {tenor}m: ad={ad_dkrd} fd={fd_dkrd}"
                );
            }
            if label == "floating" {
                let total: f64 = meta.dollar_krd_per_par.iter().map(|&(_, d)| d).sum();
                assert!(total > 0.20 && total < 0.30, "floating total KRD={total}");
                assert!(meta.dollar_krd_per_par.last().unwrap().1.abs() < 1e-12);
            }
        }
    }

    #[test]
    fn dollar_duration_scaling_and_retained_cash_invariance() {
        let par = base_par_nodes();
        let (_curve, econ) = base_econ(par.clone());
        let classes = sample_classes();
        let cfg = sample_krd_config();
        let jac = bootstrap_par_to_spot_jacobian(&par, 2).unwrap();
        let (_, krd_barbell) = jac
            .key_rate_durations_from_cash_flows(&[(24, 700_000.0), (360, 900_000.0)])
            .unwrap();

        let solve_case = |liab_pv: f64, cash: f64| -> (Vec<AllocationBucket>, f64) {
            let pk = PublishedLiabilityKrd {
                as_of_month: 0,
                liability_pv: liab_pv,
                key_rate: krd_barbell.clone(),
                source: LiabilityKrdSource::UlAdSinglePass,
                covered_policies: 10,
                total_inforce_policies: 10,
                excluded_products: vec![],
            };
            match run_opt(
                &cfg,
                &classes,
                &empty_portfolio(cash),
                Some(&pk),
                1_000_000.0,
                &econ,
                1,
            ) {
                KrdOptimizeOutcome::Optimized {
                    buckets,
                    event:
                        KrdOptimizationEvent::Optimized {
                            post_dv01_mismatch, ..
                        },
                    ..
                } => (buckets, post_dv01_mismatch),
                other => panic!("expected Optimized, got {other:?}"),
            }
        };

        let (b_cash0, dv01_0) = solve_case(1_000_000.0, 0.0);
        let (b_cash5m, dv01_5m) = solve_case(1_000_000.0, 5_000_000.0);
        assert_eq!(b_cash0, b_cash5m);
        assert_eq!(dv01_0, dv01_5m);

        let w30 = |bs: &[AllocationBucket]| -> f64 {
            bs.iter()
                .filter(|b| b.tenor_months == 360)
                .map(|b| b.weight)
                .sum()
        };
        let (b_surplus, _) = solve_case(500_000.0, 0.0);
        let (b_deficit, _) = solve_case(1_500_000.0, 0.0);
        assert!(w30(&b_surplus) < w30(&b_cash0) - 0.10);
        assert!(w30(&b_deficit) > w30(&b_cash0) + 0.10);
    }

    #[test]
    fn krd_optimizer_beats_scalar_duration_under_steepener_and_flattener_shocks() {
        let par = base_par_nodes();
        let (curve, econ) = base_econ(par.clone());
        let jac = bootstrap_par_to_spot_jacobian(&par, 2).unwrap();
        let classes = sample_classes();
        let strategy = ReinvestmentStrategy::standard();
        let cfg = sample_krd_config();

        // Realistic barbell liability stream (heavy 2y + semiannual payouts + 30y tail).
        let mut raw_cfs: Vec<(u32, f64)> = vec![(24, 520_000.0)];
        for k in 1..=60 {
            raw_cfs.push((k * 6, 12_500.0));
        }
        raw_cfs.push((360, 500_000.0));
        let (liab_pv, liab_krd) = jac.key_rate_durations_from_cash_flows(&raw_cfs).unwrap();
        let liab_parallel_dur: f64 = liab_krd.iter().map(|&(_, d)| d).sum();

        let pk = PublishedLiabilityKrd {
            as_of_month: 0,
            liability_pv: liab_pv,
            key_rate: liab_krd.clone(),
            source: LiabilityKrdSource::UlAdSinglePass,
            covered_policies: 1,
            total_inforce_policies: 1,
            excluded_products: vec![],
        };
        let (krd_buckets, krd_dv01) = match run_opt(
            &cfg,
            &classes,
            &empty_portfolio(0.0),
            Some(&pk),
            liab_pv,
            &econ,
            1,
        ) {
            KrdOptimizeOutcome::Optimized {
                buckets,
                event:
                    KrdOptimizationEvent::Optimized {
                        post_dv01_mismatch, ..
                    },
                ..
            } => (buckets, post_dv01_mismatch),
            other => panic!("expected Optimized, got {other:?}"),
        };

        // Scalar duration-matched belly portfolio (5y + 10y matching parallel duration).
        let m60 = candidate_unit_par_krd_and_yield(
            &cfg.candidates[2],
            &strategy,
            &classes,
            None,
            &curve,
            &jac,
            &econ,
            0.0,
            1,
        )
        .unwrap();
        let m120 = candidate_unit_par_krd_and_yield(
            &cfg.candidates[3],
            &strategy,
            &classes,
            None,
            &curve,
            &jac,
            &econ,
            0.0,
            1,
        )
        .unwrap();
        let d60: f64 = m60.dollar_krd_per_par.iter().map(|&(_, d)| d).sum();
        let d120: f64 = m120.dollar_krd_per_par.iter().map(|&(_, d)| d).sum();
        let w120 = ((liab_parallel_dur - d60) / (d120 - d60)).clamp(0.0, 1.0);
        let scalar_buckets = vec![
            AllocationBucket {
                tenor_months: 60,
                weight: 1.0 - w120,
                label: None,
                class: Some("public_ig".into()),
            },
            AllocationBucket {
                tenor_months: 120,
                weight: w120,
                label: None,
                class: Some("public_ig".into()),
            },
        ];

        let scalar_dv01: f64 = (0..par.len())
            .map(|k| {
                let d_a = liab_pv
                    * ((1.0 - w120) * m60.dollar_krd_per_par[k].1
                        + w120 * m120.dollar_krd_per_par[k].1);
                ((d_a - liab_pv * liab_krd[k].1) * 1e-4).powi(2)
            })
            .sum::<f64>()
            .sqrt();
        assert!(
            krd_dv01 < scalar_dv01 * 0.40,
            "krd={krd_dv01:.2} vs scalar={scalar_dv01:.2}"
        );

        let build_bonds = |buckets: &[AllocationBucket]| -> Vec<(Vec<(u32, f64)>, f64)> {
            let spec = &classes["public_ig"];
            buckets
                .iter()
                .map(|b| {
                    let sp = spec.spliced_spread_at(b.tenor_months, 0.0);
                    let cfs = bond_cash_flows_raw(
                        liab_pv * b.weight,
                        curve.rate_at(b.tenor_months) + sp,
                        b.tenor_months,
                        None,
                    );
                    (cfs, sp)
                })
                .collect()
        };
        let (krd_bonds, scalar_bonds) = (build_bonds(&krd_buckets), build_bonds(&scalar_buckets));
        let reval_assets = |bonds: &[(Vec<(u32, f64)>, f64)], nodes: &[(u32, f64)]| -> f64 {
            let spot = bootstrap_par_to_spot(nodes, 2);
            bonds
                .iter()
                .map(|(cfs, sp)| {
                    cfs.iter()
                        .map(|&(t, cf)| {
                            cf * (1.0 + spot.spot_rate(t) + sp).powf(-(f64::from(t) / 12.0))
                        })
                        .sum::<f64>()
                })
                .sum()
        };
        let reval_liab = |nodes: &[(u32, f64)]| -> f64 {
            let spot = bootstrap_par_to_spot(nodes, 2);
            raw_cfs
                .iter()
                .map(|&(t, cf)| cf * spot.discount_factor(t))
                .sum()
        };
        let (a_krd_0, a_sca_0, l_0) = (
            reval_assets(&krd_bonds, &par),
            reval_assets(&scalar_bonds, &par),
            reval_liab(&par),
        );

        let shocks: [(&str, [f64; 6]); 4] = [
            ("parallel_10bp", [0.0010; 6]),
            (
                "steepener_10bp",
                [-0.0010, -0.0008, -0.0005, 0.0, 0.0005, 0.0010],
            ),
            (
                "steepener_50bp",
                [-0.0050, -0.0040, -0.0025, 0.0, 0.0025, 0.0050],
            ),
            (
                "flattener_50bp",
                [0.0050, 0.0040, 0.0025, 0.0, -0.0025, -0.0050],
            ),
        ];
        for (name, shift) in shocks {
            let shocked: Vec<(u32, f64)> = par
                .iter()
                .zip(shift)
                .map(|(&(t, r), s)| (t, r + s))
                .collect();
            let dl = reval_liab(&shocked) - l_0;
            let err_krd = ((reval_assets(&krd_bonds, &shocked) - a_krd_0) - dl).abs();
            let err_sca = ((reval_assets(&scalar_bonds, &shocked) - a_sca_0) - dl).abs();
            if name.starts_with("parallel") {
                assert!(
                    err_krd < 0.0025 * l_0,
                    "{name}: err_krd={err_krd:.2} vs L0={l_0:.2}"
                );
            } else {
                assert!(
                    err_krd < err_sca * 0.35,
                    "{name}: krd={err_krd:.2} vs sca={err_sca:.2}"
                );
            }
        }
    }

    #[test]
    fn constraints_yield_monotonicity_and_guard_fallbacks() {
        let par = base_par_nodes();
        let (_curve, econ) = base_econ(par.clone());
        let jac = bootstrap_par_to_spot_jacobian(&par, 2).unwrap();
        let (_, liab_krd) = jac
            .key_rate_durations_from_cash_flows(&[(60, 1.0)])
            .unwrap();
        let classes = sample_classes();
        let port = empty_portfolio(0.0);

        let mut cfg = sample_krd_config();
        cfg.candidates.push(cand(60, Some("direct_lending")));
        cfg.candidates.push(cand(120, Some("private_abf")));
        cfg.max_rating_weights.insert("2".into(), 0.25);
        cfg.max_class_weights.insert("direct_lending".into(), 0.15);
        cfg.min_liquid_weight = Some(0.75);

        let make_pub = |cov: usize, tot: usize, src: LiabilityKrdSource, krd: Vec<(u32, f64)>| {
            PublishedLiabilityKrd {
                as_of_month: 0,
                liability_pv: 1_000_000.0,
                key_rate: krd,
                source: src,
                covered_policies: cov,
                total_inforce_policies: tot,
                excluded_products: if cov < tot {
                    vec!["va_other".into()]
                } else {
                    vec![]
                },
            }
        };

        let mut prev_yield = f64::NEG_INFINITY;
        for &lam in &[0.0_f64, 1.0, 20.0] {
            cfg.yield_weight = lam;
            let pk = make_pub(5, 5, LiabilityKrdSource::UlAdSinglePass, liab_krd.clone());
            match run_opt(&cfg, &classes, &port, Some(&pk), 1_000_000.0, &econ, 12) {
                KrdOptimizeOutcome::Optimized {
                    buckets,
                    event:
                        KrdOptimizationEvent::Optimized {
                            expected_net_yield,
                            krd_age_months,
                            ..
                        },
                    ..
                } => {
                    assert_eq!(krd_age_months, 12);
                    assert!(expected_net_yield >= prev_yield - 1e-10);
                    prev_yield = expected_net_yield;
                    let w_dl: f64 = buckets
                        .iter()
                        .filter(|b| b.class.as_deref() == Some("direct_lending"))
                        .map(|b| b.weight)
                        .sum();
                    let w_r2: f64 = buckets
                        .iter()
                        .filter(|b| {
                            matches!(b.class.as_deref(), Some("direct_lending" | "private_abf"))
                        })
                        .map(|b| b.weight)
                        .sum();
                    let w_liq: f64 = buckets
                        .iter()
                        .filter(|b| b.class.as_deref() == Some("public_ig"))
                        .map(|b| b.weight)
                        .sum();
                    assert!(w_dl <= 0.15 + 1e-8 && w_r2 <= 0.25 + 1e-8 && w_liq >= 0.75 - 1e-8);
                }
                other => panic!("expected Optimized at lam={lam}, got {other:?}"),
            }
        }

        // Staleness expiry at age == 13 (REQ-502).
        let pk_ok = make_pub(5, 5, LiabilityKrdSource::UlAdSinglePass, liab_krd.clone());
        assert!(matches!(
            run_opt(&cfg, &classes, &port, Some(&pk_ok), 1_000_000.0, &econ, 13),
            KrdOptimizeOutcome::Fallback {
                reason: KrdFallbackReason::StaleLiabilityKrd {
                    age_months: 13,
                    max_age_months: 12
                }
            }
        ));

        // Partial coverage refused by default, allowed with warning when opted in (REQ-503).
        let pk_part = make_pub(4, 5, LiabilityKrdSource::UlAdSinglePass, liab_krd.clone());
        assert!(matches!(
            run_opt(&cfg, &classes, &port, Some(&pk_part), 1_000_000.0, &econ, 1),
            KrdOptimizeOutcome::Fallback {
                reason: KrdFallbackReason::PartialLiabilityCoverage {
                    covered: 4,
                    total: 5
                }
            }
        ));
        cfg.allow_partial_coverage = true;
        assert!(matches!(
            run_opt(&cfg, &classes, &port, Some(&pk_part), 1_000_000.0, &econ, 1),
            KrdOptimizeOutcome::Optimized {
                partial_coverage_warning: Some((4, 5, _)),
                ..
            }
        ));
        cfg.allow_partial_coverage = false;

        // VA discount-only flag + unmatched liability tenor surfaced (REQ-205, REQ-504).
        let mut krd_extra = liab_krd.clone();
        krd_extra.push((84, 0.5));
        let pk_va = make_pub(5, 5, LiabilityKrdSource::VaDiscountOnly, krd_extra);
        assert!(matches!(
            run_opt(&cfg, &classes, &port, Some(&pk_va), 1_000_000.0, &econ, 1),
            KrdOptimizeOutcome::Optimized {
                is_va_discount_only: true,
                event: KrdOptimizationEvent::Optimized { unmatched_liability_tenors, .. },
                ..
            } if unmatched_liability_tenors == vec![84]
        ));

        // Infeasible yield floor fallback.
        cfg.min_net_yield = Some(0.25);
        assert!(matches!(
            run_opt(&cfg, &classes, &port, Some(&pk_ok), 1_000_000.0, &econ, 1),
            KrdOptimizeOutcome::Fallback {
                reason: KrdFallbackReason::Infeasible { .. }
            }
        ));
    }
}
