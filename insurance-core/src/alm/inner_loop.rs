//! Inner-loop reserve valuation, stochastic & GPVAD block passes, grading, and GPU dispatch.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use actuarial_math::ActuarialResult;
use actuarial_math::gpvad::{CashFlowTiming, StartingAssetBasis, StartingAssets, aggregate_cte};
use actuarial_math::interest::{DiscountSource, bootstrap_par_to_spot};
use chrono::NaiveDate;
use flexible_engine::assumption_bundle::Frequency;
use flexible_engine::breakdown::ReserveBreakdown;
use flexible_engine::commutation::CommutationPath;
use flexible_engine::discount_spec::DiscountDeriveParams;
use flexible_engine::dispatch::AtIssueSolve;
use flexible_engine::earned_rate_spec::{EarnedRateSpec, GrossYieldSource};
use flexible_engine::inner_loop::{CARRY_PATH_MONTHS, CarryFund, CarryKind};
use flexible_engine::naer::{interpolate_yield, naer_blend_annual};
use flexible_engine::reserve_grading::{GradeAnchors, GradeZone};
use flexible_engine::reserve_recipe::{
    AggregationSpec, FloorKind, ReportedReserveRule, ReserveComponent, ReserveRecipe,
    ValuationPremiumSpec,
};
use flexible_engine::{
    FlexibleAssumptions, FlexibleProductEngine, InnerLoopConfig, InnerLoopValuation, MonthlyPeriod,
    PolicyState, UniversalLifeProduct, adjust_reserve_to_valuation_date,
};
use rayon::prelude::*;

use crate::alm::gpvad_block::{
    BlockGpvadSliceInputs, BlockScenarioPaths, block_gpvad_reserve_slices,
};
use crate::diagnostics::DiagnosticCollector;

use super::duration::{
    DurationPassInputs, LiabilityDurationAccumulator, LiabilityDurationMeasures,
};
use super::reserve_coverage::{CompactReserveObs, ObsBasis, Phase5ReserveObs};
use super::{
    AlmOrchestrator, AssetPortfolio, EconomicScenario, GpvadReserveConfig, GradedCreditSpreads,
    InnerLoopInitContext, InnerLoopInitializer, MonthlyEconomicData, PassThroughInitializer,
    PolicyStateEntry, ReserveDispatcher, ReserveMovement, ScalarOverrides, derived_reserve,
    fractional_month_offset, next_monthiversary_index,
};

/// Cache key for the firing-invariant at-issue solve:
/// `(product_key, basis_name, face_amount, premium_key_bits, payment_interval, issue_year)`.
///
/// `product_key` captures the full product (incl. issue age / gender / risk);
/// `basis_name` captures the basis assumptions + recipe (1:1 within a product).
/// Horizon is dropped — post #141 the at-issue solve runs to maturity, so it is
/// firing-invariant. `premium_key_bits` keeps `gross_annual_premium.to_bits()`
/// when the §7702 corridor / hybrid funding depends on billed premium (#142),
/// and collapses to `0` when the recipe solves purely from `gmp_solve`. The
/// payment interval is part of the key because the GMP is solved at the
/// policy's premium mode: an annual 1,200 and a monthly 100 × 12 share a gross
/// annual premium but not a GMP.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct AtIssueSolveKey {
    product_key: String,
    basis_name: String,
    face_bits: u64,
    premium_bits: u64,
    payment_interval: u32,
    issue_year: Option<u32>,
    prescribed_sig: u64,
}

#[derive(PartialEq, Eq, Hash)]
pub(super) struct AtIssueSolveKeyRef<'a> {
    product_key: &'a str,
    basis_name: &'a str,
    face_bits: u64,
    premium_bits: u64,
    payment_interval: u32,
    issue_year: Option<u32>,
    prescribed_sig: u64,
}

/// Trait-object lookup adapter so `RwLock<HashMap<AtIssueSolveKey, _>>::read()`
/// probes with borrowed `&str`s and performs zero `String` allocations on hits.
pub(super) trait AtIssueSolveKeyLike {
    fn as_key_ref(&self) -> AtIssueSolveKeyRef<'_>;
}

impl AtIssueSolveKeyLike for AtIssueSolveKey {
    fn as_key_ref(&self) -> AtIssueSolveKeyRef<'_> {
        AtIssueSolveKeyRef {
            product_key: &self.product_key,
            basis_name: &self.basis_name,
            face_bits: self.face_bits,
            premium_bits: self.premium_bits,
            payment_interval: self.payment_interval,
            issue_year: self.issue_year,
            prescribed_sig: self.prescribed_sig,
        }
    }
}

/// Active-horizon bounds across all UL policies sharing one GPU assumption cell.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct UlCellHorizonBounds {
    /// Inclusive `[min_age_month, max_age_month]` accessed across all active policies in the cell.
    pub(super) age_months: Option<(u32, u32)>,
    /// Inclusive `[start_policy_year, end_policy_year]` accessed across all active policies in the cell.
    pub(super) policy_years: Option<(u32, u32)>,
}

impl UlCellHorizonBounds {
    pub(super) fn extend_with_policy(
        &mut self,
        entry: &PolicyStateEntry,
        maturity_age: u32,
        horizon_months: u32,
    ) {
        let remaining_to_maturity =
            (maturity_age * 12).saturating_sub(entry.state.attained_age_months);
        let pol_rem = remaining_to_maturity.min(horizon_months);
        if pol_rem == 0 {
            return;
        }
        let min_age_m = entry.state.attained_age_months;
        let max_age_m = min_age_m.saturating_add(pol_rem - 1);
        self.age_months = Some(match self.age_months {
            Some((lo, hi)) => (lo.min(min_age_m), hi.max(max_age_m)),
            None => (min_age_m, max_age_m),
        });
        let start_dur = entry.state.policy_month.saturating_sub(1);
        let end_dur = start_dur.saturating_add(pol_rem - 1);
        let start_yr = start_dur / 12 + 1;
        let end_yr = end_dur / 12 + 1;
        self.policy_years = Some(match self.policy_years {
            Some((lo, hi)) => (lo.min(start_yr), hi.max(end_yr)),
            None => (start_yr, end_yr),
        });
    }
}

/// Cached per-cell F6 coverage metadata stored alongside canonical UL GPU lookup tables.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct GpuCellValidationMeta {
    has_mortality_improvement: bool,
    missing_mort_ages_mask: u128,
    missing_lapse_years_mask: u64,
    /// Policy years past the lapse table's end, filled by holding its last
    /// tabulated rate flat (`LapseTable::holds_flat_at`).
    held_flat_lapse_years_mask: u64,
}

impl GpuCellValidationMeta {
    /// The first policy year in `bounds` that uses a held-flat lapse rate, so
    /// the caller can announce the extension only when a valuation uses it.
    pub(super) fn held_flat_lapse_year(&self, bounds: UlCellHorizonBounds) -> Option<u32> {
        let (start_yr, end_yr) = bounds.policy_years?;
        (start_yr.max(1)..=end_yr.min(60))
            .find(|yr| (self.held_flat_lapse_years_mask & (1u64 << (yr - 1))) != 0)
    }

    pub(super) fn validate(&self, bounds: UlCellHorizonBounds) -> Result<(), &'static str> {
        if self.has_mortality_improvement {
            return Err("generational mortality improvement requires FullEngine");
        }
        if let Some((min_m, max_m)) = bounds.age_months {
            let lo_age = min_m.min(1439) / 12;
            let hi_age = max_m.min(1439) / 12;
            for age in lo_age..=hi_age {
                if (self.missing_mort_ages_mask & (1u128 << age)) != 0 {
                    return Err("mortality lookup missing within active horizon");
                }
            }
        }
        if let Some((start_yr, end_yr)) = bounds.policy_years {
            let lo_yr = start_yr.max(1);
            let hi_yr = end_yr.min(60);
            if lo_yr <= hi_yr {
                for yr in lo_yr..=hi_yr {
                    if (self.missing_lapse_years_mask & (1u64 << (yr - 1))) != 0 {
                        return Err("lapse lookup missing within active horizon");
                    }
                }
            }
        }
        Ok(())
    }
}

/// Cache key for coordinator-side canonical GPU assumption cell tables.
///
/// Includes `product_key`, target valuation `basis_name`, `issue_age`, and a
/// signature of the resolved product/table pointers and projection basis so
/// reusing an orchestrator across differing configs or tables never serves stale
/// `BatchAssumptionCell` arrays.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct GpuCellCacheKey {
    product_key: String,
    basis_name: String,
    issue_age: u32,
    assumptions_sig: u64,
}

fn fnv1a_mix_u64(state: &mut u64, value: u64) {
    for b in value.to_le_bytes() {
        *state ^= u64::from(b);
        *state = state.wrapping_mul(0x100000001b3);
    }
}

fn prescribed_assumptions_sig(prescribed: Option<&FlexibleAssumptions<'_>>) -> u64 {
    let Some(p) = prescribed else {
        return 0;
    };
    let mut h: u64 = 0xcbf29ce484222325;
    fnv1a_mix_u64(&mut h, 1);
    fnv1a_mix_u64(&mut h, p.discount_rate.to_bits());
    fnv1a_mix_u64(&mut h, p.credited_rate_monthly.to_bits());
    fnv1a_mix_u64(&mut h, p.mortality as *const _ as usize as u64);
    fnv1a_mix_u64(
        &mut h,
        p.lapse.map(|t| t as *const _ as usize as u64).unwrap_or(0),
    );
    fnv1a_mix_u64(
        &mut h,
        p.coi_table
            .map(|t| t as *const _ as usize as u64)
            .unwrap_or(0),
    );
    fnv1a_mix_u64(
        &mut h,
        p.nlg_schedule
            .map(|t| t as *const _ as usize as u64)
            .unwrap_or(0),
    );
    fnv1a_mix_u64(
        &mut h,
        u64::from(matches!(
            p.projection_basis,
            flexible_engine::types::ProjectionBasis::Guaranteed
        )),
    );
    h
}

impl AtIssueSolveKeyLike for AtIssueSolveKeyRef<'_> {
    fn as_key_ref(&self) -> AtIssueSolveKeyRef<'_> {
        *self
    }
}

impl Clone for AtIssueSolveKeyRef<'_> {
    fn clone(&self) -> Self {
        *self
    }
}

impl Copy for AtIssueSolveKeyRef<'_> {}

impl<'a> std::borrow::Borrow<dyn AtIssueSolveKeyLike + 'a> for AtIssueSolveKey {
    fn borrow(&self) -> &(dyn AtIssueSolveKeyLike + 'a) {
        self
    }
}

impl PartialEq for dyn AtIssueSolveKeyLike + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.as_key_ref() == other.as_key_ref()
    }
}

impl Eq for dyn AtIssueSolveKeyLike + '_ {}

impl std::hash::Hash for dyn AtIssueSolveKeyLike + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_key_ref().hash(state);
    }
}
/// Identifies which basis's per-unit commutation functions a
/// `UnitCommutationKey` holds so primary, alt-min, and prescribed VM-20 NPR
/// solves share unit commutation tables within a life and basis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum UnitCommutationKind {
    Primary,
    AltMin,
    Npr,
}

/// `(product, basis, issue year, kind)` — what a solve's per-unit
/// commutation functions can depend on; face and premium are not in it.
pub(super) type UnitCommutationKey = (String, String, Option<u32>, UnitCommutationKind);

/// Bundles outer-loop context needed by the reserve computation phase.
///
/// Avoids exploding the parameter list of `compute_block_reserves`.
pub(super) struct ReserveComputeContext<'a> {
    pub(super) econ: &'a MonthlyEconomicData,
    pub(super) economic_scenario: &'a EconomicScenario,
    pub(super) asset_portfolio: &'a AssetPortfolio,
    pub(super) credited_rate_history: &'a [f64],
    pub(super) earned_rate_history: &'a [f64],
    pub(super) current_credited_rate: f64,
    pub(super) initializers: Option<&'a HashMap<String, Box<dyn InnerLoopInitializer>>>,
    /// The outer loop's per-product assumptions — the current basis the
    /// carry walks the policy's fund on for the next twelve months
    /// (spec/reserve-carry-path, current-basis fund).
    pub(super) assumptions_by_product: &'a HashMap<String, FlexibleAssumptions<'a>>,
    /// Active credited-rate strategies (keyed by product_id / block_id) so the
    /// GPU inner-loop kernel applies each product's crediting spread before its
    /// guaranteed rate floor.
    pub(super) credited_rate_strategies:
        Option<&'a HashMap<String, Box<dyn super::CreditedRateStrategy>>>,
}

/// Mode 3 (`derive_from_yield`): bootstrap a spot discount curve from the
/// economic-scenario par yield curve at this valuation month, plus a credit
/// spread (REQ-036/REQ-037).
///
/// When the run's `CreditSpreadTable` has a per-tenor curve for the basis's
/// `(rating, asset_class)`, the *graded* spread (current → ultimate) evaluated
/// at `valuation_month` is added per tenor — so the discount spread tracks the
/// same credit environment the asset portfolio sees at that month. When no
/// table is configured, or it lacks a curve for that pair, the flat `spread_bps`
/// is applied uniformly across tenors (never the table's `default_spread`).
pub(super) fn resolve_derive_discount_from_econ(
    params: &DiscountDeriveParams,
    econ: &MonthlyEconomicData,
    credit_spreads: Option<&GradedCreditSpreads>,
    valuation_month: u32,
) -> Result<DiscountSource, String> {
    let yc = econ.yield_curve.as_ref().ok_or_else(|| {
        "derive_from_yield: economic scenario has no yield_curve at this valuation month"
            .to_string()
    })?;
    resolve_derive_discount(params, yc.tenors(), credit_spreads, valuation_month)
}

/// The Mode 3 bootstrap over an explicit par curve `(tenor_months, rate)`.
/// The outer firing passes the economic scenario's curve
/// ([`resolve_derive_discount_from_econ`]); the stochastic liability-duration
/// pass passes an inner scenario's valuation-date curve, so each scenario is
/// discounted along its own rate path (stochastic-liability-duration D-1).
pub(super) fn resolve_derive_discount(
    params: &DiscountDeriveParams,
    par_curve: &[(u32, f64)],
    credit_spreads: Option<&GradedCreditSpreads>,
    valuation_month: u32,
) -> Result<DiscountSource, String> {
    let flat_spread = params.spread_bps / 10_000.0;

    // Per-tenor graded spreads only when the table actually has a curve for this
    // (rating, asset_class); otherwise fall back to the flat spread so a missing
    // rating never silently degrades to the table's `default_spread`.
    let graded = credit_spreads.filter(|cs| {
        cs.current
            .has_rating_curve(&params.rating, &params.asset_class)
    });

    let par_nodes: Vec<(u32, f64)> = par_curve
        .iter()
        .map(|&(t, r)| {
            let spread = match graded {
                Some(cs) => cs.spread(&params.rating, &params.asset_class, t, valuation_month),
                None => flat_spread,
            };
            (t, r + spread)
        })
        .collect();
    Ok(DiscountSource::Curve(bootstrap_par_to_spot(
        &par_nodes,
        params.coupon_frequency,
    )))
}

/// Mode 3 par-to-spot Jacobian bootstrap over an explicit par curve `(tenor_months, rate)`,
/// adding the exact same graded/flat credit spreads as [`resolve_derive_discount`]
/// (`spec/pathwise-ad-greeks` REQ-302 / T-502).
pub(super) fn resolve_derive_discount_jacobian(
    params: &DiscountDeriveParams,
    par_curve: &[(u32, f64)],
    credit_spreads: Option<&GradedCreditSpreads>,
    valuation_month: u32,
) -> Result<actuarial_math::interest::SpotCurveJacobian, String> {
    let flat_spread = params.spread_bps / 10_000.0;
    let graded = credit_spreads.filter(|cs| {
        cs.current
            .has_rating_curve(&params.rating, &params.asset_class)
    });
    let par_nodes: Vec<(u32, f64)> = par_curve
        .iter()
        .map(|&(t, r)| {
            let spread = match graded {
                Some(cs) => cs.spread(&params.rating, &params.asset_class, t, valuation_month),
                None => flat_spread,
            };
            (t, r + spread)
        })
        .collect();
    actuarial_math::interest::bootstrap_par_to_spot_jacobian(&par_nodes, params.coupon_frequency)
        .map_err(|e| format!("bootstrap_par_to_spot_jacobian failed: {e}"))
}

/// Earned-rate feature: build the per-projection-month **monthly** credited-rate
/// series for one valuation firing, indexed by **absolute** `policy_month`.
///
/// The inner-loop re-projection runs `pm0, pm0+1, …` (it keeps the policy's
/// current `policy_month` — see `PolicyState::for_inner_loop`), so entries
/// `[0, pm0)` are the fallback (historical months, never read for the
/// prospective reserve), and from `pm0` forward each entry is the resolved
/// earned rate for projected month `t = policy_month − pm0`:
///
/// - **Naer** — net-of-charges glidepath ([`naer_blend_annual`]); new money is
///   the run's forward scenario yield at `tenor_months` (model i — the actual
///   curve at month `M+t`) plus the flat `spread_bps`; gross yield is the
///   prescribed scalar or the block's current earned rate (`FromPortfolio`).
/// - **FromAssets** — the block's current earned rate, held flat (REQ-044).
/// - **Flat** / **Vector** — the explicit annual path.
///
/// The engine cycle clamps to the last entry past the series end.
/// The firing's cumulative expense-inflation factor series, or `None` when the
/// basis's bundle does not state `[inflation] mode = "Scenario"`.
///
/// `spec/scenario-expense-inflation` T-202. Keyed by the path's calendar month
/// (`BeginningOfMonth::calendar_month`: 1 = the first projected month after
/// the valuation date): no inflation is accrued before the valuation date.
/// The first projected month is the base at 1.0 and the forward path follows,
/// itself opening at 1.0, so inflation is first earned in the third projected
/// month — the convention the actuary confirmed on 2026-09-29 with expenses
/// incurred at the start of the month.
///
/// **One function, two call sites.** The deterministic per-policy walk and the
/// GPVAD fan-out both need it, and the fan-out not having it is what made
/// every VM-20 stochastic firing fail into a silent DR fallback.
fn firing_inflation_series(
    expenses: Option<&flexible_engine::assumptions::resolved::ResolvedExpenses>,
    econ_scenario: &EconomicScenario,
    alm_month: u32,
) -> Option<Arc<Vec<f64>>> {
    let e = expenses?;
    if !matches!(
        e.inflation.mode,
        flexible_engine::assumption_bundle::InflationMode::Scenario
    ) {
        return None;
    }
    let forward = econ_scenario
        .len()
        .saturating_sub(alm_month as usize)
        .max(1);
    let rates: Vec<f64> = (0..forward)
        .map(|t| econ_scenario.get(alm_month + t as u32).risk_free_rate)
        .collect();
    // A build failure returns `None`, which leaves the firing with no series —
    // and `inflation_factor` then REFUSES the Scenario mode rather than
    // substituting 1.0. So the error is not lost: it reappears as a failed
    // reserve with its reason, which `report_error_diagnostics` surfaces.
    let fwd = flexible_engine::expenses::scenario_inflation_series(&e.inflation, &rates).ok()?;
    let mut series = vec![1.0_f64];
    series.extend(fwd);
    Some(Arc::new(series))
}

/// Precompute the firing-invariant forward suffix of a monthly credited-rate
/// series (entries at `policy_month >= pm0`). Combined with a `pm0`-length
/// prefix via [`credited_rate_series_from_suffix`] so `interpolate_yield` and
/// `powf(1.0 / 12.0)` execute once per `(product_key, basis_idx)` per firing
/// instead of once per policy.
fn build_credited_rate_forward_suffix(
    spec: &EarnedRateSpec,
    alm_month: u32,
    econ_scenario: &EconomicScenario,
    block_earned_rate: f64,
) -> Vec<f64> {
    let to_monthly = actuarial_math::interest::monthly_equivalent;
    // Forward months remaining from this firing (≥ 1; `get` clamps anyway).
    let forward = econ_scenario
        .len()
        .saturating_sub(alm_month as usize)
        .max(1);
    let mut suffix = Vec::new();
    match spec {
        // Constant cases: one entry; the cycle's clamp-to-last covers the rest.
        EarnedRateSpec::FromAssets => suffix.push(to_monthly(block_earned_rate)),
        EarnedRateSpec::Flat { rate } => suffix.push(to_monthly(*rate)),
        EarnedRateSpec::Vector { rates, frequency } => {
            suffix.reserve(forward);
            for t in 0..forward {
                let idx = match frequency {
                    Frequency::Annual => t / 12,
                    Frequency::Monthly => t,
                };
                let annual = rates
                    .get(idx)
                    .copied()
                    .unwrap_or_else(|| rates.last().copied().unwrap_or(0.0));
                suffix.push(to_monthly(annual));
            }
        }
        EarnedRateSpec::Naer {
            gross_yield,
            default_charge,
            expense_charge,
            new_money,
            runoff,
        } => {
            let gross = match gross_yield {
                GrossYieldSource::Scalar(g) => *g,
                GrossYieldSource::FromPortfolio => block_earned_rate,
            };
            suffix.reserve(forward);
            for t in 0..forward {
                let fwd = econ_scenario.get(alm_month + t as u32);
                let nm_yield = fwd
                    .yield_curve
                    .as_ref()
                    .and_then(|yc| interpolate_yield(yc.tenors(), new_money.tenor_months))
                    .unwrap_or(fwd.risk_free_rate);
                let new_money_annual = nm_yield + new_money.spread_bps / 10_000.0;
                let annual = naer_blend_annual(
                    gross,
                    new_money_annual,
                    t as u32,
                    runoff.horizon_months,
                    *default_charge,
                    *expense_charge,
                );
                suffix.push(to_monthly(annual));
            }
        }
        // derived-assumptions T-013: the earned rate is the blend value stamped
        // onto each scenario month's `derived` slot at load (DerivedKey::EarnedRate).
        EarnedRateSpec::ScenarioBlend { .. } => {
            suffix.reserve(forward);
            for t in 0..forward {
                let fwd = econ_scenario.get(alm_month + t as u32);
                let annual = fwd
                    .derived_value(actuarial_math::scenario::DerivedKey::EarnedRate)
                    .unwrap_or(block_earned_rate);
                suffix.push(to_monthly(annual));
            }
        }
    }
    suffix
}

fn credited_rate_series_from_suffix(suffix: &[f64], pm0: u32, fallback_monthly: f64) -> Vec<f64> {
    let mut series = Vec::with_capacity(pm0 as usize + suffix.len());
    series.resize(pm0 as usize, fallback_monthly);
    series.extend_from_slice(suffix);
    series
}

#[cfg(test)]
pub(super) fn build_credited_rate_series(
    spec: &EarnedRateSpec,
    pm0: u32,
    alm_month: u32,
    econ_scenario: &EconomicScenario,
    block_earned_rate: f64,
    fallback_monthly: f64,
) -> Vec<f64> {
    let suffix =
        build_credited_rate_forward_suffix(spec, alm_month, econ_scenario, block_earned_rate);
    credited_rate_series_from_suffix(&suffix, pm0, fallback_monthly)
}

/// Default pass-through initializer used when no initializer is registered for a basis.
static DEFAULT_INITIALIZER: PassThroughInitializer = PassThroughInitializer;

impl AlmOrchestrator {
    /// Grade one per-policy reserve at one firing (reserve-horizon-grading).
    ///
    /// Returns `reserve` **unchanged** when the basis has no grade config — so
    /// the default (empty `grade_configs`) is byte-identical. Otherwise:
    /// - **zone 1** (`alm_month ≤ M`): capture/update the `(R_stoch, R_det)`
    ///   anchor for this `(policy, basis)` and report `reserve` as-is. `R_det` is
    ///   passed separately; on the deterministic path the caller passes the same
    ///   value for both, making zone 1 an identity (correct — a deterministic
    ///   basis has no stochastic loading to grade).
    /// - **zones 2–3** (`alm_month > M`): grade the deterministic spine
    ///   `r_det` toward neutral using the captured anchor. With no captured
    ///   anchor (no zone-1 firing happened), falls back to `r_det`.
    ///
    /// `terminal_months` is the policy's contract terminal in valuation time
    /// (`alm_month + months-to-maturity`), used to clamp the grade end and
    /// guarantee terminal convergence.
    ///
    /// PR-3a ships this helper and its tests; the call sites in
    /// `compute_block_reserves` (which supply a distinct `R_stoch` vs `r_det`
    /// for stochastic bases) land in PR-3b.
    pub fn grade_reserve(
        &self,
        basis_name: &str,
        policy_id: &str,
        alm_month: u32,
        terminal_months: u32,
        r_stoch: f64,
        r_det: f64,
    ) -> f64 {
        let Some(cfg) = self.grade_configs.get(basis_name) else {
            return r_stoch;
        };
        let gcfg = cfg.to_config(terminal_months);
        let key = (policy_id.to_string(), basis_name.to_string());

        match gcfg.zone(alm_month) {
            GradeZone::Stochastic => {
                if let Ok(mut anchors) = self.scenario_state().grade_anchors.lock() {
                    anchors.insert(
                        key,
                        GradeAnchors {
                            r_stoch_at_m: r_stoch,
                            r_det_at_m: r_det,
                        },
                    );
                }
                r_stoch
            }
            _ => {
                let anchor = self
                    .scenario_state()
                    .grade_anchors
                    .lock()
                    .ok()
                    .and_then(|a| a.get(&key).copied());
                match anchor {
                    Some(a) => gcfg.resolve(alm_month, r_det, a).reported,
                    None => r_det,
                }
            }
        }
    }

    /// Compute a graded reserve for one (policy, basis, firing) of a **gradeable**
    /// recipe basis (reserve-horizon-grading PR-3b2b).
    ///
    /// The caller guarantees the basis is in `grade_configs` and
    /// `recipe.is_gradeable()`. Behaviour by zone (per-policy terminal in
    /// valuation time):
    /// - **Zone 1** (`alm_month ≤ M`): run the **full** recipe (so the reported
    ///   value is byte-identical to a non-graded run) and capture the
    ///   `(SR, spine)` anchor.
    /// - **Zones 2–3**: run the cheap [`ReserveRecipe::deterministic_tail_variant`]
    ///   (SR fan-out short-circuited to **one** evaluation under the same
    ///   deterministic scenario the zone-1 `Dr` was bound to) and report
    ///   `max(NPR, DR, graded_SR)`, where `graded_SR` grades the spine toward
    ///   neutral via the captured anchor.
    ///
    /// Returns the reported reserve plus the NPR/DR/SR components for
    /// separate-basis capture (`sr` = the raw SR in zone 1, the graded value in
    /// zones 2–3). Values are pre valuation-date adjustment.
    /// audit-perf P3 — return the cached firing-invariant at-issue solve for a
    /// policy, building + caching it on first use, or `None` when the recipe
    /// isn't a cacheable at-issue solve. Injected into
    /// `project_inner_loop_with_face_amount_recipe_aware` to skip the
    /// (to-maturity) at-issue path build + Alpha/Beta solve on every firing
    /// after the first, and to share across policies with identical
    /// `(product, basis, face, premium)`.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn at_issue_solve_injection(
        &self,
        engine: &FlexibleProductEngine,
        product_key: &str,
        product: &UniversalLifeProduct,
        valuation: &InnerLoopValuation,
        premium_per_payment: f64,
        payment_interval: u32,
        face_amount: f64,
        issue_year: Option<u32>,
        assumptions_mutated: bool,
    ) -> Option<Arc<AtIssueSolve>> {
        // Cheap gate first — avoids the key allocation on non-cacheable bases.
        // A `gmp` recipe caches the policy's GMP even without an at-issue
        // solve (reserves honour no-lapse guarantees; the VM-20 legs), and
        // any VM-20 recipe with a `NetPremiumReserve` floor caches its
        // prescribed NPR solve.
        let recipe = valuation.recipe.as_ref()?;
        let has_base_solve = recipe.cacheable_at_issue_solve().is_some()
            || recipe.guaranteed_policy_premium
                == Some(flexible_engine::reserve_recipe::GuaranteedPolicyPremium::Gmp);
        if !has_base_solve && !recipe.has_npr_floor() {
            return None;
        }
        // When the caller mutated `valuation.assumptions` per firing, per
        // scenario, or per duration shift, never cache or serve a base/GMP
        // solve built under invariant `basis_name` keys. Pure-NPR recipes read
        // only `prescribed_assumptions`, which is keyed via `prescribed_sig`.
        if assumptions_mutated && has_base_solve {
            return None;
        }
        let payment_interval = payment_interval.max(1);
        let face_bits = face_amount.to_bits();
        let premium_bits = if recipe.at_issue_solve_ignores_gross_premium() {
            0
        } else {
            (premium_per_payment * (12 / payment_interval) as f64).to_bits()
        };
        let prescribed_sig = prescribed_assumptions_sig(valuation.prescribed_assumptions.as_ref());
        // The issue year is part of the key: under a generational mortality
        // table two cohorts of the same product and face have different
        // at-issue paths (spec/generational-mortality-improvement).
        let key_ref = AtIssueSolveKeyRef {
            product_key,
            basis_name: &valuation.basis_name,
            face_bits,
            premium_bits,
            payment_interval,
            issue_year,
            prescribed_sig,
        };
        if let Ok(cache) = self.caches.at_issue_solve_cache.read()
            && let Some(arc) = cache.get(&key_ref as &dyn AtIssueSolveKeyLike)
        {
            return Some(Arc::clone(arc));
        }
        // Build outside any lock (deterministic build ⇒ last-writer-wins is
        // byte-identical). `build_at_issue_solve` mirrors the dispatcher's
        // Phase-2 work exactly, so the cached solve == the fresh solve.
        let mut solve = engine.build_at_issue_solve(
            product,
            valuation,
            premium_per_payment,
            payment_interval,
            face_amount,
            issue_year,
        )?;
        self.share_unit_commutation(product_key, &valuation.basis_name, issue_year, &mut solve);
        let solve = Arc::new(solve);
        if let Ok(mut cache) = self.caches.at_issue_solve_cache.write() {
            let key = AtIssueSolveKey {
                product_key: product_key.to_string(),
                basis_name: valuation.basis_name.clone(),
                face_bits,
                premium_bits,
                payment_interval,
                issue_year,
                prescribed_sig,
            };
            cache.entry(key).or_insert_with(|| Arc::clone(&solve));
        }
        Some(solve)
    }

    /// Point a freshly built solve (and its alt-min solve) at the shared copy
    /// of its per-unit commutation functions. Shared only when bit-identical,
    /// so sharing never changes a result; otherwise the solve keeps its own.
    fn share_unit_commutation(
        &self,
        product_key: &str,
        basis_name: &str,
        issue_year: Option<u32>,
        solve: &mut AtIssueSolve,
    ) {
        let Ok(mut cache) = self.caches.unit_commutation_cache.lock() else {
            return;
        };
        let mut share = |kind: UnitCommutationKind, comm: Option<&mut Arc<CommutationPath>>| {
            let Some(comm_arc) = comm else { return };
            let Some(comm) = Arc::get_mut(comm_arc) else {
                return;
            };
            let key = (
                product_key.to_string(),
                basis_name.to_string(),
                issue_year,
                kind,
            );
            match cache.entry(key) {
                Entry::Occupied(shared) => {
                    if shared.get().bit_identical(&comm.unit) {
                        comm.unit = Arc::clone(shared.get());
                    }
                }
                Entry::Vacant(slot) => {
                    slot.insert(Arc::clone(&comm.unit));
                }
            }
        };
        share(UnitCommutationKind::Primary, solve.commutation.as_mut());
        if let Some(alt) = solve.alt_min.as_deref_mut() {
            share(UnitCommutationKind::AltMin, alt.commutation.as_mut());
        }
        if let Some(npr) = solve.npr.as_mut() {
            share(UnitCommutationKind::Npr, Some(&mut npr.commutation));
        }
    }

    #[cfg(test)]
    #[expect(clippy::too_many_arguments)]
    pub(super) fn graded_recipe_reserve(
        &self,
        recipe: &ReserveRecipe,
        product_key: &str,
        base_valuation: &InnerLoopValuation,
        state: &PolicyState,
        product: &UniversalLifeProduct,
        premium_per_payment: f64,
        payment_interval: u32,
        face_amount: f64,
        policy_id: &str,
        alm_month: u32,
        terminal_months: u32,
    ) -> ActuarialResult<GradedOutcome> {
        let inner_engine = self.inner_loop_engine();
        self.graded_recipe_reserve_with_anchors(
            &inner_engine,
            recipe,
            product_key,
            base_valuation,
            state,
            product,
            premium_per_payment,
            payment_interval,
            face_amount,
            policy_id,
            alm_month,
            terminal_months,
            None,
            None,
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn graded_recipe_reserve_with_anchors(
        &self,
        inner_engine: &FlexibleProductEngine,
        recipe: &ReserveRecipe,
        product_key: &str,
        base_valuation: &InnerLoopValuation,
        state: &PolicyState,
        product: &UniversalLifeProduct,
        premium_per_payment: f64,
        payment_interval: u32,
        face_amount: f64,
        policy_id: &str,
        alm_month: u32,
        terminal_months: u32,
        anchor_snapshot: Option<&HashMap<(String, String), GradeAnchors>>,
        anchor_updates: Option<&mut Vec<((String, String), GradeAnchors)>>,
    ) -> ActuarialResult<GradedOutcome> {
        let basis_name = &base_valuation.basis_name;
        let cfg = self
            .grade_configs
            .get(basis_name)
            .expect("caller verified basis is graded");
        let gcfg = cfg.to_config(terminal_months);
        let zone = gcfg.zone(alm_month);
        let spine = recipe
            .grade_spine_component()
            .expect("caller verified recipe is gradeable");

        // Full recipe in zone 1 (borrow `base_valuation` with zero clones);
        // cheap deterministic variant past the horizon.
        let owned_tail_valuation;
        let valuation: &InnerLoopValuation = match zone {
            GradeZone::Stochastic => base_valuation,
            _ => {
                let tail_variant = recipe
                    .deterministic_tail_variant()
                    .expect("gradeable recipe has a deterministic tail variant");
                owned_tail_valuation = InnerLoopValuation {
                    basis_name: basis_name.clone(),
                    assumptions: base_valuation.assumptions.clone(),
                    reserve_fn: Arc::clone(&base_valuation.reserve_fn),
                    premium_per_payment: base_valuation.premium_per_payment,
                    floor_at_zero: base_valuation.floor_at_zero,
                    recipe: Some(tail_variant),
                    prescribed_assumptions: base_valuation.prescribed_assumptions.clone(),
                    alt_min_assumptions: base_valuation.alt_min_assumptions.clone(),
                    scenario_registry: base_valuation.scenario_registry,
                };
                &owned_tail_valuation
            }
        };

        let precomputed = self.at_issue_solve_injection(
            inner_engine,
            product_key,
            product,
            valuation,
            premium_per_payment,
            payment_interval,
            face_amount,
            state.issue_year,
            false,
        );
        let inner = inner_engine.project_inner_loop_with_face_amount_recipe_aware(
            state,
            product,
            valuation,
            premium_per_payment,
            payment_interval,
            face_amount,
            precomputed.as_deref(),
        )?;

        let component = |c: ReserveComponent| -> Option<f64> {
            inner
                .breakdown
                .as_ref()
                .and_then(|b| b.reported_reserve_components.as_ref())
                .and_then(|m| m.get(&c).copied())
        };
        let npr = component(ReserveComponent::Npr);
        let dr = component(ReserveComponent::Dr);
        let spine_val = component(spine).unwrap_or(inner.reserve);

        let outcome = match zone {
            GradeZone::Stochastic => {
                let sr = component(ReserveComponent::Sr).unwrap_or(inner.reserve);
                // Capture the (SR, spine) anchor; report the full composite max.
                if let Some(updates) = anchor_updates {
                    updates.push((
                        (policy_id.to_string(), basis_name.to_string()),
                        GradeAnchors {
                            r_stoch_at_m: sr,
                            r_det_at_m: spine_val,
                        },
                    ));
                } else {
                    self.grade_reserve(
                        basis_name,
                        policy_id,
                        alm_month,
                        terminal_months,
                        sr,
                        spine_val,
                    );
                }
                GradedOutcome {
                    reported: inner.reserve,
                    npr,
                    dr,
                    sr,
                }
            }
            _ => {
                let graded_sr = if let Some(snapshot) = anchor_snapshot {
                    let key = (policy_id.to_string(), basis_name.to_string());
                    match snapshot.get(&key).copied() {
                        Some(a) => gcfg.resolve(alm_month, spine_val, a).reported,
                        None => spine_val,
                    }
                } else {
                    self.grade_reserve(
                        basis_name,
                        policy_id,
                        alm_month,
                        terminal_months,
                        0.0,
                        spine_val,
                    )
                };
                // inner.reserve = max(NPR, DR) from the tail variant.
                GradedOutcome {
                    reported: inner.reserve.max(graded_sr),
                    npr,
                    dr,
                    sr: graded_sr,
                }
            }
        };
        Ok(outcome)
    }

    /// Apply derived reserves (e.g. the US tax reserve) **per policy**, in place,
    /// on a per-policy reserve map.
    ///
    /// `policy_reserves` holds inforce-scaled per-policy reserves; the aggregates
    /// are scaled by the same inforce so the degree-1-homogeneous derived formulas
    /// (`min` / `max` / factor-of-reserve) yield inforce-scaled per-policy results
    /// that sum correctly across policies — i.e. `tax = Σᵢ inforceᵢ · min(statᵢ,
    /// max(0.9281·statᵢ, NSVᵢ))`, the correct per-policy treatment rather than the
    /// block aggregate `min(Σstat, …)`. (`Constant` components do **not** scale;
    /// the US tax reserve uses none. `PolicyLoans` is left 0 here — `NetSurrenderValue`
    /// already nets the loan, and tax does not reference loans.)
    pub(super) fn apply_per_policy_derived(
        &self,
        policy_reserves: &mut HashMap<String, f64>,
        state: &PolicyState,
    ) {
        if self.derived_reserves.is_empty() {
            return;
        }
        let inforce = state.inforce;
        let aggregates = derived_reserve::BlockAggregates {
            net_surrender_value: state.surrender_value * inforce,
            account_value: state.fund() * inforce,
            death_benefit: state.death_benefit * inforce,
            policy_loans: 0.0,
        };
        derived_reserve::apply_derived_reserves(
            policy_reserves,
            &self.derived_reserves,
            &aggregates,
        );
    }

    /// Apply per-policy derived reserves, then merge the per-policy map (bases +
    /// derived) into the block `total`. Used by the sequential reserve loop;
    /// the parallel loop applies `apply_per_policy_derived` and merges via its
    /// own reduce.
    /// Fractional-month offset from the policy-month boundary to the
    /// valuation date (zero at the inception).
    fn fractional_months_at(
        entry: &PolicyStateEntry,
        alm_month: u32,
        valuation_date: NaiveDate,
    ) -> f64 {
        if alm_month == 0 {
            0.0
        } else {
            let snap_idx = next_monthiversary_index(entry.issue_date, valuation_date);
            fractional_month_offset(entry.issue_date, snap_idx, valuation_date)
        }
    }

    fn finalize_policy_reserves_ref(
        &self,
        total: &mut HashMap<String, f64>,
        policy_reserves: &mut HashMap<String, f64>,
        state: &PolicyState,
        reins_credit: Option<ReinsCreditSink<'_>>,
        mut obs_ctx: Option<(ObsSink<'_>, PolicyReserveObsCtx<'_>)>,
    ) {
        if let Some((ref mut sink, ref ctx)) = obs_ctx {
            for (basis_idx, val) in ctx.inner_config.valuations.iter().enumerate() {
                let Some(&amount) = policy_reserves.get(val.basis_name.as_str()) else {
                    continue;
                };
                if let Some(slots) = ctx.carry_slots {
                    if let Some(Some(entry)) = slots.get(basis_idx) {
                        let k = ctx.month.saturating_sub(entry.fired_at);
                        let held = entry.path.as_ref().and_then(|p| p.at(k)).is_none();
                        let flat = held
                            || entry
                                .path
                                .as_ref()
                                .is_some_and(|p| p.kind == CarryKind::Flat);
                        let produced_kind = if flat {
                            actuarial_math::common::ProducedReserveKind::CarriedFlat
                        } else {
                            actuarial_math::common::ProducedReserveKind::Carried
                        };
                        sink.push(
                            ctx,
                            ObsBasis::Valuation(basis_idx),
                            &val.basis_name,
                            produced_kind,
                            amount,
                            Some(entry.fired_at),
                            None,
                            super::reserve_coverage::tier_label(entry.model_tier),
                        );
                    }
                } else {
                    sink.push(
                        ctx,
                        ObsBasis::Valuation(basis_idx),
                        &val.basis_name,
                        actuarial_math::common::ProducedReserveKind::FreshValuation,
                        amount,
                        Some(ctx.month),
                        Some(ctx.valuation_date),
                        ctx.default_execution_path,
                    );
                }
            }
        }
        self.apply_per_policy_derived(policy_reserves, state);
        if !self.derived_reserves.is_empty()
            && let Some((ref mut sink, ref ctx)) = obs_ctx
        {
            for (derived_idx, dr) in self.derived_reserves.iter().enumerate() {
                if !ctx
                    .inner_config
                    .valuations
                    .iter()
                    .any(|v| v.basis_name == dr.name)
                    && let Some(&amount) = policy_reserves.get(dr.name.as_str())
                {
                    sink.push(
                        ctx,
                        ObsBasis::Derived(derived_idx),
                        &dr.name,
                        actuarial_math::common::ProducedReserveKind::Derived,
                        amount,
                        Some(ctx.month),
                        Some(ctx.valuation_date),
                        "derived",
                    );
                }
            }
        }
        match reins_credit {
            Some((tid, pct, credits_by_treaty)) => {
                for (k, v) in policy_reserves.drain() {
                    let credit = pct * v;
                    super::reinsurance::record_treaty_reserve_credit(
                        credits_by_treaty,
                        tid,
                        &k,
                        credit,
                    );
                    if let Some(slot) = total.get_mut(k.as_str()) {
                        *slot += v;
                    } else {
                        total.insert(k, v);
                    }
                }
            }
            None => {
                for (k, v) in policy_reserves.drain() {
                    if let Some(slot) = total.get_mut(k.as_str()) {
                        *slot += v;
                    } else {
                        total.insert(k, v);
                    }
                }
            }
        }
    }

    /// Compute inner-loop reserves for all in-force policies in a block.
    /// (see [`BlockReserveOutcome`] for the return shape).
    ///
    /// The frequency check is per policy (`should_fire_for(alm_month,
    /// policy_month)`). Every frequency except `WindowThenAnniversary` decides
    /// on the ALM month alone, so all in-force policies in the block fire
    /// together; that one fires on each policy's own anniversary after the
    /// monthly window (`spec/reserve-carry-path` FR-1). The company-level
    /// figure for a month is what `total_reserves` reports; PR-3 of that spec
    /// carries a value through the months a policy does not fire.
    ///
    /// Each per-policy reserve is adjusted from the policy month boundary to the
    /// valuation date using simple interest, then scaled by the outer loop's
    /// fractional in-force.
    ///
    /// Returns aggregated reserves by basis name across all policies, plus the
    /// PV-weighted block liability duration (reinvest-dynamic-strategy R6) when
    /// the best-estimate basis surfaced per-policy durations this firing.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn compute_block_reserves<'a>(
        &self,
        policies: &[PolicyStateEntry],
        alm_month: u32,
        valuation_date: NaiveDate,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        block_id: &str,
        collector: &DiagnosticCollector,
        reserve_ctx: &ReserveComputeContext<'_>,
    ) -> BlockReserveOutcome {
        self.compute_block_reserves_impl(
            policies,
            alm_month,
            valuation_date,
            inner_loop_configs,
            block_id,
            collector,
            reserve_ctx,
            false,
        )
    }

    /// Compute inner-loop reserves in parallel via Rayon.
    ///
    /// Shares the single per-policy implementation with [`compute_block_reserves`],
    /// splitting policies into fixed-size chunks with disjoint carry-slot slices
    /// and folding chunk outcomes in deterministic policy order.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn compute_block_reserves_parallel<'a>(
        &self,
        policies: &[PolicyStateEntry],
        alm_month: u32,
        valuation_date: NaiveDate,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        block_id: &str,
        collector: &DiagnosticCollector,
        reserve_ctx: &ReserveComputeContext<'_>,
    ) -> BlockReserveOutcome {
        self.compute_block_reserves_impl(
            policies,
            alm_month,
            valuation_date,
            inner_loop_configs,
            block_id,
            collector,
            reserve_ctx,
            true,
        )
    }

    /// Shared implementation for sequential (`parallel = false`) and Rayon
    /// chunk-parallel (`parallel = true`) block reserve computation (`#322` B6).
    ///
    /// Both modes run the identical fixed-order `POLICY_CHUNK = 64` chunked
    /// fold and merge `pre_reserves` / `pre_reins_credits` last (`#808`) so
    /// sequential and parallel outputs are bit-identical for a given policy
    /// ordering.
    #[expect(clippy::too_many_arguments)]
    fn compute_block_reserves_impl<'a>(
        &self,
        policies: &[PolicyStateEntry],
        alm_month: u32,
        valuation_date: NaiveDate,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        block_id: &str,
        collector: &DiagnosticCollector,
        reserve_ctx: &ReserveComputeContext<'_>,
        parallel: bool,
    ) -> BlockReserveOutcome {
        let super::stochastic_dispatch::BlockStochasticPassOutcome {
            pre_reserves,
            dispatched_ids,
            skip_ul_ids,
            dispatched_bases,
            dispatched_carry_seeds,
            pre_derived_observations,
            pre_derived_compact,
            mut coverage,
        } = self.run_stochastic_dispatch_pass(
            policies,
            alm_month,
            valuation_date,
            inner_loop_configs,
            block_id,
            collector,
            reserve_ctx,
        );

        // Perf-audit hoist: one scenario generation per product key per firing,
        // shared across the policy loop (see `build_stochastic_scenario_sets`).
        // Policies already valued by `dispatch_stochastic_reserves` are skipped
        // ONLY when neither stochastic nor key-rate duration needs their
        // scenario sets (`duration.rs` requires `stochastic_scenarios` for every
        // in-force firing product).
        let empty_skip = std::collections::HashSet::new();
        let duration_needs_scenarios =
            self.stochastic_duration.is_some() || self.features.key_rate().is_some();
        let scenario_skip_ids = if duration_needs_scenarios {
            &empty_skip
        } else {
            &skip_ul_ids
        };
        let stochastic_scenarios = build_stochastic_scenario_sets(
            policies,
            inner_loop_configs,
            reserve_ctx.econ.factor_values,
            alm_month,
            scenario_skip_ids,
        );
        let val_date_str = valuation_date.format("%Y-%m-%d").to_string();
        let block_group_sert = self.resolve_block_group_sert(
            block_id,
            policies,
            &skip_ul_ids,
            inner_loop_configs,
            alm_month,
            valuation_date,
            &val_date_str,
            reserve_ctx,
            collector,
        );

        // Surface `LapseTableTailCarryForward` on the CPU `FullEngine` path so
        // its structured diagnostics match the GPU/indexed/VA paths (#746).
        self.record_cpu_inner_loop_held_flat_lapse(
            policies,
            &skip_ul_ids,
            inner_loop_configs,
            block_id,
            alm_month,
            collector,
        );

        // aggregate-gpvad-reserve PR-4: the block's stochastic reserves — the
        // CTE of the per-scenario block aggregate, allocated back per policy.
        let block_stochastic = self.stochastic_block_reserves_with_sert(
            &StochasticBlockInputs {
                policies,
                inner_loop_configs,
                stochastic_scenarios: &stochastic_scenarios,
                alm_month,
                valuation_date,
                dispatched_ids: &skip_ul_ids,
                parallel,
                block_id,
                collector,
                starting_assets_explicit: extract_roll_forward_portfolio(
                    reserve_ctx.asset_portfolio,
                )
                .total_value(),
                block_earned_annual: block_earned_annual(reserve_ctx),
                economic_scenario: reserve_ctx.economic_scenario,
            },
            Some(&block_group_sert),
        );
        if self.active_ul_greeks_config().is_some()
            && !block_stochastic.is_empty()
            && !self.has_ul_block_greeks(block_id, alm_month)
        {
            self.compute_ul_block_greeks_full_engine_fallback(
                policies,
                alm_month,
                valuation_date,
                inner_loop_configs,
                &stochastic_scenarios,
                &skip_ul_ids,
                parallel,
                block_id,
                reserve_ctx,
                &block_group_sert,
                &block_stochastic,
                collector,
            );
        }

        // Zero-allocation borrowed index over `block_stochastic` when non-empty
        // (empty on all deterministic runs).
        let mut block_stochastic_idx: HashMap<&str, HashMap<&str, f64>> =
            HashMap::with_capacity(if block_stochastic.is_empty() { 0 } else { 64 });
        for ((pol_id, basis_name), &val) in &block_stochastic {
            coverage.record_by_id(pol_id, basis_name);
            block_stochastic_idx
                .entry(pol_id.as_str())
                .or_default()
                .insert(basis_name.as_str(), val);
        }

        // Precompute firing-invariant per-(product_key, basis_idx) overrides,
        // discount curves (par-to-spot bootstrap), inflation series, credited-rate
        // series (cached per distinct `pm0`), and patched non-audit
        // `InnerLoopValuation`s ONCE per firing instead of per policy.
        struct PrecomputedBasisFiring<'a> {
            overrides: ScalarOverrides,
            discount: Result<Option<DiscountSource>, String>,
            inflation: Option<Arc<Vec<f64>>>,
            credited_by_pm0: HashMap<u32, Arc<Vec<f64>>>,
            /// Pre-built non-audit patched valuation when `earned_rate_spec` is
            /// `None` and overrides/discount/inflation modified the base valuation.
            valuation_base: Option<InnerLoopValuation<'a>>,
            /// Pre-built non-audit patched valuation per distinct `pm0` when
            /// `earned_rate_spec` is `Some`.
            valuation_by_pm0: HashMap<u32, InnerLoopValuation<'a>>,
            has_per_firing_discount: bool,
            has_per_firing_credited: bool,
            has_per_firing_inflation: bool,
        }

        // Collect distinct `(product_key -> set of firing policy_months)` for
        // products that actually have at least one firing non-dispatched policy.
        let mut firing_pm0s_by_product: HashMap<&str, HashSet<u32>> = HashMap::new();
        for entry in policies {
            if !entry.state.is_inforce() || skip_ul_ids.contains(&entry.policy_id) {
                continue;
            }
            let Some(cfg) = inner_loop_configs.get(&entry.product_key) else {
                continue;
            };
            if cfg
                .frequency
                .should_fire_for(alm_month, entry.state.policy_month)
            {
                firing_pm0s_by_product
                    .entry(entry.product_key.as_str())
                    .or_default()
                    .insert(entry.state.policy_month);
            }
        }

        let last_block_earned = reserve_ctx
            .earned_rate_history
            .last()
            .copied()
            .unwrap_or(0.0);
        let mut precomputed_bases: HashMap<(&str, usize), PrecomputedBasisFiring<'a>> =
            HashMap::new();
        for (&product_key, pm0s) in &firing_pm0s_by_product {
            let Some(cfg) = inner_loop_configs.get(product_key) else {
                continue;
            };
            // Stochastic outer-firing configs skip the per-policy deterministic walk.
            if cfg.stochastic.is_some() && reserve_ctx.econ.factor_values.is_some() {
                continue;
            }
            for (basis_idx, valuation) in cfg.valuations.iter().enumerate() {
                let overrides =
                    Self::get_overrides(reserve_ctx, valuation, alm_month, valuation_date);
                let discount: Result<Option<DiscountSource>, String> =
                    if let Some(map) = &valuation.assumptions.discount_curves_per_step {
                        match map.get(&alm_month) {
                            Some(curve) => Ok(Some(DiscountSource::Curve(curve.clone()))),
                            None => Err(format!(
                                "curves_per_step: no spot curve for valuation month {alm_month}"
                            )),
                        }
                    } else if let Some(params) = &valuation.assumptions.discount_derive {
                        resolve_derive_discount_from_econ(
                            params,
                            reserve_ctx.econ,
                            self.credit_spreads.as_ref(),
                            alm_month,
                        )
                        .map(Some)
                    } else {
                        Ok(None)
                    };
                let inflation = firing_inflation_series(
                    valuation.assumptions.expenses,
                    reserve_ctx.economic_scenario,
                    alm_month,
                );
                let mut credited_by_pm0: HashMap<u32, Arc<Vec<f64>>> = HashMap::new();
                if let Some(spec) = valuation.assumptions.earned_rate_spec.as_ref() {
                    let suffix = build_credited_rate_forward_suffix(
                        spec,
                        alm_month,
                        reserve_ctx.economic_scenario,
                        last_block_earned,
                    );
                    let fallback = valuation.assumptions.credited_rate_monthly;
                    for &pm0 in pm0s {
                        credited_by_pm0.insert(
                            pm0,
                            Arc::new(credited_rate_series_from_suffix(&suffix, pm0, fallback)),
                        );
                    }
                }

                let has_per_firing_discount = matches!(&discount, Ok(Some(_)));
                let has_per_firing_credited = !credited_by_pm0.is_empty();
                let has_per_firing_inflation = inflation.is_some();

                let build_patched = |ds: Option<&DiscountSource>,
                                     cred: Option<&Arc<Vec<f64>>>,
                                     inf: Option<&Arc<Vec<f64>>>,
                                     ov: &ScalarOverrides|
                 -> InnerLoopValuation<'a> {
                    let mut a = valuation.assumptions.clone();
                    if let Some(dr) = ov.discount_rate {
                        a.discount_rate = dr;
                    }
                    if let Some(cr) = ov.credited_rate_monthly {
                        a.credited_rate_monthly = cr;
                    }
                    if let Some(ds) = ds {
                        a.discount_source = Some(ds.clone());
                    }
                    if let Some(s) = cred {
                        a.credited_rate_series = Some(Arc::clone(s));
                    }
                    if let Some(s) = inf {
                        a.expense_inflation_series = Some(Arc::clone(s));
                    }
                    InnerLoopValuation {
                        basis_name: valuation.basis_name.clone(),
                        assumptions: a,
                        reserve_fn: Arc::clone(&valuation.reserve_fn),
                        premium_per_payment: valuation.premium_per_payment,
                        floor_at_zero: if ov.is_empty() {
                            valuation.floor_at_zero
                        } else {
                            false
                        },
                        recipe: valuation.recipe.clone(),
                        prescribed_assumptions: valuation.prescribed_assumptions.clone(),
                        alt_min_assumptions: valuation.alt_min_assumptions.clone(),
                        scenario_registry: valuation.scenario_registry,
                    }
                };

                let mut valuation_base = None;
                let mut valuation_by_pm0 = HashMap::new();
                if let Ok(ref ds_opt) = discount {
                    if has_per_firing_credited {
                        for (&pm0, cred) in &credited_by_pm0 {
                            valuation_by_pm0.insert(
                                pm0,
                                build_patched(
                                    ds_opt.as_ref(),
                                    Some(cred),
                                    inflation.as_ref(),
                                    &overrides,
                                ),
                            );
                        }
                    } else if !overrides.is_empty()
                        || has_per_firing_discount
                        || has_per_firing_inflation
                    {
                        valuation_base = Some(build_patched(
                            ds_opt.as_ref(),
                            None,
                            inflation.as_ref(),
                            &overrides,
                        ));
                    }
                }

                precomputed_bases.insert(
                    (product_key, basis_idx),
                    PrecomputedBasisFiring {
                        overrides,
                        discount,
                        inflation,
                        credited_by_pm0,
                        valuation_base,
                        valuation_by_pm0,
                        has_per_firing_discount,
                        has_per_firing_credited,
                        has_per_firing_inflation,
                    },
                );
            }
        }

        // Snapshot `grade_anchors` once when grading is active so parallel chunks
        // read lock-free in zones 2–3 and flush zone-1 updates once after folding.
        let grade_anchor_snapshot: Option<HashMap<(String, String), GradeAnchors>> =
            if self.grade_configs.is_empty() {
                None
            } else {
                self.scenario_state()
                    .grade_anchors
                    .lock()
                    .ok()
                    .map(|g| g.clone())
            };
        let inner_engine = self.inner_loop_engine();
        let carry_index = CarryBasisIndex::build(
            inner_loop_configs,
            &coverage,
            self.reconciliation_mode
                == actuarial_math::common::ReconciliationMode::InlineInvariants
                && self.derived_reserves.is_empty()
                && self.active_reinsurance().is_none(),
        );

        let scenario_id = self.current_outer_scenario_index() as usize;
        let eval_policy = // per-policy Phase-5 evaluator
            |entry: &PolicyStateEntry,
             policy_idx: usize,
             policy_slots: &mut [Option<super::carry::CarryEntry>],
             total_reserves: &mut HashMap<String, f64>,
             reins_credits: &mut BTreeMap<String, HashMap<String, f64>>,
             movements: &mut HashMap<String, ReserveMovement>,
             dur_acc: &mut LiabilityDurationAccumulator,
             policy_reserves: &mut HashMap<String, f64>,
             carried_coverage: &mut Vec<(usize, usize)>,
             carried_coverage_named: &mut Vec<(usize, String)>,
             anchor_updates: &mut Vec<((String, String), GradeAnchors)>,
             reserve_observations: &mut Phase5ReserveObs,
             idx_chunk: &mut IndexedCarryChunk,
             any_fired: &mut bool,
             any_carried: &mut bool,
             carry_fast_count: &mut u64,
             carry_fallback_count: &mut u64| {
                let policy_coins = self.active_reinsurance().and_then(|r| {
                    super::reinsurance::active_coinsurance_for(r, &entry.product_id, valuation_date)
                });
                if !entry.state.is_inforce() {
                    if let Some(cfg) = inner_loop_configs.get(&entry.product_key) {
                        if carry_index.eligible_global
                            && let Some(Some(val_slots)) =
                                carry_index.product_slots.get(entry.product_key.as_str())
                        {
                            let released = self.carry_exit_accumulate(
                                entry,
                                cfg,
                                alm_month,
                                policy_slots,
                                |basis_idx, basis, mv| {
                                    idx_chunk.record_movement(
                                        val_slots[basis_idx],
                                        basis,
                                        mv,
                                        movements,
                                    );
                                },
                            );
                            if released {
                                *any_carried = true;
                            }
                        } else {
                            idx_chunk.flush(&carry_index.names, total_reserves, movements);
                            if self.carry_exit(entry, cfg, alm_month, policy_slots, movements) {
                                *any_carried = true;
                            }
                        }
                    }
                    return;
                }
                if skip_ul_ids.contains(&entry.policy_id) {
                    return; // reserve already merged or explicitly failed in VA/RILA dispatch
                }

                let inner_config = match inner_loop_configs.get(&entry.product_key) {
                    Some(cfg) => cfg,
                    None => {
                        collector.alm_missing_config(
                            block_id,
                            &entry.policy_id,
                            &entry.product_key,
                            alm_month,
                        );
                        return;
                    }
                };

                // Check frequency for this policy (ALM month, plus its own
                // policy month for the anniversary-based frequency).
                if !inner_config
                    .frequency
                    .should_fire_for(alm_month, entry.state.policy_month)
                {
                    let fractional_months =
                        Self::fractional_months_at(entry, alm_month, valuation_date);
                    if carry_index.eligible_global
                        && let Some(Some(val_slots)) =
                            carry_index.product_slots.get(entry.product_key.as_str())
                        && let Phase5ReserveObs::Compact(ref mut compact_out) =
                            *reserve_observations
                    {
                        self.carried_reserves_accumulate(
                            entry,
                            inner_config,
                            alm_month,
                            fractional_months,
                            policy_slots,
                            |basis_idx, basis, amount, mv, fired_at, flat, model_tier| {
                                *any_carried = true;
                                let gslot = val_slots[basis_idx];
                                idx_chunk.record(
                                    gslot,
                                    basis,
                                    amount,
                                    mv,
                                    total_reserves,
                                    movements,
                                );
                                if inner_config.stochastic.is_some()
                                    && let Some(cs) = carry_index.cov_slots[gslot]
                                {
                                    carried_coverage.push((policy_idx, cs));
                                }
                                compact_out.push(CompactReserveObs {
                                    policy_idx,
                                    basis: ObsBasis::Valuation(basis_idx),
                                    kind: if flat {
                                        actuarial_math::common::ProducedReserveKind::CarriedFlat
                                    } else {
                                        actuarial_math::common::ProducedReserveKind::Carried
                                    },
                                    amount,
                                    source_month: Some(fired_at),
                                    source_date: None,
                                    execution_path: super::reserve_coverage::tier_label(model_tier),
                                });
                            },
                        );
                        *carry_fast_count += 1;
                        return;
                    }
                    idx_chunk.flush(&carry_index.names, total_reserves, movements);
                    policy_reserves.clear();
                    self.carried_reserves_into(
                        entry,
                        inner_config,
                        alm_month,
                        fractional_months,
                        policy_slots,
                        movements,
                        policy_reserves,
                    );
                    if !policy_reserves.is_empty() {
                        *any_carried = true;
                    }
                    if inner_config.stochastic.is_some() {
                        for basis in policy_reserves.keys() {
                            if let Some(&cs) = carry_index.cov_slot_by_name.get(basis.as_str()) {
                                carried_coverage.push((policy_idx, cs));
                            } else {
                                carried_coverage_named.push((policy_idx, basis.clone()));
                            }
                        }
                    }
                    self.finalize_policy_reserves_ref(
                        total_reserves,
                        policy_reserves,
                        &entry.state,
                        policy_coins.map(|(tid, pct)| (tid, pct, &mut *reins_credits)),
                        Some((
                            ObsSink::from_owner(reserve_observations),
                            PolicyReserveObsCtx {
                                scenario_id,
                                block_id,
                                month: alm_month,
                                valuation_date,
                                policy_id: &entry.policy_id,
                                policy_idx,
                                inner_config,
                                carry_slots: Some(policy_slots),
                                default_execution_path: "carry",
                            },
                        )),
                    );
                    *carry_fallback_count += 1;
                    return;
                }
                idx_chunk.flush(&carry_index.names, total_reserves, movements);
                *any_fired = true;

                let product = match self.products.get(&entry.product_key) {
                    Some(bp) => match bp.as_universal_life() {
                        Some(p) => p,
                        None => {
                            collector.record(crate::diagnostics::Diagnostic {
                            severity: crate::diagnostics::Severity::Error,
                            category:
                                crate::diagnostics::DiagnosticCategory::ReserveCalculationFailed,
                            context: crate::diagnostics::DiagnosticContext::alm_reserves(
                                block_id,
                                &entry.policy_id,
                                alm_month,
                            ),
                            message: format!(
                                "non-UL contract '{}' (product '{}') reached UL per-policy reserve \
                                     loop without being handled by its family dispatcher \
                                     (non_ul_fell_through_to_ul_loop)",
                                entry.policy_id, entry.product_key
                            ),
                        });
                            return;
                        }
                    },
                    None => {
                        collector.alm_missing_product_key(
                            block_id,
                            &entry.policy_id,
                            &entry.product_key,
                            alm_month,
                        );
                        return;
                    }
                };

                // The policy's actual premium schedule (per-policy mode falling
                // back to the product TOML default) — the reserve recipe's
                // `premium_mode` knob resolves against this inside the inner loop.
                let premium_mode = entry.overrides.premium_mode.unwrap_or(product.premium_mode);
                let (premium_per_payment, payment_interval) =
                    actuarial_math::policy_month::conventions::modal_schedule(
                        entry.overrides.annual_premium,
                        premium_mode,
                    );
                // reserve-carry-path: the policy's fund for the carry window on the
                // current basis — one twelve-month walk per policy per firing, shared
                // by every basis that asked for a path.
                let want_path = !inner_config
                    .frequency
                    .should_fire_for(alm_month + 1, entry.state.policy_month + 1);
                let fund_path: Option<(Vec<MonthlyPeriod>, PolicyState)> = (want_path
                    && inner_config
                        .valuations
                        .iter()
                        .any(|v| v.assumptions.emit_carry_path))
                .then(|| {
                    reserve_ctx
                        .assumptions_by_product
                        .get(&entry.product_key)
                        .and_then(|outer| {
                            inner_engine
                                .project_reprojected_path_to(
                                    &entry.state,
                                    product,
                                    outer,
                                    premium_per_payment,
                                    payment_interval,
                                    CARRY_PATH_MONTHS as u32,
                                    Some(entry.overrides.face_amount),
                                )
                                .ok()
                        })
                })
                .flatten();
                let carry_fund = fund_path.as_ref().map(|(periods, state_at_end)| CarryFund {
                    periods,
                    state_at_end,
                });

                let fractional_months = if alm_month == 0 {
                    0.0
                } else {
                    let snap_idx = next_monthiversary_index(entry.issue_date, valuation_date);
                    fractional_month_offset(entry.issue_date, snap_idx, valuation_date)
                };

                // Reuse chunk-local per-policy reserve map across policies.
                policy_reserves.clear();

                // Stochastic inner loop: the block pass already reserved this
                // policy against the hoisted scenario set (CTE of the block
                // aggregate, allocated back — aggregate-gpvad-reserve PR-4).
                let factor_values = reserve_ctx.econ.factor_values;
                if let (Some(_), Some(_)) = (&inner_config.stochastic, factor_values) {
                    if let Some(by_basis) = block_stochastic_idx.get(entry.policy_id.as_str()) {
                        for (basis_idx, valuation) in inner_config.valuations.iter().enumerate() {
                            if let Some(&allocated) = by_basis.get(valuation.basis_name.as_str()) {
                                let monthly_rate =
                                    valuation_monthly_rate(&valuation.assumptions, None);
                                let per_unit_adjusted = if entry.state.inforce > 0.0 {
                                    allocated / entry.state.inforce
                                } else {
                                    0.0
                                };
                                let per_unit_grid = adjust_reserve_to_valuation_date(
                                    per_unit_adjusted,
                                    monthly_rate,
                                    -fractional_months,
                                );
                                self.carry_after_firing(
                                    &entry.policy_id,
                                    &valuation.basis_name,
                                    alm_month,
                                    fractional_months,
                                    per_unit_grid,
                                    per_unit_adjusted,
                                    entry.state.inforce,
                                    None,
                                    monthly_rate,
                                    actuarial_math::gpvad::ReserveModelTier::FullEngine,
                                    &mut policy_slots[basis_idx],
                                    movements,
                                );
                                if let Some(slot) =
                                    policy_reserves.get_mut(valuation.basis_name.as_str())
                                {
                                    *slot += allocated;
                                } else {
                                    policy_reserves.insert(valuation.basis_name.clone(), allocated);
                                }
                            }
                        }
                    }
                    self.finalize_policy_reserves_ref(
                        total_reserves,
                        policy_reserves,
                        &entry.state,
                        policy_coins.map(|(tid, pct)| (tid, pct, &mut *reins_credits)),
                        Some((
                            ObsSink::from_owner(reserve_observations),
                            PolicyReserveObsCtx {
                                scenario_id,
                                block_id,
                                month: alm_month,
                                valuation_date,
                                policy_id: &entry.policy_id,
                                policy_idx,
                                inner_config,
                                carry_slots: None,
                                default_execution_path: "full_engine",
                            },
                        )),
                    );
                    return; // skip deterministic path
                }

                let is_audit = !self.audit_policy_ids.is_empty()
                    && self.audit_policy_ids.contains(&entry.policy_id);
                let vm20_cat = product.effective_vm20_category();

                for (basis_idx, valuation) in inner_config.valuations.iter().enumerate() {
                    // recipe-path-gpvad PR-2: a GPVAD-eligible fan-out basis was
                    // reserved by the block pass; its allocated share replaces the
                    // per-policy walk for this basis.
                    if !block_stochastic_idx.is_empty()
                        && let Some(allocated) = divert_block_reserve_idx(
                            &block_stochastic_idx,
                            &entry.policy_id,
                            &valuation.basis_name,
                            policy_reserves,
                        )
                    {
                        let monthly_rate = valuation_monthly_rate(&valuation.assumptions, None);
                        let per_unit_adjusted = if entry.state.inforce > 0.0 {
                            allocated / entry.state.inforce
                        } else {
                            0.0
                        };
                        let per_unit_grid = adjust_reserve_to_valuation_date(
                            per_unit_adjusted,
                            monthly_rate,
                            -fractional_months,
                        );
                        self.carry_after_firing(
                            &entry.policy_id,
                            &valuation.basis_name,
                            alm_month,
                            fractional_months,
                            per_unit_grid,
                            per_unit_adjusted,
                            entry.state.inforce,
                            None,
                            monthly_rate,
                            actuarial_math::gpvad::ReserveModelTier::FullEngine,
                            &mut policy_slots[basis_idx],
                            movements,
                        );
                        continue;
                    }

                    let pre = &precomputed_bases[&(entry.product_key.as_str(), basis_idx)];
                    if let Err(ref err_msg) = pre.discount {
                        collector.alm_reserve_failed(
                            block_id,
                            &entry.policy_id,
                            &valuation.basis_name,
                            alm_month,
                            err_msg,
                        );
                        continue;
                    }

                    let per_firing_credited_series = if pre.has_per_firing_credited {
                        pre.credited_by_pm0.get(&entry.state.policy_month)
                    } else {
                        None
                    };
                    let pre_valuation: &InnerLoopValuation<'a> = if pre.has_per_firing_credited {
                        &pre.valuation_by_pm0[&entry.state.policy_month]
                    } else if let Some(ref v) = pre.valuation_base {
                        v
                    } else {
                        valuation
                    };

                    // Audit policies clone the precomputed valuation to attach
                    // `audit = true` and `policy_id`; non-audit policies borrow the
                    // precomputed valuation with zero allocations/clones.
                    let audit_valuation;
                    let effective_valuation: &InnerLoopValuation<'a> = if is_audit {
                        let mut a = pre_valuation.assumptions.clone();
                        a.audit = true;
                        a.policy_id.clone_from(&entry.policy_id);
                        audit_valuation = Some(InnerLoopValuation {
                            basis_name: pre_valuation.basis_name.clone(),
                            assumptions: a,
                            reserve_fn: Arc::clone(&pre_valuation.reserve_fn),
                            premium_per_payment: pre_valuation.premium_per_payment,
                            floor_at_zero: pre_valuation.floor_at_zero,
                            recipe: pre_valuation.recipe.clone(),
                            prescribed_assumptions: pre_valuation.prescribed_assumptions.clone(),
                            alt_min_assumptions: pre_valuation.alt_min_assumptions.clone(),
                            scenario_registry: pre_valuation.scenario_registry,
                        });
                        audit_valuation.as_ref().unwrap()
                    } else {
                        pre_valuation
                    };

                    let group_sert = block_group_sert
                        .get(valuation.basis_name.as_str())
                        .and_then(|m| m.get(&vm20_cat));

                    if pre.overrides.is_empty() {
                        // PR-3b2b: reserve-horizon-grading hook (clean recipe path
                        // only — no audit/override/per-firing discount/credited
                        // series, where `reserve == inner_result.reserve`).
                        if !is_audit
                            && !pre.has_per_firing_discount
                            && per_firing_credited_series.is_none()
                            && let Some(recipe) = valuation.recipe.as_ref()
                            && self.grade_configs.contains_key(&valuation.basis_name)
                            && recipe.is_gradeable()
                        {
                            let terminal_months = alm_month
                                + (product.maturity_age * 12)
                                    .saturating_sub(entry.state.attained_age_months);
                            match self.graded_recipe_reserve_with_anchors(
                                &inner_engine,
                                recipe,
                                &entry.product_key,
                                valuation,
                                &entry.state,
                                product,
                                premium_per_payment,
                                payment_interval,
                                entry.overrides.face_amount,
                                &entry.policy_id,
                                alm_month,
                                terminal_months,
                                grade_anchor_snapshot.as_ref(),
                                Some(anchor_updates),
                            ) {
                                Ok(outcome) => {
                                    // reserve-carry-path: a graded firing carries flat (FR-7).
                                    let monthly_rate =
                                        valuation_monthly_rate(&valuation.assumptions, None);
                                    self.carry_after_firing(
                                        &entry.policy_id,
                                        &valuation.basis_name,
                                        alm_month,
                                        fractional_months,
                                        outcome.reported,
                                        adjust_reserve_to_valuation_date(
                                            outcome.reported,
                                            monthly_rate,
                                            fractional_months,
                                        ),
                                        entry.state.inforce,
                                        None,
                                        monthly_rate,
                                        actuarial_math::gpvad::ReserveModelTier::FullEngine,
                                        &mut policy_slots[basis_idx],
                                        movements,
                                    );
                                    add_graded_outcome(
                                        policy_reserves,
                                        &valuation.basis_name,
                                        &outcome,
                                        monthly_rate,
                                        fractional_months,
                                        entry.state.inforce,
                                    )
                                }
                                Err(e) => collector.alm_reserve_failed(
                                    block_id,
                                    &entry.policy_id,
                                    &valuation.basis_name,
                                    alm_month,
                                    &e.to_string(),
                                ),
                            }
                            continue;
                        }

                        let result = inner_engine
                            .project_inner_loop_with_face_amount_recipe_aware_with_sert(
                                &entry.state,
                                product,
                                effective_valuation,
                                premium_per_payment,
                                payment_interval,
                                entry.overrides.face_amount,
                                self.at_issue_solve_injection(
                                    &inner_engine,
                                    &entry.product_key,
                                    product,
                                    effective_valuation,
                                    premium_per_payment,
                                    payment_interval,
                                    entry.overrides.face_amount,
                                    entry.state.issue_year,
                                    pre.has_per_firing_discount
                                        || per_firing_credited_series.is_some()
                                        || pre.has_per_firing_inflation,
                                )
                                .as_deref(),
                                carry_fund.as_ref(),
                                want_path,
                                group_sert,
                                Some(val_date_str.as_str()),
                                None,
                            );

                        match result {
                            Ok(mut inner_result) => {
                                let reserve = if inner_result.breakdown.is_none()
                                    && (is_audit
                                        || pre.has_per_firing_discount
                                        || per_firing_credited_series.is_some()
                                        || pre.has_per_firing_inflation)
                                {
                                    let raw = (valuation.reserve_fn)(&inner_result.accumulator);
                                    if valuation.floor_at_zero {
                                        raw.max(0.0)
                                    } else {
                                        raw
                                    }
                                } else {
                                    inner_result.reserve
                                };

                                let monthly_rate =
                                    valuation_monthly_rate(&valuation.assumptions, None);
                                let adjusted_reserve = adjust_reserve_to_valuation_date(
                                    reserve,
                                    monthly_rate,
                                    fractional_months,
                                );
                                let scaled_reserve = adjusted_reserve * entry.state.inforce;
                                self.carry_after_firing(
                                    &entry.policy_id,
                                    &inner_result.basis_name,
                                    alm_month,
                                    fractional_months,
                                    reserve,
                                    adjusted_reserve,
                                    entry.state.inforce,
                                    inner_result.carry_path.take(),
                                    monthly_rate,
                                    actuarial_math::gpvad::ReserveModelTier::FullEngine,
                                    &mut policy_slots[basis_idx],
                                    movements,
                                );
                                if let Some(slot) =
                                    policy_reserves.get_mut(inner_result.basis_name.as_str())
                                {
                                    *slot += scaled_reserve;
                                } else {
                                    policy_reserves
                                        .insert(inner_result.basis_name.clone(), scaled_reserve);
                                }

                                // R6: PV-weight the best-estimate liability duration.
                                dur_acc.observe(
                                    &inner_result.basis_name,
                                    inner_result.liability_duration,
                                    scaled_reserve,
                                );

                                // PR-3b1: capture NPR/DR/SR components as separate bases.
                                emit_reserve_components(
                                    policy_reserves,
                                    &inner_result.basis_name,
                                    inner_result.breakdown.as_ref(),
                                    monthly_rate,
                                    fractional_months,
                                    entry.state.inforce,
                                );

                                // T-5b.2: capture per-policy reserve breakdown for audit policies.
                                if is_audit && let Some(mut bd) = inner_result.breakdown {
                                    bd.expense_inflation = pre.inflation.as_deref().cloned();
                                    let key = (
                                        entry.policy_id.clone(),
                                        alm_month,
                                        inner_result.basis_name.clone(),
                                    );
                                    if let Ok(mut map) = self.audit_reserve_breakdowns.lock() {
                                        map.entry(key).or_insert(bd);
                                    }
                                }

                                // Collect inner loop periods for audit output
                                if !inner_result.audit_periods.is_empty()
                                    && let Ok(mut map) =
                                        self.scenario_state().audit_inner_loop_periods.lock()
                                {
                                    map.entry(entry.policy_id.clone()).or_insert_with(|| {
                                        (
                                            inner_result.basis_name.clone(),
                                            inner_result.audit_periods,
                                        )
                                    });
                                }
                            }
                            Err(e) => {
                                collector.alm_reserve_failed(
                                    block_id,
                                    &entry.policy_id,
                                    &valuation.basis_name,
                                    alm_month,
                                    &e.to_string(),
                                );
                            }
                        }
                    } else {
                        // Overrides present: `effective_valuation` already carries
                        // the firing's patched scalars/curves/series (`floor_at_zero = false`).
                        let result = inner_engine
                            .project_inner_loop_with_face_amount_recipe_aware_with_sert(
                                &entry.state,
                                product,
                                effective_valuation,
                                premium_per_payment,
                                payment_interval,
                                entry.overrides.face_amount,
                                self.at_issue_solve_injection(
                                    &inner_engine,
                                    &entry.product_key,
                                    product,
                                    effective_valuation,
                                    premium_per_payment,
                                    payment_interval,
                                    entry.overrides.face_amount,
                                    entry.state.issue_year,
                                    true,
                                )
                                .as_deref(),
                                carry_fund.as_ref(),
                                want_path,
                                group_sert,
                                Some(val_date_str.as_str()),
                                None,
                            )
                            .map(|mut inner_result| {
                                if inner_result.breakdown.is_none() {
                                    let raw = (valuation.reserve_fn)(&inner_result.accumulator);
                                    inner_result.reserve = if valuation.floor_at_zero {
                                        raw.max(0.0)
                                    } else {
                                        raw
                                    };
                                }
                                inner_result
                            });

                        match result {
                            Ok(mut inner_result) => {
                                let monthly_rate = valuation_monthly_rate(
                                    &valuation.assumptions,
                                    pre.overrides.discount_rate,
                                );
                                let adjusted_reserve = adjust_reserve_to_valuation_date(
                                    inner_result.reserve,
                                    monthly_rate,
                                    fractional_months,
                                );
                                let scaled_reserve = adjusted_reserve * entry.state.inforce;
                                self.carry_after_firing(
                                    &entry.policy_id,
                                    &inner_result.basis_name,
                                    alm_month,
                                    fractional_months,
                                    inner_result.reserve,
                                    adjusted_reserve,
                                    entry.state.inforce,
                                    inner_result.carry_path.take(),
                                    monthly_rate,
                                    actuarial_math::gpvad::ReserveModelTier::FullEngine,
                                    &mut policy_slots[basis_idx],
                                    movements,
                                );
                                if let Some(slot) =
                                    policy_reserves.get_mut(inner_result.basis_name.as_str())
                                {
                                    *slot += scaled_reserve;
                                } else {
                                    policy_reserves
                                        .insert(inner_result.basis_name.clone(), scaled_reserve);
                                }

                                // R6: PV-weight the best-estimate liability duration.
                                dur_acc.observe(
                                    &inner_result.basis_name,
                                    inner_result.liability_duration,
                                    scaled_reserve,
                                );

                                // PR-3b1: capture NPR/DR/SR components as separate bases.
                                emit_reserve_components(
                                    policy_reserves,
                                    &inner_result.basis_name,
                                    inner_result.breakdown.as_ref(),
                                    monthly_rate,
                                    fractional_months,
                                    entry.state.inforce,
                                );

                                // T-5b.2: capture breakdown for audit policies (overrides path)
                                if is_audit && let Some(mut bd) = inner_result.breakdown {
                                    bd.expense_inflation = pre.inflation.as_deref().cloned();
                                    let key = (
                                        entry.policy_id.clone(),
                                        alm_month,
                                        inner_result.basis_name.clone(),
                                    );
                                    if let Ok(mut map) = self.audit_reserve_breakdowns.lock() {
                                        map.entry(key).or_insert(bd);
                                    }
                                }

                                // Collect inner loop periods for audit output
                                if !inner_result.audit_periods.is_empty()
                                    && let Ok(mut map) =
                                        self.scenario_state().audit_inner_loop_periods.lock()
                                {
                                    map.entry(entry.policy_id.clone()).or_insert_with(|| {
                                        (
                                            inner_result.basis_name.clone(),
                                            inner_result.audit_periods,
                                        )
                                    });
                                }
                            }
                            Err(e) => {
                                collector.alm_reserve_failed(
                                    block_id,
                                    &entry.policy_id,
                                    &valuation.basis_name,
                                    alm_month,
                                    &e.to_string(),
                                );
                            }
                        }
                    }
                }
                self.finalize_policy_reserves_ref(
                    total_reserves,
                    policy_reserves,
                    &entry.state,
                    policy_coins.map(|(tid, pct)| (tid, pct, &mut *reins_credits)),
                    Some((
                        ObsSink::from_owner(reserve_observations),
                        PolicyReserveObsCtx {
                            scenario_id,
                            block_id,
                            month: alm_month,
                            valuation_date,
                            policy_id: &entry.policy_id,
                            policy_idx,
                            inner_config,
                            carry_slots: None,
                            default_execution_path: "full_engine",
                        },
                    )),
                );
            };

        let mut carry_guard = self.checkout_block_carry(block_id, policies, inner_loop_configs);
        let mut va_movements: HashMap<String, ReserveMovement> = HashMap::new();
        let mut pre_reins_credits: BTreeMap<String, HashMap<String, f64>> = BTreeMap::new();
        let mut pre_observations = Phase5ReserveObs::empty_for(self.reconciliation_mode);
        if !dispatched_carry_seeds.is_empty() {
            let carry_store = carry_guard.store_mut();
            for (seed, seed_tier) in &dispatched_carry_seeds {
                let entry = &policies[seed.policy_idx];
                let path = super::reserve_coverage::tier_label(*seed_tier);
                let amount = seed.per_unit_adjusted * entry.state.inforce;
                match &mut pre_observations {
                    Phase5ReserveObs::Full(out) => {
                        out.push(actuarial_math::common::ProducedReserveObservation {
                            scenario_id,
                            block_id: block_id.to_string(),
                            month: alm_month,
                            policy_id: entry.policy_id.clone(),
                            basis: seed.basis_name.clone(),
                            produced_kind:
                                actuarial_math::common::ProducedReserveKind::FreshValuation,
                            amount,
                            source_month: Some(alm_month),
                            source_date: Some(valuation_date),
                            method: String::new(),
                            edition: String::new(),
                            execution_path: path.to_string(),
                        });
                    }
                    Phase5ReserveObs::Compact(out) => {
                        out.push(CompactReserveObs {
                            policy_idx: seed.policy_idx,
                            basis: ObsBasis::Valuation(seed.basis_idx),
                            kind: actuarial_math::common::ProducedReserveKind::FreshValuation,
                            amount,
                            source_month: Some(alm_month),
                            source_date: Some(valuation_date),
                            execution_path: path,
                        });
                    }
                }
                if let Some(reins) = self.active_reinsurance()
                    && let Some((tid, pct)) = super::reinsurance::active_coinsurance_for(
                        reins,
                        &entry.product_id,
                        valuation_date,
                    )
                {
                    let credit = pct * seed.per_unit_adjusted * entry.state.inforce;
                    super::reinsurance::record_treaty_reserve_credit(
                        &mut pre_reins_credits,
                        tid,
                        &seed.basis_name,
                        credit,
                    );
                }
                let slots = carry_store.policy_slots_mut(seed.policy_idx);
                if let Some(slot) = slots.get_mut(seed.basis_idx) {
                    self.carry_after_firing(
                        &entry.policy_id,
                        &seed.basis_name,
                        alm_month,
                        seed.fractional_months,
                        seed.per_unit_reserve,
                        seed.per_unit_adjusted,
                        entry.state.inforce,
                        None,
                        seed.monthly_rate,
                        *seed_tier,
                        slot,
                        &mut va_movements,
                    );
                }
            }
        }
        match &mut pre_observations {
            Phase5ReserveObs::Full(out) => out.extend(pre_derived_observations),
            Phase5ReserveObs::Compact(out) => out.extend(pre_derived_compact),
        }
        let (
            total_reserves,
            reinsurance_credits_by_treaty,
            mut movements,
            dur_acc,
            reserve_observations,
            any_fired,
            any_carried,
        ) = {
            let (offsets, carry_entries) = carry_guard.store_mut().split_mut();

            // Fixed-size policy chunks with disjoint `&mut [Option<CarryEntry>]` split
            // borrows (`policy_carry_offsets[pol_idx] + basis_idx`), folded sequentially
            // in deterministic chunk/policy order for both sequential and parallel runs
            // (no schedule-dependent Rayon fold/reduce; `#808` keeps seq == par bit-identical).
            const POLICY_CHUNK: usize = 64;
            let mut chunk_slices = Vec::with_capacity(policies.len().div_ceil(POLICY_CHUNK));
            let mut remaining_carry = carry_entries;
            for (chunk_idx, policy_chunk) in policies.chunks(POLICY_CHUNK).enumerate() {
                let pol_start = chunk_idx * POLICY_CHUNK;
                let pol_end = pol_start + policy_chunk.len();
                let carry_len = offsets[pol_end] - offsets[pol_start];
                let (chunk_carry, rest) = remaining_carry.split_at_mut(carry_len);
                remaining_carry = rest;
                chunk_slices.push((pol_start, policy_chunk, chunk_carry));
            }

            let eval_chunk = |(pol_start, policy_chunk, chunk_carry): &mut (
                usize,
                &[PolicyStateEntry],
                &mut [Option<super::carry::CarryEntry>],
            )| {
                let mut chunk_reserves: HashMap<String, f64> = HashMap::new();
                let mut chunk_reins_credits: BTreeMap<String, HashMap<String, f64>> =
                    BTreeMap::new();
                let mut chunk_movements: HashMap<String, ReserveMovement> = HashMap::new();
                let mut chunk_dur = LiabilityDurationAccumulator::default();
                let mut policy_reserves: HashMap<String, f64> = HashMap::new();
                let mut grade_anchor_updates: Vec<((String, String), GradeAnchors)> = Vec::new();
                let mut carried_coverage: Vec<(usize, usize)> = Vec::new();
                let mut carried_coverage_named: Vec<(usize, String)> = Vec::new();
                let mut chunk_observations = Phase5ReserveObs::empty_for(self.reconciliation_mode);
                let mut idx_chunk = IndexedCarryChunk::new(carry_index.names.len());
                let (mut any_fired, mut any_carried) = (false, false);
                let (mut carry_fast_count, mut carry_fallback_count) = (0u64, 0u64);
                let chunk_carry_base = offsets[*pol_start];

                for (local_idx, entry) in policy_chunk.iter().enumerate() {
                    let pol_idx = *pol_start + local_idx;
                    let slot_start = offsets[pol_idx] - chunk_carry_base;
                    let slot_end = offsets[pol_idx + 1] - chunk_carry_base;
                    eval_policy(
                        entry,
                        pol_idx,
                        &mut chunk_carry[slot_start..slot_end],
                        &mut chunk_reserves,
                        &mut chunk_reins_credits,
                        &mut chunk_movements,
                        &mut chunk_dur,
                        &mut policy_reserves,
                        &mut carried_coverage,
                        &mut carried_coverage_named,
                        &mut grade_anchor_updates,
                        &mut chunk_observations,
                        &mut idx_chunk,
                        &mut any_fired,
                        &mut any_carried,
                        &mut carry_fast_count,
                        &mut carry_fallback_count,
                    );
                }
                idx_chunk.flush(
                    &carry_index.names,
                    &mut chunk_reserves,
                    &mut chunk_movements,
                );

                ChunkReserveOutcome {
                    reserves: chunk_reserves,
                    reinsurance_credits_by_treaty: chunk_reins_credits,
                    movements: chunk_movements,
                    dur_acc: chunk_dur,
                    grade_anchor_updates,
                    carried_coverage,
                    carried_coverage_named,
                    reserve_observations: chunk_observations,
                    any_fired,
                    any_carried,
                    carry_fast_count,
                    carry_fallback_count,
                }
            };

            let chunk_outcomes: Vec<ChunkReserveOutcome> = if parallel {
                chunk_slices.par_iter_mut().map(eval_chunk).collect()
            } else {
                chunk_slices.iter_mut().map(eval_chunk).collect()
            };

            let mut reserves: HashMap<String, f64> = HashMap::new();
            let mut reins_credits: BTreeMap<String, HashMap<String, f64>> = BTreeMap::new();
            let mut movements: HashMap<String, ReserveMovement> = HashMap::new();
            let mut dur_acc = LiabilityDurationAccumulator::default();
            let mut reserve_observations = pre_observations;
            let (mut any_fired, mut any_carried) = (false, false);
            let (mut total_carry_fast, mut total_carry_fallback) = (0u64, 0u64);
            let has_anchor_updates = chunk_outcomes
                .iter()
                .any(|c| !c.grade_anchor_updates.is_empty());
            let scenario_state = self.scenario_state();
            let mut merged_anchors = if has_anchor_updates {
                scenario_state.grade_anchors.lock().ok()
            } else {
                None
            };
            for chunk_out in chunk_outcomes {
                any_fired |= chunk_out.any_fired;
                any_carried |= chunk_out.any_carried;
                total_carry_fast += chunk_out.carry_fast_count;
                total_carry_fallback += chunk_out.carry_fallback_count;
                for (basis, reserve) in chunk_out.reserves {
                    *reserves.entry(basis).or_insert(0.0) += reserve;
                }
                super::reinsurance::merge_treaty_reserve_credits(
                    &mut reins_credits,
                    chunk_out.reinsurance_credits_by_treaty,
                );
                for (basis, mv) in chunk_out.movements {
                    Self::record_movement(&mut movements, &basis, mv);
                }
                dur_acc.merge(chunk_out.dur_acc);
                if let Some(ref mut anchors) = merged_anchors {
                    for (k, v) in chunk_out.grade_anchor_updates {
                        anchors.insert(k, v);
                    }
                }
                for (pol_idx, cov_slot) in chunk_out.carried_coverage {
                    coverage.record_by_idx_slot(pol_idx, cov_slot);
                }
                for (pol_idx, basis) in chunk_out.carried_coverage_named {
                    coverage.record_by_idx(pol_idx, &basis);
                }
                reserve_observations.extend(chunk_out.reserve_observations);
            }
            if total_carry_fast > 0 {
                scenario_state
                    .carry_fast_path_policies
                    .fetch_add(total_carry_fast, std::sync::atomic::Ordering::Relaxed);
            }
            if total_carry_fallback > 0 {
                scenario_state
                    .carry_fallback_path_policies
                    .fetch_add(total_carry_fallback, std::sync::atomic::Ordering::Relaxed);
            }
            for (basis, reserve) in pre_reserves {
                *reserves.entry(basis).or_insert(0.0) += reserve;
            }
            super::reinsurance::merge_treaty_reserve_credits(&mut reins_credits, pre_reins_credits);
            (
                reserves,
                reins_credits,
                movements,
                dur_acc,
                reserve_observations,
                any_fired,
                any_carried,
            )
        };

        let inputs = DurationPassInputs {
            policies,
            inner_loop_configs,
            stochastic_scenarios: &stochastic_scenarios,
            alm_month,
            valuation_date,
            parallel,
            econ: reserve_ctx.econ,
            block_id,
            collector,
        };
        let resolved = self.resolve_block_liability_duration(&inputs, dur_acc.resolve());
        for (basis, mv) in va_movements {
            Self::record_movement(&mut movements, &basis, mv);
        }
        if !dispatched_ids.is_empty() {
            for basis in &dispatched_bases {
                if let Some(m) = movements.get_mut(basis) {
                    m.model_tier = actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel;
                }
            }
        }
        self.add_derived_movements(&total_reserves, &mut movements);
        let _completeness = coverage.verify_and_record_diagnostics(
            policies,
            alm_month,
            inner_loop_configs,
            reserve_ctx.econ.factor_values.is_some(),
            reserve_ctx.econ.risk_free_rate.is_finite() && reserve_ctx.econ.risk_free_rate > 0.0,
            &total_reserves,
            block_id,
            collector,
        );
        let fired = !dispatched_ids.is_empty() || !dispatched_carry_seeds.is_empty() || any_fired;
        let interval_kind = if fired {
            ReserveIntervalKind::Firing
        } else if any_carried {
            ReserveIntervalKind::Carry
        } else {
            ReserveIntervalKind::NoWork
        };
        BlockReserveOutcome {
            reserves: total_reserves,
            reinsurance_credits_by_treaty,
            movements,
            liability_duration: resolved.0,
            liability_measures: resolved.1,
            reserve_observations,
            dispatched_ids,
            interval_kind,
        }
    }

    /// Look up the initializer for a valuation basis and compute overrides.
    fn get_overrides(
        reserve_ctx: &ReserveComputeContext<'_>,
        valuation: &InnerLoopValuation<'_>,
        alm_month: u32,
        valuation_date: NaiveDate,
    ) -> ScalarOverrides {
        let initializer: &dyn InnerLoopInitializer = match reserve_ctx.initializers {
            Some(map) => match map.get(&valuation.basis_name) {
                Some(init) => init.as_ref(),
                None => &DEFAULT_INITIALIZER,
            },
            None => &DEFAULT_INITIALIZER,
        };

        let ctx = InnerLoopInitContext {
            alm_month,
            valuation_date,
            economic_data: reserve_ctx.econ,
            economic_scenario: reserve_ctx.economic_scenario,
            asset_portfolio: reserve_ctx.asset_portfolio,
            credited_rate_history: reserve_ctx.credited_rate_history,
            earned_rate_history: reserve_ctx.earned_rate_history,
            current_credited_rate: reserve_ctx.current_credited_rate,
            basis_name: &valuation.basis_name,
            original_discount_rate: valuation.assumptions.discount_rate,
            original_credited_rate_monthly: valuation.assumptions.credited_rate_monthly,
        };

        initializer.initialize(&ctx)
    }

    /// Dispatch all stochastic-firing policies of a block through the
    /// configured `ReserveDispatcher` as simplified-model batches
    /// (spec: run-config remote workers). Returns the set of policy ids
    /// whose reserves were dispatched — the caller skips those in the
    /// per-policy loop. On dispatch failure the affected policies are NOT
    /// in the returned set, so they fall back to the in-process path.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_stochastic_reserves(
        &self,
        dispatcher: &dyn ReserveDispatcher,
        policies: &[PolicyStateEntry],
        alm_month: u32,
        valuation_date: NaiveDate,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
        block_id: &str,
        collector: &DiagnosticCollector,
        reserve_ctx: &ReserveComputeContext<'_>,
        total_reserves: &mut HashMap<String, f64>,
    ) -> super::stochastic_dispatch::StochasticDispatchOutcome {
        use super::reserve_backstops::{GpuRoutingRefusal, KernelRefusalReason};
        use super::stochastic_dispatch::{
            FamilyClassification, FamilyRouting, ScreenedEligibility, StochasticDispatchOutcome,
            classify_ul_batch_execution, collect_subgroup_basis_names, insert_routing_bucket,
            record_alm_warning, screen_block_eligibility, validate_ul_batch_reserves,
        };
        use crate::alm::reserve_dispatch::{
            AlAssetContext, BatchProjectionParams, PolicySnapshot, ReserveBatch,
        };
        let mut outcome = StochasticDispatchOutcome::default();

        // Outer CIR factors gate stochastic firing exactly like the local path.
        let Some(factors) = reserve_ctx.econ.factor_values else {
            return outcome;
        };

        // Eligible = inforce + stochastic config + firing this month + all product
        // mechanics supported by the simplified GPU kernel. Policies using
        // unsupported mechanics (flat-dollar surrender, duration-varying or
        // annual charges, Option C, multi-shadow NLG) stay on FullEngine so the
        // simplified kernel never silently miscomputes them.
        let mut kernel_gate_by_product: HashMap<&str, Option<&'static str>> = HashMap::new();
        let eligible_pairs = match screen_block_eligibility(
            policies,
            alm_month,
            inner_loop_configs,
            None,
            self.cte_aggregation_grouping,
            "mixed fixed UL and other stochastic product families in the same block",
            |e, cfg| {
                let Some(ul) = self
                    .products
                    .get(&e.product_key)
                    .and_then(|p| p.as_universal_life())
                else {
                    // Non-UL stochastic products (e.g. VA/RILA handled by their own
                    // registered kernel dispatchers) do not enter `UlStandard` batches.
                    // Pure VA/RILA blocks skip `UlStandard` silently; mixed UL + non-UL
                    // blocks abort below so block-level CTE is never split across kernels.
                    return FamilyClassification::Other;
                };
                if ul.indexed_crediting.is_some() {
                    // Indexed UL is handled by `dispatch_iul_stochastic_reserves` (`KernelId::Iul`).
                    // Pure IUL blocks skip `UlStandard` silently; mixed fixed+indexed blocks
                    // abort below so block-level CTE is never split across two kernels.
                    return FamilyClassification::Other;
                }
                let kernel_reason = *kernel_gate_by_product
                    .entry(e.product_key.as_str())
                    .or_insert_with(|| gpu_kernel_unsupported_reason(ul));
                if let Some(reason) = kernel_reason {
                    return FamilyClassification::Member(Err(reason));
                }
                if let Some(reason) = gpu_recipe_unsupported_reason(ul, &e.state, cfg) {
                    return FamilyClassification::Member(Err(reason));
                }
                FamilyClassification::Member(Ok(()))
            },
        ) {
            ScreenedEligibility::Empty => return outcome,
            ScreenedEligibility::Refused {
                reasons: reasons_str,
                refusal,
            } => {
                record_alm_warning(
                    collector,
                    crate::diagnostics::DiagnosticCategory::KernelFallback,
                    block_id,
                    alm_month,
                    format!(
                        "routing entire block to FullEngine instead of simplified GPU kernel \
                         to preserve block-level CTE (unsupported product mechanics: {})",
                        reasons_str.join(", ")
                    ),
                );
                // All-or-nothing block dispatch: never split a block into a kernel CTE
                // plus a separate CPU CTE, and keep `ReserveMovement.model_tier` truthful.
                return StochasticDispatchOutcome::refused(refusal);
            }
            ScreenedEligibility::Eligible(pairs) => pairs,
        };

        // Collect distinct valuation bases across eligible policies (preserving
        // declaration order) so multi-basis configs value every basis on the GPU
        // with its own assumptions, tables, and parameters — never silently
        // valuing only `valuations[0]` and dropping bases 1..N.
        let basis_names = collect_subgroup_basis_names(&eligible_pairs, inner_loop_configs);
        if basis_names.is_empty() {
            return outcome;
        }
        let eligible_idx: HashMap<&str, usize> = eligible_pairs
            .iter()
            .map(|&(pol_idx, e)| (e.policy_id.as_str(), pol_idx))
            .collect();
        let eligible: Vec<&PolicyStateEntry> = eligible_pairs.into_iter().map(|(_, e)| e).collect();

        let multi_basis = basis_names.len() > 1;
        let per_product_key = self.cte_aggregation_grouping
            == actuarial_math::gpvad::CteAggregationGrouping::ProductKey;
        let mut batch_meta: HashMap<
            String,
            (
                &str,
                Vec<&PolicyStateEntry>,
                &InnerLoopValuation<'_>,
                actuarial_math::gpu::KernelId,
                u64,
            ),
        > = HashMap::with_capacity(basis_names.len());
        let mut batches: Vec<ReserveBatch> = Vec::with_capacity(basis_names.len());

        for basis_name in &basis_names {
            let full_basis_eligible: Vec<&PolicyStateEntry> = eligible
                .iter()
                .copied()
                .filter(|e| {
                    inner_loop_configs
                        .get(&e.product_key)
                        .and_then(|cfg| valuation_for_basis(cfg, basis_name))
                        .is_some()
                })
                .collect();
            if full_basis_eligible.is_empty() {
                continue;
            }
            let subgroups: Vec<(Option<&str>, Vec<&PolicyStateEntry>)> = if per_product_key {
                let mut grouped: Vec<(Option<&str>, Vec<&PolicyStateEntry>)> = Vec::new();
                let mut key_idx: HashMap<&str, usize> = HashMap::new();
                for entry in full_basis_eligible {
                    let pkey = entry.product_key.as_str();
                    if let Some(&idx) = key_idx.get(pkey) {
                        grouped[idx].1.push(entry);
                    } else {
                        let idx = grouped.len();
                        key_idx.insert(pkey, idx);
                        grouped.push((Some(pkey), vec![entry]));
                    }
                }
                grouped
            } else {
                vec![(None, full_basis_eligible)]
            };
            let multi_subgroup = subgroups.len() > 1;

            for (subgroup_key, basis_eligible) in subgroups {
                let first_cfg = inner_loop_configs
                    .get(&basis_eligible[0].product_key)
                    .expect("eligibility checked");
                let stochastic = first_cfg.stochastic.as_ref().expect("eligibility checked");
                let target_valuation =
                    valuation_for_basis(first_cfg, basis_name).expect("basis_eligible filtered");

                // Validate that every distinct product in `basis_eligible` agrees on
                // batch-wide stochastic parameters (num_scenarios, projection_months,
                // seed, cte_level, discount_rate, credited_rate) rather than silently
                // inheriting `basis_eligible[0]`'s parameters (A10).
                let mut checked_param_keys: std::collections::HashSet<&str> =
                    std::collections::HashSet::new();
                checked_param_keys.insert(basis_eligible[0].product_key.as_str());
                for &entry in &basis_eligible[1..] {
                    if !checked_param_keys.insert(entry.product_key.as_str()) {
                        continue;
                    }
                    let other_cfg = inner_loop_configs
                        .get(&entry.product_key)
                        .expect("eligibility checked");
                    let other_stoch = other_cfg.stochastic.as_ref().expect("eligibility checked");
                    let other_val = valuation_for_basis(other_cfg, basis_name)
                        .expect("basis_eligible filtered");
                    if let Some(reason) = stochastic_batch_params_mismatch(
                        stochastic,
                        target_valuation,
                        other_stoch,
                        other_val,
                        true,
                    ) {
                        collector.record(crate::diagnostics::Diagnostic {
                            severity: crate::diagnostics::Severity::Warning,
                            category: crate::diagnostics::DiagnosticCategory::KernelFallback,
                            context: crate::diagnostics::DiagnosticContext::alm(
                                block_id, alm_month,
                            ),
                            message: format!(
                                "routing block '{}' to FullEngine instead of simplified GPU kernel \
                             to avoid parameter mismatch across products on basis '{}' ({reason})",
                                block_id, basis_name
                            ),
                        });
                        return StochasticDispatchOutcome::refused_r(
                            KernelRefusalReason::HeterogeneousStochasticSettings,
                        );
                    }
                }

                // Scenario template with the local path's exact seeding convention
                // (see build_stochastic_scenario_sets): seed + alm_month × 10_000.
                let mut scenario_template = stochastic.scenario_template.clone();
                scenario_template.seed = stochastic.seed.wrapping_add(alm_month as u64 * 10_000);

                let first_ul_product = basis_eligible
                    .first()
                    .and_then(|entry| self.products.get(&entry.product_key))
                    .and_then(|p| p.as_universal_life());
                let first_expenses = extract_gpu_expense_charges(
                    first_ul_product,
                    basis_eligible
                        .first()
                        .map(|e| e.state.policy_month)
                        .unwrap_or(1),
                );
                let params = BatchProjectionParams {
                    max_months: stochastic.scenario_template.projection_months,
                    discount_rate_annual: target_valuation.assumptions.discount_rate,
                    credited_rate_annual: ((1.0
                        + target_valuation.assumptions.credited_rate_monthly)
                        .powi(12))
                        - 1.0,
                    corridor_factor: 1.0,
                    expense_rate_monthly: first_expenses.percent_of_av_monthly,
                    cte_level: stochastic.cte_level,
                    coi_discount_rate_monthly: build_gpu_coi_discount_rate_monthly(
                        first_ul_product,
                    ),
                };

                let asset_context = AlAssetContext {
                    portfolio: extract_roll_forward_portfolio(reserve_ctx.asset_portfolio),
                    credited_rate_strategy:
                        actuarial_math::gpu::CreditedRateStrategyType::PriorMonthEarned,
                    estimated_net_cash_flow: 0.0,
                    runoff_factor: 0.998,
                    initial_factors: factors,
                    credit_spread: reserve_ctx.econ.credit_spread,
                    scenario_template,
                };

                // Build or reuse run-cached static TableSet for this basis across all firings,
                // validating per-cell active-horizon mortality/lapse coverage (F6).
                let mut cell_index_by_key: HashMap<&str, usize> = HashMap::new();
                let mut cell_representatives: Vec<&PolicyStateEntry> = Vec::new();
                let mut cell_bounds: Vec<UlCellHorizonBounds> = Vec::new();
                let horizon = stochastic.scenario_template.projection_months;
                for &entry in &basis_eligible {
                    let key = entry.product_key.as_str();
                    let idx = if let Some(&existing) = cell_index_by_key.get(key) {
                        existing
                    } else {
                        let idx = cell_representatives.len();
                        cell_index_by_key.insert(key, idx);
                        cell_representatives.push(entry);
                        cell_bounds.push(UlCellHorizonBounds::default());
                        idx
                    };
                    let maturity_age = self
                        .products
                        .get(key)
                        .and_then(|p| p.as_universal_life())
                        .map(|u| u.maturity_age)
                        .unwrap_or(121);
                    cell_bounds[idx].extend_with_policy(entry, maturity_age, horizon);
                }

                let ul_greeks_cfg = self.active_ul_greeks_config();
                let target_kernel_id = if ul_greeks_cfg.is_some() {
                    actuarial_math::gpu::KernelId::UlStandardGreeks
                } else {
                    actuarial_math::gpu::KernelId::UlStandard
                };
                let target_fp =
                    actuarial_math::gpu::KernelRegistry::get(target_kernel_id).schema_fingerprint;

                let (table_set_id, table_set) = match self.get_or_build_gpu_table_set_for_kernel(
                    &cell_representatives,
                    &cell_bounds,
                    inner_loop_configs,
                    basis_name,
                    target_kernel_id,
                    Some((collector, block_id, alm_month)),
                ) {
                    Ok(pair) => pair,
                    Err(reason) => {
                        collector.record(crate::diagnostics::Diagnostic {
                            severity: crate::diagnostics::Severity::Warning,
                            category: crate::diagnostics::DiagnosticCategory::AssumptionsMissing,
                            context: crate::diagnostics::DiagnosticContext::alm(
                                block_id, alm_month,
                            ),
                            message: format!(
                                "routing UL block '{block_id}' basis '{basis_name}' to FullEngine: {reason}"
                            ),
                        });
                        return StochasticDispatchOutcome::refused_r(
                            KernelRefusalReason::MissingTableLookup,
                        );
                    }
                };
                let multi_cell = !table_set.assumption_cells.is_empty();

                // Snapshots (same mapping as the GPU AL path's GpuPolicyInput build,
                // carrying all 6 kernel mechanics).
                let snapshots: Vec<PolicySnapshot> = basis_eligible
                    .iter()
                    .map(|entry| {
                        let product = self
                            .products
                            .get(&entry.product_key)
                            .and_then(|p| p.as_universal_life());
                        let cell_index = if !multi_cell {
                            0
                        } else {
                            cell_index_by_key[entry.product_key.as_str()]
                        };
                        let spread_annual = reserve_ctx
                            .credited_rate_strategies
                            .and_then(|strats| {
                                strats
                                    .get(&entry.product_id)
                                    .or_else(|| strats.get(block_id))
                            })
                            .map(|s| s.crediting_spread_annual())
                            .unwrap_or(0.0);
                        let recipe_mode =
                            recipe_premium_mode_for_entry(entry, inner_loop_configs, basis_name);
                        let (modal_premium, premium_interval_months) = resolve_gpu_premium_schedule(
                            entry,
                            product.map(|p| p.premium_mode).unwrap_or(12),
                            recipe_mode,
                        );
                        let loan_util =
                            loan_utilization_rate_for_entry(entry, inner_loop_configs, basis_name);
                        build_policy_snapshot(
                            entry,
                            product,
                            modal_premium,
                            premium_interval_months,
                            cell_index,
                            spread_annual / 12.0,
                            loan_util,
                        )
                    })
                    .collect();

                let batch_id = match (multi_subgroup, subgroup_key, multi_basis) {
                    (true, Some(pkey), _) => {
                        format!("{block_id}_m{alm_month}_{pkey}_{basis_name}_stoch")
                    }
                    (_, _, true) => format!("{block_id}_m{alm_month}_{basis_name}_stoch"),
                    _ => format!("{block_id}_m{alm_month}_stoch"),
                };
                batches.push(ReserveBatch {
                    protocol_version: super::reserve_dispatch::RESERVE_BATCH_PROTOCOL_VERSION,
                    kernel_id: target_kernel_id,
                    schema_fingerprint: target_fp,
                    batch_id: batch_id.clone(),
                    block_id: block_id.to_string(),
                    alm_month,
                    policies: snapshots,
                    requires_stochastic: true,
                    num_scenarios: stochastic.num_scenarios,
                    asset_context: Some(asset_context),
                    params,
                    mortality_table: Vec::new(),
                    aux: actuarial_math::gpu::AuxTableSet::default(),
                    assumption_cells: Vec::new(),
                    table_set_id: Some(table_set_id),
                    resolved_tables: Some(table_set),
                    ul_greeks: ul_greeks_cfg.cloned(),
                });
                batch_meta.insert(
                    batch_id,
                    (
                        basis_name.as_str(),
                        basis_eligible,
                        target_valuation,
                        target_kernel_id,
                        target_fp,
                    ),
                );
            }
        }

        if batches.is_empty() {
            return outcome;
        }

        let results = dispatcher.dispatch(batches);
        if results.len() != batch_meta.len() {
            collector.record(crate::diagnostics::Diagnostic {
                severity: crate::diagnostics::Severity::Warning,
                category: crate::diagnostics::DiagnosticCategory::KernelFallback,
                context: crate::diagnostics::DiagnosticContext::alm(block_id, alm_month),
                message: format!(
                    "reserve dispatch ({}) returned {} result(s) for {} basis batch(es); \
                     falling back to in-process stochastic path",
                    dispatcher.name(),
                    results.len(),
                    batch_meta.len(),
                ),
            });
            return StochasticDispatchOutcome::refused(GpuRoutingRefusal::IncompleteDispatch);
        }

        // Match each returned BatchResult by `batch_id` (not position: HybridDispatcher
        // returns local batches before remote ones) and commit all-or-nothing so a
        // partial failure never splits a block's CTE across kernel and FullEngine.
        let mut per_policy_reserves: HashMap<&str, HashMap<String, f64>> = HashMap::new();
        let mut staged_carry_seeds: Vec<super::va_inner_loop::VaCarrySeed> = Vec::new();
        let mut staged_provenance: Vec<(
            String,
            actuarial_math::gpvad::AggregateReserveProvenance,
        )> = Vec::new();
        let mut staged_ul_greeks: HashMap<String, super::UlBlockGreeks> = HashMap::new();
        let mut staged_ul_greeks_diags: Vec<crate::diagnostics::Diagnostic> = Vec::new();
        let mut staged_routing: std::collections::BTreeMap<
            String,
            actuarial_math::common::GpuRoutingBucket,
        > = std::collections::BTreeMap::new();
        for result in results {
            let Some((
                basis_name,
                basis_eligible,
                target_valuation,
                expected_kernel_id,
                expected_fp,
            )) = batch_meta.remove(&result.batch_id)
            else {
                collector.record(crate::diagnostics::Diagnostic {
                    severity: crate::diagnostics::Severity::Warning,
                    category: crate::diagnostics::DiagnosticCategory::KernelFallback,
                    context: crate::diagnostics::DiagnosticContext::alm(block_id, alm_month),
                    message: format!(
                        "reserve dispatch ({}) returned unknown batch_id '{}'; \
                         falling back to in-process stochastic path",
                        dispatcher.name(),
                        result.batch_id
                    ),
                });
                return StochasticDispatchOutcome::refused(GpuRoutingRefusal::IncompleteDispatch);
            };
            let basis_name = &basis_name;
            let Some(reserves) = result.policy_reserves.get("stochastic") else {
                collector.record(crate::diagnostics::Diagnostic {
                    severity: crate::diagnostics::Severity::Warning,
                    category: crate::diagnostics::DiagnosticCategory::KernelFallback,
                    context: crate::diagnostics::DiagnosticContext::alm(block_id, alm_month),
                    message: format!(
                        "reserve dispatch ({}) batch '{}' returned no stochastic reserves \
                         (e.g. fixed-point overflow or worker rejection); falling back to \
                         in-process stochastic path",
                        dispatcher.name(),
                        result.batch_id
                    ),
                });
                continue;
            };
            let metadata_ok = result.protocol_version
                == super::reserve_dispatch::RESERVE_BATCH_PROTOCOL_VERSION
                && result.kernel_id == expected_kernel_id
                && result.schema_fingerprint == expected_fp
                && result.model_tier == actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel
                && actuarial_math::gpu::KernelRegistry::validate_wire_header(
                    result.kernel_id,
                    result.schema_fingerprint,
                )
                .is_ok();
            let Some((bucket, reserve_by_id)) = metadata_ok
                .then(|| {
                    classify_ul_batch_execution(
                        dispatcher.name(),
                        dispatcher.has_gpu(),
                        dispatcher.has_local_gpu(),
                        result.used_gpu,
                        result.gpu_execution,
                        cfg!(feature = "gpu"),
                    )
                    .and_then(|b| {
                        validate_ul_batch_reserves(reserves, &basis_eligible).map(|m| (b, m))
                    })
                })
                .flatten()
            else {
                record_alm_warning(
                    collector,
                    crate::diagnostics::DiagnosticCategory::KernelFallback,
                    block_id,
                    alm_month,
                    format!(
                        "reserve dispatch ({}) batch '{}' returned invalid GPU evidence, \
                         kernel/tier metadata, or incomplete policy/basis coverage \
                         (protocol_version={}, expected_kernel={}, kernel={}, expected_fp={:#x}, fp={:#x}, \
                          model_tier={:?}, used_gpu={}, gpu_execution={:?}); \
                         falling back to FullEngine",
                        dispatcher.name(),
                        result.batch_id,
                        result.protocol_version,
                        expected_kernel_id,
                        result.kernel_id,
                        expected_fp,
                        result.schema_fingerprint,
                        result.model_tier,
                        result.used_gpu,
                        result.gpu_execution
                    ),
                );
                return StochasticDispatchOutcome::refused(GpuRoutingRefusal::IncompleteDispatch);
            };
            if let Some(provenance) = result.provenance {
                staged_provenance.push((result.batch_id.clone(), provenance));
            }
            if let Some(ul_g) = result.ul_greeks {
                if ul_g.method == actuarial_math::ad::GreeksMethod::BumpAndRevalueFallback {
                    staged_ul_greeks_diags.push(crate::diagnostics::Diagnostic {
                        severity: crate::diagnostics::Severity::Warning,
                        category: crate::diagnostics::DiagnosticCategory::KernelFallback,
                        context: crate::diagnostics::DiagnosticContext::alm(block_id, alm_month),
                        message: format!(
                            "ul_ad_discontinuity_bump_fallback: block '{block_id}' basis \
                             '{basis_name}' recorded {} jump event(s) and fell back to \
                             central-FD bump-and-revalue",
                            ul_g.jump_events
                        ),
                    });
                }
                staged_ul_greeks
                    .entry((*basis_name).to_string())
                    .and_modify(|cur| cur.merge_subgroup(&ul_g))
                    .or_insert(ul_g);
            }
            if let Some(err) = result.ul_greeks_error {
                staged_ul_greeks_diags.push(crate::diagnostics::Diagnostic {
                    severity: crate::diagnostics::Severity::Error,
                    category: crate::diagnostics::DiagnosticCategory::ReserveCalculationFailed,
                    context: crate::diagnostics::DiagnosticContext::alm(block_id, alm_month)
                        .with_affected_policies(
                            basis_eligible.iter().map(|e| e.policy_id.as_str()),
                        ),
                    message: format!(
                        "UL Greeks refused/failed for block '{block_id}' basis '{basis_name}': {err}"
                    ),
                });
            }

            tracing::info!(
                block = block_id,
                month = alm_month,
                basis = *basis_name,
                policies = reserve_by_id.len(),
                dispatcher = dispatcher.name(),
                used_gpu = result.used_gpu,
                worker = %result.worker_id,
                elapsed_ms = result.elapsed.as_secs_f64() * 1000.0,
                "stochastic reserves dispatched",
            );
            if dispatcher.has_gpu() && !result.used_gpu {
                collector.record(crate::diagnostics::Diagnostic {
                    severity: crate::diagnostics::Severity::Warning,
                    category: crate::diagnostics::DiagnosticCategory::KernelFallback,
                    context: crate::diagnostics::DiagnosticContext::alm(block_id, alm_month),
                    message: format!(
                        "stochastic dispatch ({}) requested GPU for block '{block_id}' \
                         basis '{basis_name}', but executed on CPU fallback \
                         (used_gpu = false; ul_gpu_fallback_to_cpu)",
                        dispatcher.name()
                    ),
                });
            }
            insert_routing_bucket(&mut staged_routing, (*basis_name).to_string(), bucket);

            let monthly_rate = valuation_monthly_rate(&target_valuation.assumptions, None);
            for entry in basis_eligible {
                let Some(&raw_reserve) = reserve_by_id.get(entry.policy_id.as_str()) else {
                    continue;
                };
                // Mirror the in-process path's calendar adjustment. `entry.state.inforce`
                // already rode on `PolicySnapshot.inforce` -> `GpuPolicyInput.weight` inside
                // the dispatched aggregate GPVAD projection and AV pro-rata allocation, so
                // do NOT multiply by `entry.state.inforce` a second time here.
                let fractional_months = if alm_month == 0 {
                    0.0
                } else {
                    let snap_idx = next_monthiversary_index(entry.issue_date, valuation_date);
                    fractional_month_offset(entry.issue_date, snap_idx, valuation_date)
                };
                let scaled =
                    adjust_reserve_to_valuation_date(raw_reserve, monthly_rate, fractional_months);
                per_policy_reserves
                    .entry(entry.policy_id.as_str())
                    .or_default()
                    .insert((*basis_name).to_string(), scaled);
                if let Some(&policy_idx) = eligible_idx.get(entry.policy_id.as_str())
                    && let Some(basis_idx) =
                        inner_loop_configs.get(&entry.product_key).and_then(|cfg| {
                            cfg.valuations
                                .iter()
                                .position(|v| v.basis_name == *basis_name)
                        })
                {
                    let inforce = entry.state.inforce;
                    let (per_unit_reserve, per_unit_adjusted) = if inforce > 0.0 {
                        (raw_reserve / inforce, scaled / inforce)
                    } else {
                        (0.0, 0.0)
                    };
                    staged_carry_seeds.push(super::va_inner_loop::VaCarrySeed {
                        policy_idx,
                        basis_idx,
                        basis_name: (*basis_name).to_string(),
                        per_unit_reserve,
                        per_unit_adjusted,
                        fractional_months,
                        monthly_rate,
                    });
                }
            }
        }

        let all_complete = eligible.iter().all(|entry| {
            let expected_bases = inner_loop_configs
                .get(&entry.product_key)
                .map(|c| c.valuations.len())
                .unwrap_or(0);
            per_policy_reserves
                .get(entry.policy_id.as_str())
                .is_some_and(|m| m.len() == expected_bases && expected_bases > 0)
        });
        if !batch_meta.is_empty() || !all_complete {
            collector.record(crate::diagnostics::Diagnostic {
                severity: crate::diagnostics::Severity::Warning,
                category: crate::diagnostics::DiagnosticCategory::KernelFallback,
                context: crate::diagnostics::DiagnosticContext::alm(block_id, alm_month),
                message: format!(
                    "reserve dispatch ({}) returned incomplete policy/basis coverage for block '{}'; \
                     falling back entire block to FullEngine to preserve block-level CTE",
                    dispatcher.name(),
                    block_id
                ),
            });
            return StochasticDispatchOutcome::refused(GpuRoutingRefusal::IncompleteDispatch);
        }

        let scenario_id = self.current_outer_scenario_index() as usize;
        for entry in &eligible {
            if let Some(mut policy_reserves) = per_policy_reserves.remove(entry.policy_id.as_str())
            {
                if !self.derived_reserves.is_empty() {
                    let pre_keys: HashSet<String> = policy_reserves.keys().cloned().collect();
                    self.apply_per_policy_derived(&mut policy_reserves, &entry.state);
                    let pol_idx = eligible_idx.get(entry.policy_id.as_str()).copied();
                    for (derived_idx, dr) in self.derived_reserves.iter().enumerate() {
                        if !pre_keys.contains(&dr.name)
                            && let Some(&amount) = policy_reserves.get(&dr.name)
                        {
                            match self.reconciliation_mode {
                                actuarial_math::common::ReconciliationMode::FullAudit => {
                                    outcome.derived_observations.push(
                                        actuarial_math::common::ProducedReserveObservation {
                                            scenario_id,
                                            block_id: block_id.to_string(),
                                            month: alm_month,
                                            policy_id: entry.policy_id.clone(),
                                            basis: dr.name.clone(),
                                            produced_kind:
                                                actuarial_math::common::ProducedReserveKind::Derived,
                                            amount,
                                            source_month: Some(alm_month),
                                            source_date: Some(valuation_date),
                                            method: String::new(),
                                            edition: String::new(),
                                            execution_path: "derived".to_string(),
                                        },
                                    );
                                }
                                actuarial_math::common::ReconciliationMode::InlineInvariants => {
                                    if let Some(policy_idx) = pol_idx {
                                        outcome.derived_compact_observations.push(
                                            CompactReserveObs {
                                                policy_idx,
                                                basis: ObsBasis::Derived(derived_idx),
                                                kind: actuarial_math::common::ProducedReserveKind::Derived,
                                                amount,
                                                source_month: Some(alm_month),
                                                source_date: Some(valuation_date),
                                                execution_path: "derived",
                                            },
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                for (k, v) in policy_reserves {
                    if let Some(slot) = total_reserves.get_mut(k.as_str()) {
                        *slot += v;
                    } else {
                        total_reserves.insert(k, v);
                    }
                }
                outcome.dispatched_ids.insert(entry.policy_id.clone());
            }
        }
        if !staged_provenance.is_empty() {
            self.record_provenance_entries(staged_provenance, collector, block_id, alm_month);
        }
        if !staged_ul_greeks.is_empty() {
            self.record_ul_block_greeks(block_id, alm_month, staged_ul_greeks);
        }
        for diag in staged_ul_greeks_diags {
            collector.record(diag);
        }
        outcome.gpu_bases = basis_names.into_iter().collect();
        outcome.carry_seeds = staged_carry_seeds;
        outcome.routing = FamilyRouting::Executed(staged_routing);

        outcome
    }

    /// Compute or refuse UL Greeks for a fixed-UL block whose reported reserve
    /// ran on `ReserveModelTier::FullEngine`, honoring `ul_greeks.full_engine_policy`
    /// (`spec/ad-chunking-and-ul-greeks` REQ-010, REQ-205).
    #[expect(clippy::too_many_arguments)]
    fn compute_ul_block_greeks_full_engine_fallback<'a>(
        &self,
        policies: &[PolicyStateEntry],
        alm_month: u32,
        valuation_date: NaiveDate,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        stochastic_scenarios: &HashMap<
            String,
            Arc<Vec<actuarial_math::scenario::generator::GeneratedScenario>>,
        >,
        skip_ul_ids: &HashSet<String>,
        parallel: bool,
        block_id: &str,
        reserve_ctx: &ReserveComputeContext<'_>,
        block_group_sert: &HashMap<
            String,
            HashMap<
                flexible_engine::Vm20ReservingCategory,
                flexible_engine::GroupExclusionDecision,
            >,
        >,
        block_stochastic: &HashMap<(String, String), f64>,
        collector: &DiagnosticCollector,
    ) {
        use actuarial_math::ad::{FullEngineGreeksPolicy, GreeksMethod};
        use actuarial_math::gpu::UlSensitivity;
        use actuarial_math::gpvad::{AccumulationMode, ReserveModelTier};

        let Some(ug_cfg) = self.active_ul_greeks_config() else {
            return;
        };

        // Only act on blocks with at least one fixed-UL stochastic policy in
        // `block_stochastic` (IUL is explicitly deferred by spec).
        let fixed_ul_policy_ids: Vec<&str> = policies
            .iter()
            .filter(|e| {
                !skip_ul_ids.contains(&e.policy_id)
                    && block_stochastic.keys().any(|(pid, _)| pid == &e.policy_id)
                    && self
                        .products
                        .get(&e.product_key)
                        .and_then(|p| p.as_universal_life())
                        .is_some_and(|ul| ul.indexed_crediting.is_none())
            })
            .map(|e| e.policy_id.as_str())
            .collect();
        if fixed_ul_policy_ids.is_empty() {
            return;
        }

        let record_err = |message: String| {
            collector.record(crate::diagnostics::Diagnostic {
                severity: crate::diagnostics::Severity::Error,
                category: crate::diagnostics::DiagnosticCategory::ReserveCalculationFailed,
                context: crate::diagnostics::DiagnosticContext::alm(block_id, alm_month)
                    .with_affected_policies(fixed_ul_policy_ids.iter().copied()),
                message,
            });
        };

        match ug_cfg.full_engine_policy {
            FullEngineGreeksPolicy::Refuse => record_err(format!(
                "UL Greeks refused for FullEngine-reserved block '{block_id}': \
                 reserve ran on FullEngine while ul_greeks.full_engine_policy is 'refuse'; \
                 configure 'bump_full_engine' or explicit 'simplified_kernel_proxy'"
            )),
            FullEngineGreeksPolicy::SimplifiedKernelProxy => {
                collector.record(crate::diagnostics::Diagnostic {
                    severity: crate::diagnostics::Severity::Warning,
                    category: crate::diagnostics::DiagnosticCategory::KernelFallback,
                    context: crate::diagnostics::DiagnosticContext::alm(block_id, alm_month),
                    message: format!(
                        "greeks_simplified_kernel_proxy_for_full_engine: computing UL Greeks for \
                         FullEngine-reserved block '{block_id}' using SimplifiedKernel CPU AD proxy"
                    ),
                });
                let proxy_dispatcher = super::reserve_dispatch::LocalDispatcher::default();
                let mut discard_reserves: HashMap<String, f64> = HashMap::new();
                let proxy_outcome = self.dispatch_stochastic_reserves(
                    &proxy_dispatcher,
                    policies,
                    alm_month,
                    valuation_date,
                    inner_loop_configs,
                    block_id,
                    collector,
                    reserve_ctx,
                    &mut discard_reserves,
                );
                if proxy_outcome.dispatched_ids.is_empty() {
                    record_err(format!(
                        "UL Greeks SimplifiedKernelProxy failed for FullEngine-reserved block \
                         '{block_id}': policies are not eligible for KernelId::UlStandardGreeks"
                    ));
                    return;
                }
                if let Ok(mut guard) = self.scenario_state().ul_block_greeks.lock()
                    && let Some(by_basis) = guard.get_mut(&(block_id.to_string(), alm_month))
                {
                    for g in by_basis.values_mut() {
                        g.reserve_model_tier = ReserveModelTier::FullEngine;
                        g.greeks_model_tier = ReserveModelTier::SimplifiedKernel;
                    }
                }
            }
            FullEngineGreeksPolicy::BumpFullEngine => {
                let plan = match ug_cfg.chunk_plan() {
                    Ok(p) => p,
                    Err(e) => {
                        record_err(format!(
                            "UL Greeks FullEngine bump config invalid for '{block_id}': {e}"
                        ));
                        return;
                    }
                };
                let requested: Vec<UlSensitivity> = plan
                    .chunks()
                    .iter()
                    .flat_map(|c| c.lane_keys().map(|(_, k)| k))
                    .chain(plan.host_only().iter().copied())
                    .collect();
                let mut base_by_basis: HashMap<String, f64> = HashMap::new();
                for ((_, basis), &val) in block_stochastic {
                    *base_by_basis.entry(basis.clone()).or_insert(0.0) += val;
                }
                if base_by_basis.is_empty() {
                    return;
                }
                let starting_assets_explicit =
                    extract_roll_forward_portfolio(reserve_ctx.asset_portfolio).total_value();
                let base_earned_annual = block_earned_annual(reserve_ctx);
                let mut sens_by_basis: HashMap<
                    String,
                    std::collections::BTreeMap<UlSensitivity, f64>,
                > = base_by_basis
                    .keys()
                    .map(|b| (b.clone(), std::collections::BTreeMap::new()))
                    .collect();
                for sens in requested {
                    let h = ug_cfg.bump_step.max(1e-5);
                    if matches!(sens, UlSensitivity::CoiScale | UlSensitivity::ExpenseScale) {
                        record_err(format!(
                            "UL Greeks FullEngine bump does not support '{}' on '{block_id}'",
                            sens.to_key_string()
                        ));
                        return;
                    }
                    if let UlSensitivity::KeyRateTenor(t) = sens {
                        for (pkey, scens) in stochastic_scenarios {
                            if let Some(m0) = scens.first().and_then(|s| s.months.first())
                                && let Err(e) =
                                    actuarial_math::gpu::validate_key_rate_tenor_on_curve(
                                        &m0.yield_curve,
                                        t,
                                    )
                            {
                                record_err(format!(
                                    "UL Greeks FullEngine bump refused on '{block_id}' product '{pkey}': {e}"
                                ));
                                return;
                            }
                        }
                    }
                    let eval_full_bump = |dh: f64| -> HashMap<String, f64> {
                        use actuarial_math::decrement::LapseAdjustment;
                        use actuarial_math::mortality::UnderwritingAdjustments;
                        let bumped_scens: HashMap<String, ScenarioSet> = stochastic_scenarios
                            .iter()
                            .map(|(k, scens)| {
                                if !matches!(
                                    sens,
                                    UlSensitivity::FullAlRho | UlSensitivity::KeyRateTenor(_)
                                ) {
                                    return (k.clone(), Arc::clone(scens));
                                }
                                let shifted: Vec<_> = scens
                                    .iter()
                                    .map(|s| {
                                        let mut ns = s.clone();
                                        for m in &mut ns.months {
                                            match sens {
                                                UlSensitivity::FullAlRho => {
                                                    m.risk_free_rate += dh;
                                                    m.yield_curve.iter_mut().for_each(|(_, r)| *r += dh);
                                                }
                                                UlSensitivity::KeyRateTenor(t) => {
                                                    m.risk_free_rate += dh * actuarial_math::gpu::al_rate_paths::risk_free_key_rate_tent_weight(&m.yield_curve, t);
                                                    for (tn, r) in &mut m.yield_curve {
                                                        if *tn == t { *r += dh; }
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                        ns
                                    })
                                    .collect();
                                (k.clone(), Arc::new(shifted))
                            })
                            .collect();
                        let bumped_earned = base_earned_annual
                            + if matches!(sens, UlSensitivity::FullAlRho) {
                                dh
                            } else {
                                0.0
                            };
                        let (mut bumped_uw, mut uw_map) = (Vec::new(), HashMap::new());
                        let (mut bumped_lapses, mut lapse_map) = (Vec::new(), HashMap::new());
                        for (pkey, cfg) in inner_loop_configs {
                            for (vi, v) in cfg.valuations.iter().enumerate() {
                                if matches!(sens, UlSensitivity::Mortality) {
                                    let mut uw = v
                                        .assumptions
                                        .underwriting
                                        .cloned()
                                        .unwrap_or_else(UnderwritingAdjustments::standard);
                                    uw.substandard_multiple *= 1.0 + dh;
                                    uw_map.insert((pkey.as_str(), vi), bumped_uw.len());
                                    bumped_uw.push(uw);
                                } else if matches!(sens, UlSensitivity::Lapse)
                                    && let Some(lt) = v.assumptions.lapse
                                {
                                    let mut cl = lt.clone();
                                    cl.adjustments.push(LapseAdjustment::multiplicative(
                                        "ul_greeks_bump".into(),
                                        1.0 + dh,
                                    ));
                                    lapse_map.insert((pkey.as_str(), vi), bumped_lapses.len());
                                    bumped_lapses.push(cl);
                                }
                            }
                        }
                        let bumped_cfgs: HashMap<String, InnerLoopConfig<'_>> = inner_loop_configs
                            .iter()
                            .map(|(pkey, cfg)| {
                                let valuations = cfg
                                    .valuations
                                    .iter()
                                    .enumerate()
                                    .map(|(vi, v)| {
                                        let mut a = v.assumptions.clone();
                                        match sens {
                                            UlSensitivity::FullAlRho
                                            | UlSensitivity::DiscountOnlyRho => {
                                                a.discount_rate += dh
                                            }
                                            UlSensitivity::CreditingSpread => {
                                                a.crediting_spread_shift_annual += dh;
                                            }
                                            UlSensitivity::Mortality => {
                                                a.underwriting = uw_map
                                                    .get(&(pkey.as_str(), vi))
                                                    .map(|&i| &bumped_uw[i])
                                            }
                                            UlSensitivity::Lapse => {
                                                if let Some(&i) =
                                                    lapse_map.get(&(pkey.as_str(), vi))
                                                {
                                                    a.lapse = Some(&bumped_lapses[i]);
                                                }
                                            }
                                            _ => {}
                                        }
                                        scenario_valuation_for(a, v)
                                    })
                                    .collect();
                                (
                                    pkey.clone(),
                                    InnerLoopConfig {
                                        frequency: cfg.frequency.clone(),
                                        valuations,
                                        stochastic: cfg.stochastic.clone(),
                                    },
                                )
                            })
                            .collect();
                        let res = self.stochastic_block_reserves_with_sert(
                            &StochasticBlockInputs {
                                policies,
                                inner_loop_configs: &bumped_cfgs,
                                stochastic_scenarios: &bumped_scens,
                                alm_month,
                                valuation_date,
                                dispatched_ids: skip_ul_ids,
                                parallel,
                                block_id,
                                collector,
                                starting_assets_explicit,
                                block_earned_annual: bumped_earned,
                                economic_scenario: reserve_ctx.economic_scenario,
                            },
                            Some(block_group_sert),
                        );
                        let mut by_basis: HashMap<String, f64> = HashMap::new();
                        for ((_, basis), val) in res {
                            *by_basis.entry(basis).or_insert(0.0) += val;
                        }
                        by_basis
                    };
                    let (up, dn) = (eval_full_bump(h), eval_full_bump(-h));
                    for (basis, s_map) in &mut sens_by_basis {
                        let d = (up.get(basis).copied().unwrap_or(f64::NAN)
                            - dn.get(basis).copied().unwrap_or(f64::NAN))
                            / (2.0 * h);
                        if !d.is_finite() {
                            record_err(format!(
                                "non-finite UL FullEngine bump for '{}' on '{block_id}'/{basis}",
                                sens.to_key_string()
                            ));
                            return;
                        }
                        s_map.insert(sens, d);
                    }
                }
                let mut staged = HashMap::with_capacity(sens_by_basis.len());
                for (basis, sensitivities) in sens_by_basis {
                    let block_reserve = base_by_basis[&basis];
                    staged.insert(
                        basis,
                        super::UlBlockGreeks {
                            block_reserve,
                            scenario_reserves: Vec::new(),
                            sensitivities,
                            jump_events: 0,
                            binding_tie_scenarios: 0,
                            cte_boundary_tie: false,
                            chunk_count: 0,
                            reserve_model_tier: ReserveModelTier::FullEngine,
                            greeks_model_tier: ReserveModelTier::FullEngine,
                            method: GreeksMethod::FullEngineBump,
                            accumulation_mode: AccumulationMode::ExactCpuF64,
                        },
                    );
                }
                self.record_ul_block_greeks(block_id, alm_month, staged);
            }
        }
    }

    /// One policy's **standalone** stochastic CTE — the per-policy statistic
    /// the block reserve used to be the sum of (aggregate-gpvad-reserve D-5).
    /// Not the reserve since PR-4: the block reserves through
    /// [`Self::stochastic_block_reserves`], which aggregates per scenario
    /// first. Kept as a diagnostic and as the natural basis for a
    /// tail-contribution allocation.
    #[expect(clippy::too_many_arguments)]
    pub fn policy_standalone_cte(
        &self,
        entry: &PolicyStateEntry,
        product: &UniversalLifeProduct,
        valuation: &InnerLoopValuation,
        stochastic: &flexible_engine::StochasticInnerConfig,
        premium_per_payment: f64,
        payment_interval: u32,
        scenarios: &[actuarial_math::scenario::generator::GeneratedScenario],
    ) -> Option<f64> {
        let per_scenario = self.compute_stochastic_scenario_reserves(
            entry,
            product,
            valuation,
            premium_per_payment,
            payment_interval,
            scenarios,
        )?;
        let reserves: Vec<f64> = per_scenario.into_iter().flatten().collect();
        if reserves.is_empty() {
            return None;
        }
        Some(aggregate_cte(&reserves, stochastic.cte_level).cte)
    }

    /// One policy's reserve under **each** scenario of a pre-generated set,
    /// in scenario order (`None` where that scenario's projection failed);
    /// `None` when nothing projected. The scenario set depends only on
    /// `(seed, alm_month, factor state)` — identical for every policy — so it
    /// is generated ONCE per product key per firing by
    /// [`build_stochastic_scenario_sets`] and shared across the policy loop.
    /// The shared seed is what makes the per-scenario block aggregate
    /// meaningful (REQ-403; see [`Self::stochastic_block_reserves`]).
    pub(super) fn compute_stochastic_scenario_reserves(
        &self,
        entry: &PolicyStateEntry,
        product: &UniversalLifeProduct,
        valuation: &InnerLoopValuation,
        premium_per_payment: f64,
        payment_interval: u32,
        scenarios: &[actuarial_math::scenario::generator::GeneratedScenario],
    ) -> Option<Vec<Option<f64>>> {
        // Stream directly to `Option<f64>` per scenario so we never retain a
        // `Vec<Option<InnerLoopResult>>` (hundreds of KB per policy × basis).
        let inner_engine = self.inner_loop_engine();
        let vul_blend = VulBlend::for_policy(entry, product);
        let mut any = false;
        let reserves: Vec<Option<f64>> = scenarios
            .iter()
            .map(|scenario| {
                let assumptions = scenario_assumptions_with(
                    product,
                    valuation,
                    actuarial_math::scenario::ScenarioView::Base(scenario),
                    vul_blend.as_ref(),
                );
                let scenario_valuation = scenario_valuation_for(assumptions, valuation);
                let inner_result = inner_engine
                    .project_inner_loop_with_face_amount_recipe_aware(
                        &entry.state,
                        product,
                        &scenario_valuation,
                        premium_per_payment,
                        payment_interval,
                        entry.overrides.face_amount,
                        self.at_issue_solve_injection(
                            &inner_engine,
                            &entry.product_key,
                            product,
                            &scenario_valuation,
                            premium_per_payment,
                            payment_interval,
                            entry.overrides.face_amount,
                            entry.state.issue_year,
                            true,
                        )
                        .as_deref(),
                    )
                    .ok()?;
                any = true;
                // Recipe-dispatch bases (breakdown == Some) carry the recipe-
                // computed per-scenario reserve in `inner_result.reserve`, mirroring
                // the non-stochastic path. Legacy/PV/closure bases (breakdown ==
                // None) evaluate the basis `reserve_fn` over the accumulator.
                Some(if inner_result.breakdown.is_some() {
                    inner_result.reserve
                } else {
                    let raw = (valuation.reserve_fn)(&inner_result.accumulator);
                    if valuation.floor_at_zero {
                        raw.max(0.0)
                    } else {
                        raw
                    }
                })
            })
            .collect();
        any.then_some(reserves)
    }

    /// One policy projected under **each** scenario of a pre-generated set,
    /// in scenario order (`None` where that projection failed). `emit`
    /// requests the net cash flow vector on each result (recipe-path-gpvad
    /// REQ-105); the reserve semantics are otherwise those of
    /// [`Self::compute_stochastic_scenario_reserves`].
    #[expect(clippy::too_many_arguments)]
    pub(super) fn project_policy_under_scenarios(
        &self,
        entry: &PolicyStateEntry,
        product: &UniversalLifeProduct,
        valuation: &InnerLoopValuation,
        premium_per_payment: f64,
        payment_interval: u32,
        scenarios: &[actuarial_math::scenario::generator::GeneratedScenario],
        emit: bool,
    ) -> Vec<Option<flexible_engine::InnerLoopResult>> {
        // T-5b.1: trace-free engine for inner-loop calls — one clone per
        // policy × basis, not per scenario.
        let inner_engine = self.inner_loop_engine();
        let vul_blend = VulBlend::for_policy(entry, product);
        scenarios
            .iter()
            .map(|scenario| {
                let mut assumptions = scenario_assumptions_with(
                    product,
                    valuation,
                    actuarial_math::scenario::ScenarioView::Base(scenario),
                    vul_blend.as_ref(),
                );
                if emit {
                    assumptions.emit_net_cash_flows = true;
                }
                let scenario_valuation = scenario_valuation_for(assumptions, valuation);
                inner_engine
                    .project_inner_loop_with_face_amount_recipe_aware(
                        &entry.state,
                        product,
                        &scenario_valuation,
                        premium_per_payment,
                        payment_interval,
                        entry.overrides.face_amount,
                        self.at_issue_solve_injection(
                            &inner_engine,
                            &entry.product_key,
                            product,
                            &scenario_valuation,
                            premium_per_payment,
                            payment_interval,
                            entry.overrides.face_amount,
                            entry.state.issue_year,
                            true,
                        )
                        .as_deref(),
                    )
                    .ok()
            })
            .collect()
    }
}

/// Extract a [`RollForwardPortfolio`] from the current ALM asset portfolio state.
///
/// Computes weighted-average coupon and maturity from individual holdings.
/// recipe-path-gpvad PR-2/3: when the block pass reserved `(policy, basis)`,
/// write its allocated share — and, under `max_of`, the `{basis}_npr/_dr/_sr`
/// sub-bases the per-policy walk would have emitted — into the policy's
/// reserves and report `true` so the walk skips the basis.
fn divert_block_reserve_idx(
    block_stochastic_idx: &HashMap<&str, HashMap<&str, f64>>,
    policy_id: &str,
    basis: &str,
    policy_reserves: &mut HashMap<String, f64>,
) -> Option<f64> {
    let by_basis = block_stochastic_idx.get(policy_id)?;
    let &allocated = by_basis.get(basis)?;
    if let Some(slot) = policy_reserves.get_mut(basis) {
        *slot += allocated;
    } else {
        policy_reserves.insert(basis.to_string(), allocated);
    }
    for suffix in ["npr", "dr", "sr"] {
        let sub = format!("{basis}_{suffix}");
        if let Some(&v) = by_basis.get(sub.as_str()) {
            *policy_reserves.entry(sub).or_insert(0.0) += v;
        }
    }
    Some(allocated)
}

/// recipe-path-gpvad D-3: the block asset model's annualised earned rate at
/// the firing (the last recorded month), or the outer economy's risk-free
/// rate plus credit spread before any month has been recorded.
fn block_earned_annual(reserve_ctx: &ReserveComputeContext<'_>) -> f64 {
    reserve_ctx
        .earned_rate_history
        .last()
        .copied()
        .unwrap_or(reserve_ctx.econ.risk_free_rate + reserve_ctx.econ.credit_spread)
}

pub fn extract_roll_forward_portfolio(
    portfolio: &AssetPortfolio,
) -> actuarial_math::gpu::RollForwardPortfolio {
    let bond_par: f64 = portfolio.bonds.iter().map(|b| b.par_value).sum();
    let mbs_bal: f64 = portfolio.mbs.iter().map(|m| m.current_balance).sum();
    let total_par = bond_par + mbs_bal;

    let wac = if total_par > 1e-10 {
        let bond_income: f64 = portfolio
            .bonds
            .iter()
            .map(|b| b.par_value * b.coupon_rate)
            .sum();
        let mbs_income: f64 = portfolio
            .mbs
            .iter()
            .map(|m| m.current_balance * m.coupon_rate)
            .sum();
        (bond_income + mbs_income) / total_par
    } else {
        0.04 // Default 4% when no holdings
    };

    let wam = if total_par > 1e-10 {
        let bond_wam: f64 = portfolio
            .bonds
            .iter()
            .map(|b| b.par_value * b.remaining_months as f64)
            .sum();
        let mbs_wam: f64 = portfolio
            .mbs
            .iter()
            .map(|m| m.current_balance * m.remaining_months as f64)
            .sum();
        (bond_wam + mbs_wam) / total_par
    } else {
        84.0 // Default 7 years
    };

    let mbs_fraction = if total_par > 1e-10 {
        mbs_bal / total_par
    } else {
        0.0
    };

    // Estimate credit spread from portfolio (simplified: use average rating spread)
    // In practice this would come from the GradedCreditSpreads table
    let credit_spread = 0.01; // Default 100bps

    actuarial_math::gpu::RollForwardPortfolio {
        total_par,
        weighted_avg_coupon: wac,
        weighted_avg_maturity: wam,
        cash: portfolio.cash,
        mbs_fraction,
        credit_spread,
        cash_target_fraction: 0.03, // 3% default
    }
}

/// Resolve the requested valuation basis from `cfg.valuations` by name.
fn valuation_for_basis<'a>(
    cfg: &'a InnerLoopConfig<'a>,
    basis_name: &str,
) -> Option<&'a InnerLoopValuation<'a>> {
    cfg.valuations.iter().find(|v| v.basis_name == basis_name)
}

/// Compare batch-wide stochastic parameters between two product configurations
/// sharing a block and valuation basis. Returns `Some(reason)` on any mismatch
/// so mixed-parameter blocks route to `FullEngine` instead of silently
/// inheriting `basis_eligible[0]`'s parameters (A10).
pub(super) fn stochastic_batch_params_mismatch(
    a_stoch: &flexible_engine::inner_loop::StochasticInnerConfig,
    a_val: &InnerLoopValuation<'_>,
    b_stoch: &flexible_engine::inner_loop::StochasticInnerConfig,
    b_val: &InnerLoopValuation<'_>,
    check_credited_rate: bool,
) -> Option<&'static str> {
    if a_stoch.num_scenarios != b_stoch.num_scenarios
        || a_stoch.scenario_template.num_scenarios != b_stoch.scenario_template.num_scenarios
    {
        return Some("mismatched num_scenarios across products in block");
    }
    if a_stoch.scenario_template.projection_months != b_stoch.scenario_template.projection_months {
        return Some("mismatched projection_months across products in block");
    }
    if a_stoch.seed != b_stoch.seed {
        return Some("mismatched stochastic seed across products in block");
    }
    if (a_stoch.cte_level - b_stoch.cte_level).abs() > 1e-12 {
        return Some("mismatched cte_level across products in block");
    }
    if a_val.floor_at_zero != b_val.floor_at_zero {
        return Some("mismatched floor_at_zero across products in block");
    }
    if (a_val.assumptions.discount_rate - b_val.assumptions.discount_rate).abs() > 1e-12 {
        return Some("mismatched discount_rate across products in block");
    }
    if check_credited_rate
        && (a_val.assumptions.credited_rate_monthly - b_val.assumptions.credited_rate_monthly).abs()
            > 1e-12
    {
        return Some("mismatched credited_rate_monthly across products in block");
    }
    if serde_json::to_string(&a_stoch.scenario_template).ok()
        != serde_json::to_string(&b_stoch.scenario_template).ok()
    {
        return Some("mismatched scenario_template parameters across products in block");
    }
    None
}

/// Build a 1440-entry monthly mortality table (`ages 0..120`, `f32`) and its
/// F6 coverage metadata `(has_mortality_improvement, missing_ages_mask)` for one
/// UL GPU assumption cell.
///
/// Looks up `(issue_age, policy_year = attained_age - issue_age + 1)` for
/// attained ages at or above `issue_age` (preserving select-period mortality for
/// the cell's real `issue_age`), never fabricates a synthetic Makeham fallback,
/// and records every missing/non-finite attained age plus generational mortality
/// improvement for active-horizon validation before GPU dispatch.
fn build_gpu_mortality_table(
    valuation: &InnerLoopValuation<'_>,
    issue_age: u32,
) -> (Vec<f32>, bool, u128) {
    use actuarial_math::mortality::get_effective_mortality_rate;

    let mort = &valuation.assumptions.mortality;
    let uw = valuation.assumptions.underwriting;
    let has_improvement = mort.improvement.is_some();
    let mut table = vec![0.0_f32; 1440];
    let mut missing_mask = 0u128;

    for attained_age in 0..120u32 {
        let qx_opt = if attained_age >= issue_age {
            let policy_year = attained_age - issue_age + 1;
            get_effective_mortality_rate(mort, uw, issue_age, policy_year, None)
        } else {
            get_effective_mortality_rate(mort, uw, attained_age, 1, None)
        };
        match qx_opt {
            Some(annual_qx) if annual_qx.is_finite() => {
                let monthly_qx =
                    actuarial_math::policy_month::conventions::monthly_decrement(annual_qx) as f32;
                let base = (attained_age * 12) as usize;
                table[base..base + 12].fill(monthly_qx);
            }
            _ => {
                missing_mask |= 1u128 << attained_age;
            }
        }
    }

    (table, has_improvement, missing_mask)
}

/// Build a 720-entry monthly lapse table (`policy years 1..=60`, `f32`) and
/// missing-year bitmask for one UL GPU assumption cell.
///
/// Uses the cell's real `issue_age` (never hardcoded `50`) and records any
/// missing/non-finite policy year in the returned bitmask instead of silently
/// defaulting to `0.0`. Returns `(Vec::new(), 0)` when no lapse table is
/// configured (disabling lapses in the shader).
fn build_gpu_lapse_table(
    valuation: &InnerLoopValuation<'_>,
    issue_age: u32,
) -> (Vec<f32>, u64, u64) {
    use actuarial_math::decrement::LapseLookupParams;

    let Some(lapse) = valuation.assumptions.lapse else {
        return (Vec::new(), 0, 0);
    };

    let mut table = Vec::with_capacity(720);
    let mut missing_mask = 0u64;
    let mut held_flat_mask = 0u64;
    for policy_year in 1..=60u32 {
        let params = LapseLookupParams {
            issue_age,
            policy_year,
        };
        // Years past the table's end hold its last tabulated rate flat
        // (`LapseTable::holds_flat_at`). The table always spans 60 years, so
        // the warning waits until a valuation's horizon reaches a held year;
        // see `GpuCellValidationMeta::held_flat_lapse_year`.
        let monthly_lapse = match lapse.checked_base_rate_unannounced(&params) {
            Some(annual_lapse) if annual_lapse.is_finite() => {
                if lapse.holds_flat_at(policy_year) {
                    held_flat_mask |= 1u64 << (policy_year - 1);
                }
                actuarial_math::policy_month::conventions::monthly_decrement(annual_lapse) as f32
            }
            _ => {
                missing_mask |= 1u64 << (policy_year - 1);
                0.0_f32
            }
        };
        for _ in 0..12 {
            table.push(monthly_lapse);
        }
    }

    (table, missing_mask, held_flat_mask)
}

/// Returns `Some(reason)` when a `UniversalLifeProduct` uses product mechanics
/// not supported by the simplified GPU kernel. Delegates to the exhaustive
/// allow-list destructuring gate on [`UniversalLifeProduct::gpu_kernel_unsupported_reason`].
pub(crate) fn gpu_kernel_unsupported_reason(ul: &UniversalLifeProduct) -> Option<&'static str> {
    ul.gpu_kernel_unsupported_reason()
}

/// Recipe-level GPU kernel compatibility gate paired with [`gpu_kernel_unsupported_reason`].
///
/// Even when a product's cycle mechanics are supported by the GPU kernel (such as
/// `PremiumFunding` or shadow-account NLG), the kernel always projects the planned
/// modal premium. Any policy carrying a no-lapse guarantee when any configured
/// valuation's recipe overrides valuation premiums via `guaranteed_policy_premium`
/// (`keep_in_force` or `gmp`) must route to `FullEngine`.
///
/// Scans all valuations in `cfg.valuations` rather than only the first so blocks
/// whose stochastic or VM-20 basis is not at index 0 (such as `ul_reserve_demo`
/// and `ul_maturity_demo`, which declare `best_estimate` first) are still gated.
pub(crate) fn gpu_recipe_unsupported_reason(
    ul: &UniversalLifeProduct,
    state: &PolicyState,
    cfg: &InnerLoopConfig<'_>,
) -> Option<&'static str> {
    let sets_guaranteed_premium = cfg.valuations.iter().any(|v| {
        v.recipe
            .as_ref()
            .is_some_and(|r| r.guaranteed_policy_premium.is_some())
    });
    if sets_guaranteed_premium && state.carries_no_lapse_guarantee(ul.nlg.as_ref()) {
        return Some("guaranteed_policy_premium (keep_in_force/gmp) on NLG policy");
    }
    None
}

/// Duration-indexed charge schedule tables for the GPU kernel (12 monthly
/// entries per policy year, with the final 12 entries representing the
/// post-schedule steady-state year so the kernel's anniversary-preserving wrap
/// `(len - 12) + (dur_month % 12)` fires annual charges on every anniversary
/// indefinitely).
#[derive(Debug, Clone, Default)]
pub(crate) struct GpuChargeTables {
    pub per_policy: Vec<f32>,
    pub per_unit: Vec<f32>,
    pub premium_load: Vec<f32>,
    pub percent_of_av: Vec<f32>,
}

fn projection_basis_for_entry(
    entry: &PolicyStateEntry,
    inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
    basis_name: &str,
) -> flexible_engine::types::ProjectionBasis {
    inner_loop_configs
        .get(&entry.product_key)
        .and_then(|cfg| valuation_for_basis(cfg, basis_name))
        .map(|v| v.assumptions.projection_basis)
        .unwrap_or(flexible_engine::types::ProjectionBasis::Current)
}

/// Build duration-indexed charge schedule tables from `ul.charges` for `basis`.
///
/// Returns empty vectors when `ul.charges` is empty so the kernel falls back to
/// the scalar `ul.expense_charges` fields on `GpuPolicyInput` / `GpuParams`.
pub(crate) fn build_gpu_charge_tables(
    product: Option<&UniversalLifeProduct>,
    basis: flexible_engine::types::ProjectionBasis,
) -> GpuChargeTables {
    use flexible_engine::charges::{ChargeBasis, ChargeFrequency};
    use flexible_engine::types::ProjectionBasis;

    let Some(ul) = product else {
        return GpuChargeTables::default();
    };
    if ul.charges.is_empty() {
        return GpuChargeTables::default();
    }

    let max_sched_years = ul
        .charges
        .iter()
        .map(|c| match basis {
            ProjectionBasis::Current => c.schedule.as_ref().map_or(0, Vec::len),
            ProjectionBasis::Guaranteed => c
                .guaranteed_schedule
                .as_ref()
                .or(c.schedule.as_ref())
                .map_or(0, Vec::len),
        })
        .max()
        .unwrap_or(0);

    // Emit `max_sched_years + 1` full years (12 months/year). The final 12
    // entries carry the post-schedule base amount with exact anniversary
    // timing so the kernel wraps `dur_month >= len` into `(len - 12) + (dur_month % 12)`.
    let len = (max_sched_years + 1) * 12;
    let mut per_policy = vec![0.0_f32; len];
    let mut per_unit = vec![0.0_f32; len];
    let mut premium_load = vec![0.0_f32; len];
    let mut percent_of_av = vec![0.0_f32; len];

    for dur_month in 0..len {
        let policy_year = (dur_month / 12) as u32 + 1;
        let is_anniversary = (dur_month % 12) == 0;
        for charge in &ul.charges {
            let fires = match charge.frequency {
                ChargeFrequency::Monthly | ChargeFrequency::PerPremium => true,
                ChargeFrequency::Annual => is_anniversary,
            };
            if !fires {
                continue;
            }
            let amount = charge.amount_for_year(policy_year, basis) as f32;
            match charge.basis {
                ChargeBasis::Flat => per_policy[dur_month] += amount,
                ChargeBasis::PerThousand => per_unit[dur_month] += amount,
                ChargeBasis::PercentOfPremium => premium_load[dur_month] += amount,
                ChargeBasis::PercentOfAV => percent_of_av[dur_month] += amount,
            }
        }
    }

    GpuChargeTables {
        per_policy,
        per_unit,
        premium_load,
        percent_of_av,
    }
}

/// Build a duration-indexed monthly surrender charge rate table for the GPU
/// kernel (`0.0..=1.0`, 12 monthly entries per policy year).
///
/// Only percentage-based schedules map directly to the kernel's `av * sc_rate`
/// formula; flat-dollar schedules or empty schedules return an empty vec.
fn build_gpu_surrender_charge_table(product: Option<&UniversalLifeProduct>) -> Vec<f32> {
    let Some(ul) = product else {
        return Vec::new();
    };
    if !ul.surrender_schedule.is_percentage || ul.surrender_schedule.charges.is_empty() {
        return Vec::new();
    }
    // Append a trailing `0.0` sentinel after the last schedule year so durations
    // past the schedule clamp to `0.0` (matching `FlexibleProductEngine`, which
    // returns 0 past the end of the schedule instead of charging the final rate
    // forever).
    let mut table = Vec::with_capacity(ul.surrender_schedule.charges.len() * 12 + 1);
    for &annual_rate in &ul.surrender_schedule.charges {
        let r = (annual_rate as f32).clamp(0.0, 1.0);
        for _ in 0..12 {
            table.push(r);
        }
    }
    table.push(0.0_f32);
    table
}

/// Build an attained-age-indexed IRC §7702 corridor factor table for the GPU
/// kernel (index = attained age in years).
fn build_gpu_corridor_table(product: Option<&UniversalLifeProduct>) -> Vec<f32> {
    let Some(ul) = product else {
        return Vec::new();
    };
    if ul.corridor_factors.is_empty() {
        return Vec::new();
    }
    ul.corridor_factors.iter().map(|&v| v as f32).collect()
}

impl AlmOrchestrator {
    fn gpu_cell_cache_key(
        &self,
        rep: &PolicyStateEntry,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
        basis_name: &str,
    ) -> GpuCellCacheKey {
        let product_ptr = self
            .products
            .get(&rep.product_key)
            .map(|p| Arc::as_ptr(p) as usize as u64)
            .unwrap_or(0);
        let rep_ul = self
            .products
            .get(&rep.product_key)
            .and_then(|p| p.as_universal_life());
        let issue_age = rep_ul
            .map(|u| u.issue_age)
            .unwrap_or(rep.state.attained_age_months / 12);
        let target_val = inner_loop_configs
            .get(&rep.product_key)
            .and_then(|c| valuation_for_basis(c, basis_name));
        let resolved_basis_name = target_val
            .map(|v| v.basis_name.clone())
            .unwrap_or_else(|| basis_name.to_string());

        let mut h: u64 = 0xcbf29ce484222325;
        fnv1a_mix_u64(&mut h, product_ptr);
        if let Some(v) = target_val {
            fnv1a_mix_u64(&mut h, 1);
            fnv1a_mix_u64(&mut h, v.assumptions.mortality as *const _ as usize as u64);
            fnv1a_mix_u64(
                &mut h,
                v.assumptions
                    .lapse
                    .map(|t| t as *const _ as usize as u64)
                    .unwrap_or(0),
            );
            fnv1a_mix_u64(
                &mut h,
                v.assumptions
                    .coi_table
                    .map(|t| t as *const _ as usize as u64)
                    .unwrap_or(0),
            );
            fnv1a_mix_u64(
                &mut h,
                v.assumptions
                    .guaranteed_coi_table
                    .map(|t| t as *const _ as usize as u64)
                    .unwrap_or(0),
            );
            fnv1a_mix_u64(
                &mut h,
                v.assumptions
                    .nlg_schedule
                    .map(|t| t as *const _ as usize as u64)
                    .unwrap_or(0),
            );
            fnv1a_mix_u64(
                &mut h,
                u64::from(matches!(
                    v.assumptions.projection_basis,
                    flexible_engine::types::ProjectionBasis::Guaranteed
                )),
            );
        } else {
            fnv1a_mix_u64(&mut h, 0);
        }

        GpuCellCacheKey {
            product_key: rep.product_key.clone(),
            basis_name: resolved_basis_name,
            issue_age,
            assumptions_sig: h,
        }
    }

    /// Build or retrieve from per-run cache the canonical GPU lookup tables and
    /// F6 coverage metadata for a demographic/product cell (`GpuCellCacheKey`)
    /// on the requested `basis_name`.
    pub(super) fn get_or_build_gpu_cell(
        &self,
        rep: &PolicyStateEntry,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
        basis_name: &str,
    ) -> Result<
        (
            Arc<super::reserve_dispatch::BatchAssumptionCell>,
            GpuCellValidationMeta,
        ),
        &'static str,
    > {
        let key = self.gpu_cell_cache_key(rep, inner_loop_configs, basis_name);
        if let Ok(guard) = self.caches.gpu_cell_table_cache.read()
            && let Some((cached, meta)) = guard.get(&key)
        {
            return Ok((Arc::clone(cached), *meta));
        }

        let Some(valuation) = inner_loop_configs
            .get(&rep.product_key)
            .and_then(|cfg| valuation_for_basis(cfg, basis_name))
        else {
            return Err("valuation basis configuration missing for UL GPU cell");
        };

        let single = [(0usize, rep)];
        let (mortality_table, has_mortality_improvement, missing_mort_ages_mask) =
            build_gpu_mortality_table(valuation, key.issue_age);
        let (lapse_table, missing_lapse_years_mask, held_flat_lapse_years_mask) =
            build_gpu_lapse_table(valuation, key.issue_age);
        let meta = GpuCellValidationMeta {
            has_mortality_improvement,
            missing_mort_ages_mask,
            missing_lapse_years_mask,
            held_flat_lapse_years_mask,
        };
        let rep_ul = self
            .products
            .get(&rep.product_key)
            .and_then(|p| p.as_universal_life());
        let rep_basis = projection_basis_for_entry(rep, inner_loop_configs, basis_name);
        let rep_charges = build_gpu_charge_tables(rep_ul, rep_basis);
        let cell = Arc::new(super::reserve_dispatch::BatchAssumptionCell {
            cell_key: rep.product_key.clone(),
            aux: actuarial_math::gpu::AuxTableSet {
                lapse_table,
                surrender_charge_table: build_gpu_surrender_charge_table(rep_ul),
                corridor_table: build_gpu_corridor_table(rep_ul),
                coi_table: build_gpu_coi_table(
                    &single,
                    inner_loop_configs,
                    &self.products,
                    &mortality_table,
                    basis_name,
                ),
                charge_per_policy_table: rep_charges.per_policy,
                charge_per_unit_table: rep_charges.per_unit,
                premium_load_table: rep_charges.premium_load,
                expense_rate_av_table: rep_charges.percent_of_av,
                banded_coi_table: build_gpu_banded_coi_table(rep_ul),
                nlg_schedule_table: build_gpu_nlg_schedule_table_from_rate_table(
                    rep_ul,
                    valuation.assumptions.nlg_schedule,
                ),
            },
            mortality_table,
            coi_discount_rate_monthly: build_gpu_coi_discount_rate_monthly(rep_ul),
            // Canonical scalar fallback: non-empty `ul.charges` produces non-empty
            // `expense_rate_av_table` (which overrides scalar `expense_rate_monthly`),
            // and empty `ul.charges` returns 0.0 regardless of `policy_month`.
            expense_rate_monthly: extract_gpu_expense_charges(rep_ul, 1).percent_of_av_monthly,
        });

        if let Ok(mut guard) = self.caches.gpu_cell_table_cache.write() {
            let entry = guard.entry(key).or_insert((cell, meta));
            return Ok((Arc::clone(&entry.0), entry.1));
        }
        Ok((cell, meta))
    }

    /// Build or retrieve from per-run cache the content-addressed [`TableSet`]
    /// and its SHA-256 hex digest for an ordered slice of distinct cell
    /// representatives, validating every cell against `cell_bounds` (F6).
    #[cfg(test)]
    pub(super) fn get_or_build_gpu_table_set(
        &self,
        cell_reps: &[&PolicyStateEntry],
        cell_bounds: &[UlCellHorizonBounds],
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
        basis_name: &str,
    ) -> Result<(String, Arc<super::reserve_dispatch::TableSet>), &'static str> {
        self.get_or_build_gpu_table_set_for_kernel(
            cell_reps,
            cell_bounds,
            inner_loop_configs,
            basis_name,
            actuarial_math::gpu::KernelId::UlStandard,
            None,
        )
    }

    pub(super) fn get_or_build_gpu_table_set_for_kernel(
        &self,
        cell_reps: &[&PolicyStateEntry],
        cell_bounds: &[UlCellHorizonBounds],
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
        basis_name: &str,
        kernel_id: actuarial_math::gpu::KernelId,
        diagnostic_ctx: Option<(&DiagnosticCollector, &str, u32)>,
    ) -> Result<(String, Arc<super::reserve_dispatch::TableSet>), &'static str> {
        let cell_keys: Vec<GpuCellCacheKey> = cell_reps
            .iter()
            .map(|r| self.gpu_cell_cache_key(r, inner_loop_configs, basis_name))
            .collect();
        let cache_key = (kernel_id, cell_keys);
        if let Ok(guard) = self.caches.gpu_table_set_cache.read()
            && let Some((hash, ts, metas)) = guard.get(&cache_key)
        {
            for (meta, &bounds) in metas.iter().zip(cell_bounds.iter()) {
                meta.validate(bounds)?;
            }
            self.announce_held_flat_lapse(
                metas,
                &cache_key.1,
                cell_reps,
                cell_bounds,
                inner_loop_configs,
                basis_name,
                diagnostic_ctx,
            );
            return Ok((hash.clone(), Arc::clone(ts)));
        }

        let mut built_cells: Vec<Arc<super::reserve_dispatch::BatchAssumptionCell>> =
            Vec::with_capacity(cell_reps.len());
        let mut metas: Vec<GpuCellValidationMeta> = Vec::with_capacity(cell_reps.len());
        for &rep in cell_reps {
            let (cell, meta) = self.get_or_build_gpu_cell(rep, inner_loop_configs, basis_name)?;
            built_cells.push(cell);
            metas.push(meta);
        }
        let first = &built_cells[0];
        let assumption_cells = if built_cells.len() > 1 {
            built_cells.iter().map(|c| c.as_ref().clone()).collect()
        } else {
            Vec::new()
        };
        let ts = Arc::new(super::reserve_dispatch::TableSet {
            protocol_version: super::reserve_dispatch::RESERVE_BATCH_PROTOCOL_VERSION,
            kernel_id,
            schema_fingerprint: actuarial_math::gpu::KernelRegistry::get(kernel_id)
                .schema_fingerprint,
            mortality_table: first.mortality_table.clone(),
            aux: first.aux.clone(),
            assumption_cells,
        });
        let hash = ts.content_hash();

        let cache_key_cells = cache_key.1.clone();
        let (ret_hash, ret_ts, ret_metas) =
            if let Ok(mut guard) = self.caches.gpu_table_set_cache.write() {
                let entry = guard.entry(cache_key).or_insert((hash, ts, metas));
                (entry.0.clone(), Arc::clone(&entry.1), entry.2.clone())
            } else {
                (hash, ts, metas)
            };
        for (meta, &bounds) in ret_metas.iter().zip(cell_bounds.iter()) {
            meta.validate(bounds)?;
        }
        self.announce_held_flat_lapse(
            &ret_metas,
            &cache_key_cells,
            cell_reps,
            cell_bounds,
            inner_loop_configs,
            basis_name,
            diagnostic_ctx,
        );
        Ok((ret_hash, ret_ts))
    }

    /// Record `LapseTableTailCarryForward` diagnostics for in-force policies
    /// evaluated by the CPU `FullEngine` inner loop whose active horizon
    /// reaches past a configured lapse table's last tabulated policy year
    /// (`#746`). Lock-free scan grouped by `product_key`.
    fn record_cpu_inner_loop_held_flat_lapse<'a>(
        &self,
        policies: &[PolicyStateEntry],
        skip_ul_ids: &HashSet<String>,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        block_id: &str,
        alm_month: u32,
        collector: &DiagnosticCollector,
    ) {
        let mut by_product: HashMap<&str, (UlCellHorizonBounds, u32)> = HashMap::new();
        for entry in policies {
            if !entry.state.is_inforce() || skip_ul_ids.contains(&entry.policy_id) {
                continue;
            }
            let Some(cfg) = inner_loop_configs.get(&entry.product_key) else {
                continue;
            };
            if !cfg
                .frequency
                .should_fire_for(alm_month, entry.state.policy_month)
            {
                continue;
            }
            let horizon = cfg
                .stochastic
                .as_ref()
                .map(|s| s.scenario_template.projection_months)
                .unwrap_or(1440);
            let maturity_age = self
                .products
                .get(&entry.product_key)
                .and_then(|p| p.as_universal_life())
                .map(|u| u.maturity_age)
                .unwrap_or(121);
            let issue_age = entry
                .state
                .attained_age_months
                .saturating_sub(entry.state.policy_month.saturating_sub(1))
                / 12;
            let (bounds, _) = by_product
                .entry(entry.product_key.as_str())
                .or_insert_with(|| (UlCellHorizonBounds::default(), issue_age));
            bounds.extend_with_policy(entry, maturity_age, horizon);
        }
        for (pkey, (bounds, issue_age)) in by_product {
            let Some(cfg) = inner_loop_configs.get(pkey) else {
                continue;
            };
            let Some((_, end_yr)) = bounds.policy_years else {
                continue;
            };
            for val in &cfg.valuations {
                let Some(lapse) = val.assumptions.lapse else {
                    continue;
                };
                let Some(last) = lapse.last_tabulated_policy_year() else {
                    continue;
                };
                if end_yr > last {
                    self.record_lapse_tail_carry_forward(
                        collector,
                        block_id,
                        alm_month,
                        &val.basis_name,
                        lapse,
                        Some(issue_age),
                        last + 1,
                    );
                }
            }
        }
    }

    /// Record a structured `LapseTableTailCarryForward` warning (once per
    /// `(block_id, basis_name, table_name)` per scenario) and trigger the
    /// per-table `tracing::warn!` when a run reaches a policy year past the
    /// lapse table's last tabulated year (`#742`/`#746`).
    #[expect(clippy::too_many_arguments)]
    pub(super) fn record_lapse_tail_carry_forward(
        &self,
        collector: &DiagnosticCollector,
        block_id: &str,
        alm_month: u32,
        basis_name: &str,
        lapse: &actuarial_math::decrement::LapseTable,
        issue_age: Option<u32>,
        policy_year: u32,
    ) {
        lapse.announce_held_flat(issue_age, policy_year);
        let Some(last) = lapse.last_tabulated_policy_year() else {
            return;
        };
        if policy_year <= last {
            return;
        }
        let key = (
            block_id.to_string(),
            basis_name.to_string(),
            lapse.metadata.base.name.clone(),
        );
        let is_new = self
            .scenario_state()
            .lapse_tail_carry_forward_notified
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key);
        if is_new {
            collector.record(crate::diagnostics::Diagnostic {
                severity: crate::diagnostics::Severity::Info,
                category: crate::diagnostics::DiagnosticCategory::LapseTableTailCarryForward,
                context: crate::diagnostics::DiagnosticContext::alm(block_id, alm_month),
                message: format!(
                    "lapse table '{}' ends at policy year {last}; holding its year-{last} rate \
                     constant for policy year {policy_year}+ on block '{block_id}' ({basis_name})",
                    lapse.metadata.base.name
                ),
            });
        }
    }

    /// Warn, through the cell's `LapseTable` (and structured diagnostic when
    /// `diagnostic_ctx` is supplied), when a GPU valuation's horizon reaches
    /// policy years that hold the lapse table's last rate flat. The GPU tables
    /// always span 60 years, so the warning is raised here, where the horizon
    /// is known, rather than when the tables are built.
    #[expect(clippy::too_many_arguments)]
    fn announce_held_flat_lapse(
        &self,
        metas: &[GpuCellValidationMeta],
        cell_keys: &[GpuCellCacheKey],
        cell_reps: &[&PolicyStateEntry],
        cell_bounds: &[UlCellHorizonBounds],
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
        basis_name: &str,
        diagnostic_ctx: Option<(&DiagnosticCollector, &str, u32)>,
    ) {
        for (((meta, key), rep), &bounds) in
            metas.iter().zip(cell_keys).zip(cell_reps).zip(cell_bounds)
        {
            let Some(policy_year) = meta.held_flat_lapse_year(bounds) else {
                continue;
            };
            if let Some(lapse) = inner_loop_configs
                .get(&rep.product_key)
                .and_then(|cfg| valuation_for_basis(cfg, basis_name))
                .and_then(|v| v.assumptions.lapse)
            {
                if let Some((collector, block_id, alm_month)) = diagnostic_ctx {
                    self.record_lapse_tail_carry_forward(
                        collector,
                        block_id,
                        alm_month,
                        basis_name,
                        lapse,
                        Some(key.issue_age),
                        policy_year,
                    );
                } else {
                    lapse.announce_held_flat(Some(key.issue_age), policy_year);
                }
            }
        }
    }
}

/// Build a monthly COI rate table (rate per $1 of NAAR, 1440 entries for ages
/// 0..120 in months) when the valuation specifies a COI `RateTable` distinct
/// from mortality `qx`. Returns an empty vec when no explicit COI table is
/// configured so the kernel falls back to `mortality_table`.
fn build_gpu_coi_table(
    eligible: &[(usize, &PolicyStateEntry)],
    inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
    products: &HashMap<String, Arc<super::BlockProduct>>,
    fallback_mort: &[f32],
    basis_name: &str,
) -> Vec<f32> {
    use flexible_engine::types::ProjectionBasis;

    let Some((_, entry)) = eligible.first() else {
        return Vec::new();
    };
    let Some(cfg) = inner_loop_configs.get(&entry.product_key) else {
        return Vec::new();
    };
    let Some(valuation) = valuation_for_basis(cfg, basis_name) else {
        return Vec::new();
    };
    let coi_table_for_basis = match valuation.assumptions.projection_basis {
        ProjectionBasis::Current => valuation.assumptions.coi_table,
        ProjectionBasis::Guaranteed => valuation
            .assumptions
            .guaranteed_coi_table
            .or(valuation.assumptions.coi_table),
    };
    let Some(coi_rate_table) = coi_table_for_basis else {
        return Vec::new();
    };
    let Some(ul) = products
        .get(&entry.product_key)
        .and_then(|p| p.as_universal_life())
    else {
        return Vec::new();
    };

    let mut table = Vec::with_capacity(1440);
    for age_month in 0..1440u32 {
        let attained_age = age_month / 12;
        let policy_year = attained_age.saturating_sub(ul.issue_age) + 1;
        let monthly_rate = coi_rate_table
            .get(&[ul.issue_age, policy_year])
            .or_else(|| coi_rate_table.get(&[attained_age, 1]))
            .map(|annual_per_1000| {
                (ul.coi_rate_convention.to_monthly(annual_per_1000) / 1000.0) as f32
            })
            .unwrap_or(fallback_mort[age_month as usize]);
        table.push(monthly_rate);
    }
    table
}

/// Build a policy-year-indexed `PremiumFunding` NLG required accumulated value
/// table (`index = policy_year - 1`) for the GPU kernel.
/// Returns empty when `nlg_schedule` is `None`.
pub(crate) fn build_gpu_nlg_schedule_table_from_rate_table(
    product: Option<&UniversalLifeProduct>,
    nlg_schedule: Option<&actuarial_math::common::rate_table::RateTable>,
) -> Vec<f32> {
    let (Some(ul), Some(schedule)) = (product, nlg_schedule) else {
        return Vec::new();
    };
    (1..=122u32)
        .map(|policy_year| schedule.get(&[ul.issue_age, policy_year]).unwrap_or(0.0) as f32)
        .collect()
}

/// Build a flat `[upper_naar_0, mult_0, ..., 0.0, mult_{k-1}]` banded COI
/// multiplier table for `MultiplyBaseRate` banded COI schedules.
/// Returns an empty vector when the product has no banded COI spec.
pub(crate) fn build_gpu_banded_coi_table(product: Option<&UniversalLifeProduct>) -> Vec<f32> {
    let Some(banded) = product.and_then(|ul| ul.banded_coi.as_ref()) else {
        return Vec::new();
    };
    let mut table = Vec::with_capacity(banded.bands.len() * 2);
    for band in &banded.bands {
        table.push(band.upper_naar.unwrap_or(0.0) as f32);
        table.push(band.rate_multiplier as f32);
    }
    table
}

/// One-month COI discounting rate (`DB / (1 + r) - AV`) matching
/// `FlexibleProductEngine::step_calculate_n_a_a_r` (`product.guaranteed_rate_monthly`).
pub(super) fn build_gpu_coi_discount_rate_monthly(product: Option<&UniversalLifeProduct>) -> f64 {
    product.map(|ul| ul.guaranteed_rate_monthly).unwrap_or(0.0)
}

/// Extracted structured expense charges for the GPU kernel (`A2.6`).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct GpuExpenseCharges {
    pub(super) per_policy_monthly: f64,
    pub(super) per_unit_monthly: f64,
    pub(super) premium_load_pct: f64,
    pub(super) percent_of_av_monthly: f64,
}

/// Extract structured policy expense charges from a `UniversalLifeProduct` for
/// the given [`ProjectionBasis`].
///
/// TOML-loaded products populate `ul.charges` (leaving `ul.expense_charges` at
/// default zeros), whereas programmatic products may set `ul.expense_charges`.
/// Reads `ul.charges` whenever non-empty (selecting `guaranteed_amount` /
/// `guaranteed_schedule` under `ProjectionBasis::Guaranteed`), falling back to
/// `ul.expense_charges`.
pub(super) fn extract_gpu_expense_charges_for_basis(
    ul: Option<&UniversalLifeProduct>,
    policy_month: u32,
    basis: flexible_engine::types::ProjectionBasis,
) -> GpuExpenseCharges {
    use flexible_engine::charges::{ChargeBasis, ChargeFrequency};
    use flexible_engine::types::ProjectionBasis;

    let Some(u) = ul else {
        return GpuExpenseCharges::default();
    };
    if !u.charges.is_empty() {
        let policy_year = (policy_month.saturating_sub(1) / 12) + 1;
        let mut out = GpuExpenseCharges::default();
        for charge in &u.charges {
            let (sched, scalar) = match basis {
                ProjectionBasis::Current => (charge.schedule.as_ref(), charge.amount),
                ProjectionBasis::Guaranteed => (
                    charge
                        .guaranteed_schedule
                        .as_ref()
                        .or(charge.schedule.as_ref()),
                    charge.guaranteed_amount,
                ),
            };
            let raw = sched
                .and_then(|s| {
                    s.get(policy_year.saturating_sub(1) as usize)
                        .or_else(|| s.last())
                        .copied()
                })
                .unwrap_or(scalar);
            let monthly_scale = match charge.frequency {
                ChargeFrequency::Monthly | ChargeFrequency::PerPremium => 1.0,
                ChargeFrequency::Annual => 1.0 / 12.0,
            };
            match charge.basis {
                ChargeBasis::Flat => out.per_policy_monthly += raw * monthly_scale,
                ChargeBasis::PerThousand => out.per_unit_monthly += raw * monthly_scale,
                ChargeBasis::PercentOfPremium => out.premium_load_pct += raw,
                ChargeBasis::PercentOfAV => out.percent_of_av_monthly += raw * monthly_scale,
            }
        }
        out
    } else {
        GpuExpenseCharges {
            per_policy_monthly: u.expense_charges.per_policy_monthly,
            per_unit_monthly: u.expense_charges.per_unit_monthly,
            premium_load_pct: u.expense_charges.premium_load_percent,
            percent_of_av_monthly: 0.0,
        }
    }
}

/// Extract structured policy expense charges under `ProjectionBasis::Current`.
pub(super) fn extract_gpu_expense_charges(
    ul: Option<&UniversalLifeProduct>,
    policy_month: u32,
) -> GpuExpenseCharges {
    extract_gpu_expense_charges_for_basis(
        ul,
        policy_month,
        flexible_engine::types::ProjectionBasis::Current,
    )
}

pub(super) fn recipe_premium_mode_for_entry(
    entry: &PolicyStateEntry,
    inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
    basis_name: &str,
) -> flexible_engine::reserve_recipe::ReservePremiumMode {
    inner_loop_configs
        .get(&entry.product_key)
        .and_then(|cfg| valuation_for_basis(cfg, basis_name))
        .and_then(|v| v.recipe.as_ref())
        .map(|r| r.premium_mode)
        .unwrap_or_default()
}

/// Resolve the GPU kernel's `(modal_premium, premium_interval_months)` using the
/// same hierarchy as `FlexibleProductEngine`:
/// 1. Per-policy `entry.overrides.premium_mode`, falling back to `product_default_mode`.
/// 2. Reserve recipe's `ReservePremiumMode` (`MatchActual` or `Annual`).
pub(crate) fn resolve_gpu_premium_schedule(
    entry: &PolicyStateEntry,
    product_default_mode: u32,
    recipe_premium_mode: flexible_engine::reserve_recipe::ReservePremiumMode,
) -> (f64, u32) {
    let actual_mode = entry
        .overrides
        .premium_mode
        .unwrap_or(product_default_mode)
        .max(1);
    let effective_mode = recipe_premium_mode.resolve_mode(actual_mode).max(1);
    let interval = (12 / effective_mode).max(1);
    let modal_premium = entry.overrides.annual_premium / effective_mode as f64;
    (modal_premium, interval)
}

pub(super) fn loan_utilization_rate_for_entry(
    entry: &PolicyStateEntry,
    inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
    basis_name: &str,
) -> f64 {
    inner_loop_configs
        .get(&entry.product_key)
        .and_then(|cfg| valuation_for_basis(cfg, basis_name))
        .map(|v| v.assumptions.loan_utilization_rate)
        .unwrap_or(0.0)
}

/// Build a full-mechanics `PolicySnapshot` from a `PolicyStateEntry` and its
/// `UniversalLifeProduct` definition so dispatched/multi-cell GPU reserves carry
/// all kernel mechanics (`A2`).
pub(super) fn build_policy_snapshot(
    entry: &PolicyStateEntry,
    ul: Option<&UniversalLifeProduct>,
    premium_monthly: f64,
    premium_interval_months: u32,
    cell_index: usize,
    crediting_spread_monthly: f64,
    loan_utilization_rate: f64,
) -> super::reserve_dispatch::PolicySnapshot {
    use flexible_engine::nlg::NlgType;
    use flexible_engine::product_config::{LoanInterestConvention, NlgTestFrequency};

    let maturity_age_months = ul.map(|p| p.maturity_age * 12).unwrap_or(121 * 12);
    let shadow_rate_monthly = ul
        .and_then(|u| u.nlg.as_ref())
        .and_then(|nlg| nlg.shadow_accounts.first())
        .and_then(|sa| sa.credited_rate_schedule.first())
        .map(|&r_annual| actuarial_math::common::det_math::compound_monthly_rate(r_annual))
        .unwrap_or(0.0);
    let (
        loan_mode,
        loan_rate_monthly,
        loan_credited_rate_monthly,
        preferred_loan_after_year,
        preferred_loan_rate_monthly,
        preferred_loan_credited_rate_monthly,
    ) = match ul.and_then(|u| u.loan_spec.as_ref()) {
        Some(ls) => (
            match ls.interest_convention {
                LoanInterestConvention::Advance => 1,
                LoanInterestConvention::Arrears => 2,
            },
            ls.loan_interest_rate_monthly,
            ls.loan_credited_rate_monthly,
            ls.preferred_loan_after_year,
            ls.preferred_interest_rate_monthly,
            ls.preferred_credited_rate_monthly,
        ),
        None => (0, 0.0, 0.0, 0, 0.0, 0.0),
    };
    let (loan_balance, loan_accrued_interest, loaned_av) = match entry.state.loan_state.as_ref() {
        Some(loan) => (loan.loan_balance, loan.accrued_interest, loan.loaned_av),
        None => (0.0, 0.0, 0.0),
    };
    let exp = extract_gpu_expense_charges(ul, entry.state.policy_month);
    let premium_interval_months = premium_interval_months.max(1);
    let (basic_nlg_period_months, basic_nlg_mmp, basic_nlg_credited, basic_nlg_required) = entry
        .state
        .basic_nlg
        .as_ref()
        .map(|b| {
            (
                b.period_months,
                b.minimum_monthly_premium,
                b.credited + b.loan_at_start,
                b.required,
            )
        })
        .unwrap_or((0, 0.0, 0.0, 0.0));

    let enabled_nlg = ul.and_then(|u| u.nlg.as_ref()).filter(|n| n.enabled);
    let (has_nlg, nlg_accum_value, nlg_accum_rate_monthly, nlg_guarantee_months, nlg_flags) =
        if let Some(nlg) = enabled_nlg.filter(|n| matches!(n.nlg_type, NlgType::PremiumFunding)) {
            let rate_m = if nlg.accumulate_with_interest {
                nlg.accumulation_rate_monthly
            } else {
                0.0
            };
            let flags = u32::from(entry.state.nlg_active)
                | (u32::from(entry.state.nlg_ever_failed) << 1)
                | (u32::from(nlg.catch_up_allowed) << 2)
                | (u32::from(matches!(nlg.test_frequency, NlgTestFrequency::PremiumDate)) << 3);
            (
                2,
                entry.state.nlg_accumulated_value,
                rate_m,
                nlg.guarantee_months.unwrap_or(0),
                flags,
            )
        } else if !entry.state.shadow_account_states.is_empty() {
            (1, 0.0, 0.0, 0, 0)
        } else {
            (0, 0.0, 0.0, 0, 0)
        };

    super::reserve_dispatch::PolicySnapshot {
        policy_id: entry.policy_id.clone(),
        stochastic: true,
        cell_index,
        input: actuarial_math::gpu::UlPolicyInputF64 {
            account_value: entry.state.account_value,
            face_amount: entry.overrides.face_amount,
            premium_monthly,
            attained_age_months: entry.state.attained_age_months,
            remaining_months: maturity_age_months.saturating_sub(entry.state.attained_age_months),
            policy_month: entry.state.policy_month.saturating_sub(1),
            weight: entry.state.inforce,
            table_cell_index: 0,
            shadow_av: entry
                .state
                .shadow_account_states
                .first()
                .map(|s| s.account_value)
                .unwrap_or(0.0),
            shadow_rate_monthly,
            has_nlg,
            loan_balance,
            loan_rate_monthly,
            db_option: ul
                .map(|u| {
                    u32::from(matches!(
                        u.db_option,
                        flexible_engine::DeathBenefitOption::IncreasingB
                    ))
                })
                .unwrap_or(0),
            expense_per_policy_monthly: exp.per_policy_monthly,
            expense_per_unit_monthly: exp.per_unit_monthly,
            premium_load_pct: exp.premium_load_pct,
            guaranteed_rate_monthly: ul.map(|u| u.guaranteed_rate_monthly).unwrap_or(0.0),
            crediting_spread_monthly,
            premium_interval_months,
            basic_nlg_period_months,
            basic_nlg_mmp,
            basic_nlg_credited,
            basic_nlg_required,
            nlg_accum_value,
            nlg_accum_rate_monthly,
            nlg_guarantee_months,
            nlg_flags,
            loan_accrued_interest,
            loaned_av,
            loan_credited_rate_monthly,
            loan_mode,
            loan_utilization_rate,
            preferred_loan_after_year,
            preferred_loan_rate_monthly,
            preferred_loan_credited_rate_monthly,
        },
    }
}

#[cfg(test)]
mod gpu_wiring_unit_tests {
    use super::*;
    use crate::alm::credited_rate::{
        Capped, CreditedRateStrategy, EarnedMinusSpread, FloorWrapped,
    };
    use flexible_engine::charges::{Charge, ChargeBasis, ChargeFrequency, SurrenderChargeSchedule};

    #[test]
    fn surrender_charge_table_appends_zero_runoff_sentinel() {
        let product = UniversalLifeProduct::new("SC_RUNOFF", 40, 100_000.0, 2_400.0)
            .with_surrender_schedule(SurrenderChargeSchedule::percentage(vec![0.10, 0.05, 0.02]));
        let table = build_gpu_surrender_charge_table(Some(&product));
        assert_eq!(table.len(), 3 * 12 + 1);
        assert!((table[0] - 0.10).abs() < 1e-6);
        assert!((table[35] - 0.02).abs() < 1e-6);
        assert_eq!(
            *table.last().unwrap(),
            0.0,
            "trailing sentinel must be 0.0 so durations past schedule clamp to zero"
        );
    }

    /// Issue #742: `lapse_simple` covers policy years 1..=30. A 360-month
    /// inner valuation at duration 0 stays inside that window. The same
    /// window starting at policy month 13 reaches policy year 31, which
    /// `GpuCellValidationMeta::validate` used to refuse before GPU dispatch.
    /// Year 31 onward now holds year 30's rate flat, so the valuation
    /// dispatches and the held year is reported for the warning.
    #[test]
    fn rolling_360_month_valuation_at_month_12_holds_lapse_year_30_flat() {
        use actuarial_math::common::rate_table::RateTableBuilder;
        use actuarial_math::decrement::LapseTable;
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use flexible_engine::PolicyOverrides;

        fn entry_at(policy_month: u32) -> PolicyStateEntry {
            let mut state = PolicyState::with_details(10_000.0, 100_000.0, 35);
            state.policy_month = policy_month;
            state.attained_age_months = 35 * 12 + policy_month - 1;
            PolicyStateEntry {
                policy_id: "P".to_string(),
                state,
                product_key: "UL".to_string(),
                product_id: "UL".to_string(),
                overrides: PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: 1_200.0,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                vul_returns: None,
                contract: crate::alm::ContractState::None,
            }
        }

        let mut at_issue = UlCellHorizonBounds::default();
        at_issue.extend_with_policy(&entry_at(1), 121, 360);
        assert_eq!(at_issue.policy_years, Some((1, 30)));

        let mut at_month_12 = UlCellHorizonBounds::default();
        at_month_12.extend_with_policy(&entry_at(13), 121, 360);
        assert_eq!(at_month_12.policy_years, Some((2, 31)));

        // A 30-year table shaped like `lapse_simple`: issue ages 18..=80.
        let lapse_rt = RateTableBuilder::new("lapse_30yr")
            .add_dimension("issue_age", 18, 80)
            .add_dimension("policy_year", 1, 30)
            .build_with_fill(40.0)
            .unwrap();
        let lapse = LapseTable::from_rate_table(&lapse_rt, "lapse_30yr").unwrap();
        let mort_tbl = MortalityTable::new(vec![0.01; 63 * 10], 18, 80, 10, 5);
        let mort_set = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&mort_tbl, &[]),
        );
        let val = InnerLoopValuation {
            basis_name: "best_estimate".into(),
            assumptions: FlexibleAssumptions::new(&mort_set, 0.04).with_lapse(&lapse),
            reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: true,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        };

        let (lapse_table, missing_lapse_years_mask, held_flat_lapse_years_mask) =
            build_gpu_lapse_table(&val, 35);
        assert_eq!(missing_lapse_years_mask, 0);
        assert_eq!(lapse_table[30 * 12], lapse_table[29 * 12]);
        assert_eq!(lapse_table[59 * 12], lapse_table[29 * 12]);
        let meta = GpuCellValidationMeta {
            has_mortality_improvement: false,
            missing_mort_ages_mask: 0,
            missing_lapse_years_mask,
            held_flat_lapse_years_mask,
        };

        assert_eq!(meta.validate(at_issue), Ok(()));
        assert_eq!(meta.held_flat_lapse_year(at_issue), None);
        assert_eq!(meta.validate(at_month_12), Ok(()));
        assert_eq!(meta.held_flat_lapse_year(at_month_12), Some(31));

        // Invalid terminal rate (-1.0 per thousand at year 30) must refuse rather than clamp (#746 F3).
        let mut invalid_rt = lapse_rt.clone();
        invalid_rt.set(&[35, 30], -1.0).unwrap();
        let invalid_lapse = LapseTable::from_rate_table(&invalid_rt, "lapse_30yr_invalid").unwrap();
        let invalid_val = InnerLoopValuation {
            assumptions: FlexibleAssumptions::new(&mort_set, 0.04).with_lapse(&invalid_lapse),
            ..val
        };
        let (_, invalid_missing_mask, _) = build_gpu_lapse_table(&invalid_val, 35);
        for yr in 30..=60u32 {
            assert_ne!(invalid_missing_mask & (1u64 << (yr - 1)), 0);
        }
        let invalid_meta = GpuCellValidationMeta {
            has_mortality_improvement: false,
            missing_mort_ages_mask: 0,
            missing_lapse_years_mask: invalid_missing_mask,
            held_flat_lapse_years_mask: 0,
        };
        assert_eq!(
            invalid_meta.validate(at_month_12),
            Err("lapse lookup missing within active horizon")
        );
    }

    #[test]
    fn extract_gpu_expense_charges_reads_toml_style_charges_vec() {
        let product = UniversalLifeProduct::new("TOML_CHARGES", 40, 200_000.0, 3_600.0)
            .with_charges(vec![
                Charge::new("policy_fee", 120.0)
                    .with_frequency(ChargeFrequency::Annual)
                    .with_basis(ChargeBasis::Flat),
                Charge::new("unit_load", 0.0)
                    .with_frequency(ChargeFrequency::Monthly)
                    .with_basis(ChargeBasis::PerThousand)
                    .with_schedule(vec![0.60, 0.40]),
                Charge::new("premium_load", 0.06)
                    .with_frequency(ChargeFrequency::PerPremium)
                    .with_basis(ChargeBasis::PercentOfPremium),
            ]);
        let exp_y1 = extract_gpu_expense_charges(Some(&product), 1);
        assert!((exp_y1.per_policy_monthly - 10.0).abs() < 1e-12);
        assert!((exp_y1.per_unit_monthly - 0.60).abs() < 1e-12);
        assert!((exp_y1.premium_load_pct - 0.06).abs() < 1e-12);
        assert_eq!(exp_y1.percent_of_av_monthly, 0.0);

        let exp_y2 = extract_gpu_expense_charges(Some(&product), 13);
        assert!((exp_y2.per_unit_monthly - 0.40).abs() < 1e-12);
    }

    #[test]
    fn crediting_spread_unwraps_through_floor_and_cap_decorators() {
        let strat = FloorWrapped {
            floor: 0.02,
            inner: Box::new(Capped {
                cap: 0.06,
                inner: Box::new(EarnedMinusSpread { spread: 0.015 }),
            }),
        };
        assert!((strat.crediting_spread_annual() - 0.015).abs() < 1e-12);
    }

    #[test]
    fn real_ul_standard_toml_passes_gate_and_matches_engine_cash_flows() {
        use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
        use actuarial_math::gpu::PairProjectionParams;
        use actuarial_math::gpu::aggregate::{
            project_pair_ncf_f32_shader_mirror, project_pair_ncf_f64,
        };
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use flexible_engine::types::ProjectionBasis;
        use flexible_engine::{FlexibleAssumptions, FlexibleProductEngine};

        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let toml_path = crate::alm::test_fixtures::products_dir().join("ul_standard.toml");
        let lib_path = manifest_dir.join("../data/valuation-methods/library.toml");
        let library =
            flexible_engine::valuation_method::ValuationMethodLibrary::from_file(&lib_path)
                .expect("load data/valuation-methods/library.toml");
        let mut cfg = flexible_engine::product_config::ProductConfigFile::from_file(&toml_path)
            .expect("load synthetic ul_standard.toml");
        cfg.hydrate_with_library(&library)
            .expect("hydrate ul_standard.toml with valuation method library");
        let policy_inputs = flexible_engine::product_config::PolicyInputs {
            issue_age: 35,
            face_amount: 100_000.0,
            target_premium: 2_400.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::new(),
        };
        let ul = cfg
            .build(policy_inputs)
            .expect("build UniversalLifeProduct from ul_standard.toml");

        // 1. ul_standard.toml now passes the GPU kernel gate.
        assert_eq!(
            gpu_kernel_unsupported_reason(&ul),
            None,
            "ul_standard.toml should pass the GPU kernel gate now that per-year charge schedules and annual anniversary charges are supported"
        );

        // 2. Run both FlexibleProductEngine (unmodified standard_ul_cycle) and the
        //    IR-generated GPU kernel (via production table builders) for 60 months
        //    (5 years: spans the [0.35, 0.30, 0.25] schedule, post-schedule tail,
        //    5 annual $120 anniversary policy fees, 5% premium load, and 10%->6% SC).
        let months: u32 = 60;
        let annual_q = 0.004;
        let annual_w = 0.05;
        let annual_cr = 0.05;
        let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;

        let mort_table = MortalityTable::new(vec![annual_q; 66 * 50], 20, 85, 50, 0);
        let mort_set = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&mort_table, &[]),
        );
        let q_monthly = (1.0 - (1.0 - annual_q).powf(1.0 / 12.0)) as f32;
        let mort_gpu = vec![q_monthly; 1440];

        let lapse_table = LapseTable::new_simple(
            vec![annual_w; 10],
            LapseMetadata::new(
                "ul_std_parity".into(),
                "test".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            10,
        )
        .unwrap();
        let w_monthly = (1.0 - (1.0 - annual_w).powf(1.0 / 12.0)) as f32;
        let lapse_gpu = vec![w_monthly; 120];

        let engine = FlexibleProductEngine::new();
        let assumptions = FlexibleAssumptions::new(&mort_set, annual_cr)
            .with_lapse(&lapse_table)
            .with_max_months(months);
        let eng_proj = engine.project_ul(&ul, &assumptions, 10_000.0).unwrap();

        let charge_tables = build_gpu_charge_tables(Some(&ul), ProjectionBasis::Current);
        let sc_table = build_gpu_surrender_charge_table(Some(&ul));
        let corridor_table = build_gpu_corridor_table(Some(&ul));
        let coi_disc = build_gpu_coi_discount_rate_monthly(Some(&ul));

        // Verify schedule + anniversary timing directly on the built tables:
        assert_eq!(charge_tables.per_policy.len(), 4 * 12);
        assert!((charge_tables.per_policy[0] - 120.0).abs() < 1e-6);
        assert_eq!(charge_tables.per_policy[1], 0.0);
        assert!((charge_tables.per_policy[12] - 120.0).abs() < 1e-6);
        assert!((charge_tables.per_unit[0] - 0.35).abs() < 1e-6);
        assert!((charge_tables.per_unit[12] - 0.30).abs() < 1e-6);
        assert!((charge_tables.per_unit[24] - 0.25).abs() < 1e-6);
        assert!((charge_tables.per_unit[36] - 0.25).abs() < 1e-6);

        // Build GpuPolicyInput through the production snapshot builder chain
        // (resolve_gpu_premium_schedule -> build_policy_snapshot -> snapshot_to_gpu_input).
        let entry = PolicyStateEntry {
            policy_id: "UL_STD_PARITY".into(),
            product_id: ul.product_id.clone(),
            product_key: ul.product_id.clone(),
            issue_date: chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            state: flexible_engine::PolicyState::from_ul_product(&ul, 10_000.0),
            overrides: flexible_engine::PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 2_400.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract: Default::default(),
        };
        let (modal_prem, prem_interval) = resolve_gpu_premium_schedule(
            &entry,
            ul.premium_mode,
            flexible_engine::reserve_recipe::ReservePremiumMode::MatchActual,
        );
        let snap = build_policy_snapshot(&entry, Some(&ul), modal_prem, prem_interval, 0, 0.0, 0.0);
        let gpu_policy =
            crate::alm::reserve_dispatch::LocalDispatcher::snapshot_to_gpu_input(&snap);
        let credited_rates = vec![monthly_cr as f32; months as usize];
        let params = PairProjectionParams {
            mortality_table: &mort_gpu,
            aux: actuarial_math::gpu::AuxTableRefs {
                lapse_table: &lapse_gpu,
                surrender_charge_table: &sc_table,
                corridor_table: &corridor_table,
                charge_per_policy_table: &charge_tables.per_policy,
                charge_per_unit_table: &charge_tables.per_unit,
                premium_load_table: &charge_tables.premium_load,
                expense_rate_av_table: &charge_tables.percent_of_av,
                ..Default::default()
            },
            coi_discount_rate_monthly: coi_disc,
            ..Default::default()
        };

        let kernel_f64 = project_pair_ncf_f64(&gpu_policy, &credited_rates, &params);
        let kernel_f32 = project_pair_ncf_f32_shader_mirror(&gpu_policy, &credited_rates, &params);

        assert_eq!(kernel_f64.ncf.len(), eng_proj.periods.len());
        for (m, (&k_ncf, p)) in kernel_f64
            .ncf
            .iter()
            .zip(eng_proj.periods.iter())
            .enumerate()
        {
            let e_ncf = p.premium - p.death_claims - p.surrender_benefits;
            let diff = (k_ncf - e_ncf).abs();
            let tol = 1e-2_f64.max(1e-3 * e_ncf.abs());
            assert!(
                diff <= tol,
                "ul_standard.toml month {m}: kernel NCF ({k_ncf:.6}) vs engine NCF ({e_ncf:.6}), diff={diff:.6} > tol={tol:.6}"
            );
        }
        let f32_rel = ((kernel_f32.gross_benefits as f64) - kernel_f64.gross_benefits).abs()
            / kernel_f64.gross_benefits.max(1.0);
        assert!(
            f32_rel < 1e-4,
            "ul_standard.toml f32 mirror vs f64 reference rel_err={f32_rel:.2e} exceeded 1e-4"
        );
    }

    #[test]
    fn real_ul_banded_toml_passes_gpu_gate_and_non_multiply_banded_routes_to_full_engine() {
        use flexible_engine::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec};

        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let toml_path = crate::alm::test_fixtures::products_dir().join("ul_banded.toml");
        let lib_path = manifest_dir.join("../data/valuation-methods/library.toml");
        let library =
            flexible_engine::valuation_method::ValuationMethodLibrary::from_file(&lib_path)
                .expect("load library.toml");
        let mut cfg = flexible_engine::product_config::ProductConfigFile::from_file(&toml_path)
            .expect("load ul_banded.toml");
        cfg.hydrate_with_library(&library).expect("hydrate");
        let mut ul = cfg
            .build(flexible_engine::product_config::PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 2_400.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .expect("build ul_banded");
        assert_eq!(
            gpu_kernel_unsupported_reason(&ul),
            None,
            "ul_banded.toml uses MultiplyBaseRate and must pass the GPU gate"
        );
        assert_eq!(
            build_gpu_banded_coi_table(Some(&ul)),
            vec![100_000.0_f32, 1.0, 500_000.0, 0.95, 0.0, 0.90]
        );

        let mut rt_banded = ul.clone();
        rt_banded.banded_coi = Some(BandedCoiSpec {
            bands: vec![
                BandedCoiBand {
                    upper_naar: Some(100_000.0),
                    rate_multiplier: 1.0,
                    rate_basis: BandedCoiRateBasis::RateTable {
                        table_name: "a_rates".to_string(),
                    },
                },
                BandedCoiBand {
                    upper_naar: None,
                    rate_multiplier: 1.0,
                    rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
                },
            ],
        });
        assert_eq!(
            gpu_kernel_unsupported_reason(&rt_banded),
            Some("non-MultiplyBaseRate banded COI schedule")
        );

        ul.banded_coi = Some(BandedCoiSpec {
            bands: vec![BandedCoiBand {
                upper_naar: None,
                rate_multiplier: 1.0,
                rate_basis: BandedCoiRateBasis::AbsoluteMonthlyPer1000 { rate: 0.25 },
            }],
        });
        assert_eq!(
            gpu_kernel_unsupported_reason(&ul),
            Some("non-MultiplyBaseRate banded COI schedule")
        );
    }

    #[test]
    fn only_vul_and_iul_shipped_products_route_to_full_engine() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let lib_path = manifest_dir.join("../data/valuation-methods/library.toml");
        let library =
            flexible_engine::valuation_method::ValuationMethodLibrary::from_file(&lib_path)
                .expect("load library.toml");

        let gpu_eligible = [
            "ul_standard.toml",
            "ul_reserve_demo.toml",
            "ul_naer_demo.toml",
            "ul_maturity_demo.toml",
            "sul_survivorship.toml",
            "ul_banded.toml",
            "gul_lifetime.toml",
            "ulsg_reserve_demo.toml",
            "ul_standard_loan.toml",
            "ul_standard_loan_advance.toml",
        ];
        for file in gpu_eligible {
            let toml_path = crate::alm::test_fixtures::products_dir().join(file);
            let mut cfg = flexible_engine::product_config::ProductConfigFile::from_file(&toml_path)
                .unwrap_or_else(|e| panic!("load {file}: {e}"));
            cfg.hydrate_with_library(&library).expect("hydrate");
            let face = if file == "sul_survivorship.toml" {
                500_000.0
            } else {
                100_000.0
            };
            let ul = cfg
                .build(flexible_engine::product_config::PolicyInputs {
                    issue_age: 40,
                    face_amount: face,
                    target_premium: 2_400.0,
                    db_option: None,
                    premium_mode: None,
                    characteristics: HashMap::new(),
                })
                .unwrap_or_else(|e| panic!("build {file}: {e}"));
            assert_eq!(
                gpu_kernel_unsupported_reason(&ul),
                None,
                "{file} must pass gpu_kernel_unsupported_reason"
            );
        }

        let full_engine_only = [
            ("vul_custom.toml", "VUL separate-account options"),
            ("iul_accumulation.toml", "IUL indexed crediting"),
        ];
        for (file, expected_reason) in full_engine_only {
            let toml_path = crate::alm::test_fixtures::products_dir().join(file);
            let mut cfg = flexible_engine::product_config::ProductConfigFile::from_file(&toml_path)
                .unwrap_or_else(|e| panic!("load {file}: {e}"));
            cfg.hydrate_with_library(&library).expect("hydrate");
            let face = if file == "sul_survivorship.toml" {
                500_000.0
            } else {
                100_000.0
            };
            let ul = cfg
                .build(flexible_engine::product_config::PolicyInputs {
                    issue_age: 40,
                    face_amount: face,
                    target_premium: 2_400.0,
                    db_option: None,
                    premium_mode: None,
                    characteristics: HashMap::new(),
                })
                .unwrap_or_else(|e| panic!("build {file}: {e}"));
            assert_eq!(
                gpu_kernel_unsupported_reason(&ul),
                Some(expected_reason),
                "{file} must route to FullEngine"
            );
        }

        // Preferred loan tiers are supported via the `PreferredLoans` GPU mechanic (#423 Phase 4).
        let mut pref_loan = UniversalLifeProduct::new("PREF_LOAN", 40, 100_000.0, 2_400.0);
        pref_loan.loan_spec = Some(flexible_engine::loans::PolicyLoanSpec {
            loan_interest_rate_monthly: 0.005,
            loan_credited_rate_monthly: 0.003,
            interest_convention: flexible_engine::product_config::LoanInterestConvention::Advance,
            preferred_loan_after_year: 10,
            preferred_interest_rate_monthly: 0.004,
            preferred_credited_rate_monthly: 0.004,
        });
        let credit_idx = pref_loan
            .cycle_steps
            .iter()
            .position(|s| *s == flexible_engine::CycleStep::CreditInterest)
            .unwrap();
        pref_loan.cycle_steps.insert(
            credit_idx + 1,
            flexible_engine::CycleStep::MaintainPolicyLoan,
        );
        assert_eq!(gpu_kernel_unsupported_reason(&pref_loan), None);
        let req = pref_loan.required_gpu_mechanics().expect("gpu eligible");
        assert!(req.contains(&actuarial_math::gpu::MechanicId::PolicyLoans));
        assert!(req.contains(&actuarial_math::gpu::MechanicId::PreferredLoans));
    }

    /// Month-by-month engine-vs-kernel cash-flow parity across ALL TEN shipped
    /// GPU-eligible UL products in `data/products/` (plus annual-mode override on
    /// `ul_standard.toml`, all 3 NAAR bands + boundary crossing on `ul_banded.toml`,
    /// adequately-funded and AV-depleting/failing `PremiumFunding` NLG on
    /// `gul_lifetime.toml` and `ulsg_reserve_demo.toml`, and unloaned, inforce-loaned,
    /// and overloan scenarios on `ul_standard_loan.toml` (`Arrears`) and
    /// `ul_standard_loan_advance.toml` (`Advance`)), building every
    /// `GpuPolicyInput` through the production snapshot builder chain
    /// (`resolve_gpu_premium_schedule` -> `build_policy_snapshot` -> `snapshot_to_gpu_input`).
    #[test]
    fn all_ten_shipped_gpu_eligible_products_match_engine_via_production_builder() {
        use actuarial_math::common::rate_table::RateTableBuilder;
        use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
        use actuarial_math::gpu::PairProjectionParams;
        use actuarial_math::gpu::aggregate::{
            project_pair_ncf_f32_shader_mirror, project_pair_ncf_f64,
        };
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use flexible_engine::reserve_recipe::ReservePremiumMode;
        use flexible_engine::types::ProjectionBasis;
        use flexible_engine::{FlexibleAssumptions, FlexibleProductEngine, PolicyOverrides};

        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let lib_path = manifest_dir.join("../data/valuation-methods/library.toml");
        let library =
            flexible_engine::valuation_method::ValuationMethodLibrary::from_file(&lib_path)
                .expect("load library.toml");

        let months = 60u32;
        let annual_q = 0.0035;
        let annual_w = 0.04;
        let annual_cr = 0.045;
        let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;

        let mort_table = MortalityTable::new(vec![annual_q; 66 * 50], 20, 85, 50, 0);
        let mort_set = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&mort_table, &[]),
        );
        let mort_gpu = vec![(1.0 - (1.0 - annual_q).powf(1.0 / 12.0)) as f32; 1440];
        let lapse_table = LapseTable::new_simple(
            vec![annual_w; 10],
            LapseMetadata::new(
                "all10_l".into(),
                "test".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            10,
        )
        .unwrap();
        let lapse_gpu = vec![(1.0 - (1.0 - annual_w).powf(1.0 / 12.0)) as f32; 120];
        let credited_rates = vec![monthly_cr as f32; months as usize];

        let mut nlg_rates = Vec::with_capacity(66 * 50);
        // Cumulative required threshold by policy year: $200 in year 1, +$2,000/yr thereafter.
        for _age in 20..=85 {
            for yr in 1..=50 {
                nlg_rates.push(200.0 + 2_000.0 * (yr - 1) as f64);
            }
        }
        let nlg_schedule = RateTableBuilder::new("nlg_req")
            .add_dimension("issue_age", 20, 85)
            .add_dimension("policy_year", 1, 50)
            .build(nlg_rates)
            .unwrap();

        #[derive(Clone, Copy)]
        struct Case<'a> {
            file: &'a str,
            label: &'a str,
            issue_age: u32,
            face: f64,
            annual_prem: f64,
            start_av: f64,
            mode_override: Option<u32>,
            loan_utilization: f64,
            use_nlg_schedule: bool,
        }
        let base_case = |file, label, issue_age, face, annual_prem, start_av| Case {
            file,
            label,
            issue_age,
            face,
            annual_prem,
            start_av,
            mode_override: None,
            loan_utilization: 0.0,
            use_nlg_schedule: false,
        };

        let cases = [
            base_case("ul_standard.toml", "std", 35, 100_000.0, 2_400.0, 10_000.0),
            Case {
                mode_override: Some(1),
                ..base_case(
                    "ul_standard.toml",
                    "annual",
                    35,
                    100_000.0,
                    2_400.0,
                    10_000.0,
                )
            },
            base_case(
                "ul_reserve_demo.toml",
                "res_demo",
                40,
                100_000.0,
                2_400.0,
                10_000.0,
            ),
            base_case(
                "ul_naer_demo.toml",
                "naer",
                40,
                100_000.0,
                2_400.0,
                10_000.0,
            ),
            base_case(
                "ul_maturity_demo.toml",
                "mat",
                40,
                100_000.0,
                2_400.0,
                10_000.0,
            ),
            base_case(
                "sul_survivorship.toml",
                "sul",
                45,
                500_000.0,
                9_600.0,
                15_000.0,
            ),
            base_case("ul_banded.toml", "band0", 35, 75_000.0, 1_800.0, 10_000.0),
            base_case("ul_banded.toml", "band1", 40, 250_000.0, 4_800.0, 15_000.0),
            base_case("ul_banded.toml", "band2", 45, 750_000.0, 12_000.0, 25_000.0),
            base_case("ul_banded.toml", "cross", 35, 115_000.0, 4_800.0, 10_000.0),
            // Family A: PremiumFunding NLG
            base_case(
                "gul_lifetime.toml",
                "gul_funded",
                45,
                250_000.0,
                3_600.0,
                12_000.0,
            ),
            Case {
                use_nlg_schedule: true,
                ..base_case(
                    "gul_lifetime.toml",
                    "gul_protect_neg_av",
                    55,
                    250_000.0,
                    2_400.0,
                    100.0,
                )
            },
            Case {
                use_nlg_schedule: true,
                ..base_case(
                    "ulsg_reserve_demo.toml",
                    "ulsg_pass",
                    45,
                    250_000.0,
                    3_000.0,
                    15_000.0,
                )
            },
            Case {
                use_nlg_schedule: true,
                ..base_case(
                    "ulsg_reserve_demo.toml",
                    "ulsg_fail",
                    45,
                    250_000.0,
                    1_200.0,
                    15_000.0,
                )
            },
            // Family B: Policy loans (Arrears & Advance)
            base_case(
                "ul_standard_loan.toml",
                "arrears_unloaned",
                40,
                100_000.0,
                2_400.0,
                15_000.0,
            ),
            Case {
                loan_utilization: 0.40,
                ..base_case(
                    "ul_standard_loan.toml",
                    "arrears_loaned",
                    40,
                    100_000.0,
                    2_400.0,
                    15_000.0,
                )
            },
            Case {
                loan_utilization: 1.05,
                ..base_case(
                    "ul_standard_loan.toml",
                    "arrears_overloan",
                    40,
                    100_000.0,
                    0.0,
                    10_000.0,
                )
            },
            base_case(
                "ul_standard_loan_advance.toml",
                "advance_unloaned",
                40,
                100_000.0,
                2_400.0,
                15_000.0,
            ),
            Case {
                loan_utilization: 0.40,
                ..base_case(
                    "ul_standard_loan_advance.toml",
                    "advance_loaned",
                    40,
                    100_000.0,
                    2_400.0,
                    15_000.0,
                )
            },
            Case {
                loan_utilization: 1.05,
                ..base_case(
                    "ul_standard_loan_advance.toml",
                    "advance_overloan",
                    40,
                    100_000.0,
                    0.0,
                    10_000.0,
                )
            },
        ];

        let engine = FlexibleProductEngine::new();
        for c in cases {
            let toml_path = crate::alm::test_fixtures::products_dir().join(c.file);
            let mut cfg = flexible_engine::product_config::ProductConfigFile::from_file(&toml_path)
                .unwrap_or_else(|e| panic!("load {}: {e}", c.file));
            cfg.hydrate_with_library(&library).expect("hydrate");
            let ul = cfg
                .build(flexible_engine::product_config::PolicyInputs {
                    issue_age: c.issue_age,
                    face_amount: c.face,
                    target_premium: c.annual_prem,
                    db_option: None,
                    premium_mode: None,
                    characteristics: HashMap::new(),
                })
                .unwrap_or_else(|e| panic!("build {}: {e}", c.file));

            assert_eq!(
                gpu_kernel_unsupported_reason(&ul),
                None,
                "{} must pass gpu_kernel_unsupported_reason",
                c.file
            );

            let overrides = PolicyOverrides {
                face_amount: c.face,
                annual_premium: c.annual_prem,
                premium_mode: c.mode_override,
                minimum_monthly_premium: None,
            };
            let mut eng_assumptions = FlexibleAssumptions::new(&mort_set, annual_cr)
                .with_lapse(&lapse_table)
                .with_loan_utilization_rate(c.loan_utilization)
                .with_max_months(months);
            if c.use_nlg_schedule {
                eng_assumptions = eng_assumptions.with_nlg_schedule(&nlg_schedule);
            }
            let eng_proj = engine
                .project_ul_with_overrides(&ul, &overrides, &eng_assumptions, c.start_av)
                .unwrap_or_else(|e| panic!("project {} ({}): {e}", c.file, c.label));

            let mut state = flexible_engine::PolicyState::from_ul_product(&ul, c.start_av);
            state.engage_enhanced_nlg(ul.nlg.as_ref());
            let entry = PolicyStateEntry {
                policy_id: format!("PARITY_{}_{}", c.file, c.label),
                product_id: ul.product_id.clone(),
                product_key: ul.product_id.clone(),
                issue_date: chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                state,
                overrides,
                vul_returns: None,
                contract: Default::default(),
            };
            let (modal_prem, prem_interval) = resolve_gpu_premium_schedule(
                &entry,
                ul.premium_mode,
                ReservePremiumMode::MatchActual,
            );
            let snap = build_policy_snapshot(
                &entry,
                Some(&ul),
                modal_prem,
                prem_interval,
                0,
                0.0,
                c.loan_utilization,
            );
            let gpu_policy =
                crate::alm::reserve_dispatch::LocalDispatcher::snapshot_to_gpu_input(&snap);

            let charge_tables = build_gpu_charge_tables(Some(&ul), ProjectionBasis::Current);
            let sc_table = build_gpu_surrender_charge_table(Some(&ul));
            let corridor_table = build_gpu_corridor_table(Some(&ul));
            let banded_coi_table = build_gpu_banded_coi_table(Some(&ul));
            let nlg_schedule_table = build_gpu_nlg_schedule_table_from_rate_table(
                Some(&ul),
                c.use_nlg_schedule.then_some(&nlg_schedule),
            );
            let coi_disc = build_gpu_coi_discount_rate_monthly(Some(&ul));

            let params = PairProjectionParams {
                mortality_table: &mort_gpu,
                aux: actuarial_math::gpu::AuxTableRefs {
                    lapse_table: &lapse_gpu,
                    surrender_charge_table: &sc_table,
                    corridor_table: &corridor_table,
                    charge_per_policy_table: &charge_tables.per_policy,
                    charge_per_unit_table: &charge_tables.per_unit,
                    premium_load_table: &charge_tables.premium_load,
                    expense_rate_av_table: &charge_tables.percent_of_av,
                    banded_coi_table: &banded_coi_table,
                    nlg_schedule_table: &nlg_schedule_table,
                    ..Default::default()
                },
                coi_discount_rate_monthly: coi_disc,
                ..Default::default()
            };

            let kernel_f64 = project_pair_ncf_f64(&gpu_policy, &credited_rates, &params);
            let kernel_f32 =
                project_pair_ncf_f32_shader_mirror(&gpu_policy, &credited_rates, &params);

            assert_eq!(
                kernel_f64.ncf.len(),
                eng_proj.periods.len(),
                "{} ({}): month count mismatch (kernel={} vs engine={})",
                c.file,
                c.label,
                kernel_f64.ncf.len(),
                eng_proj.periods.len()
            );
            for (m, (&k_ncf, p)) in kernel_f64
                .ncf
                .iter()
                .zip(eng_proj.periods.iter())
                .enumerate()
            {
                let e_ncf = p.premium + p.loan_repaid
                    - (p.death_claims - p.loan_released_at_death)
                    - (p.surrender_benefits - p.loan_released_at_surrender)
                    - (p.maturity_benefit - p.loan_released_at_maturity)
                    - p.loan_loss
                    - p.loan_advanced;
                let diff = (k_ncf - e_ncf).abs();
                let tol = 1e-2_f64.max(1e-3 * e_ncf.abs());
                assert!(
                    diff <= tol,
                    "{} ({}) month {m}: kernel NCF ({k_ncf:.6}) vs engine NCF ({e_ncf:.6}), diff={diff:.6}",
                    c.file,
                    c.label
                );
            }
            let f32_rel = ((kernel_f32.gross_benefits as f64) - kernel_f64.gross_benefits).abs()
                / kernel_f64.gross_benefits.max(1.0);
            assert!(
                f32_rel < 1e-4,
                "{} ({}): f32 mirror rel_err={f32_rel:.2e} exceeded 1e-4",
                c.file,
                c.label
            );
        }
    }

    #[test]
    fn ul_banded_toml_with_explicit_coi_table_matches_engine_month_by_month() {
        use actuarial_math::common::rate_table::RateTableBuilder;
        use actuarial_math::gpu::PairProjectionParams;
        use actuarial_math::gpu::aggregate::project_pair_ncf_f64;
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use flexible_engine::reserve_recipe::ReservePremiumMode;
        use flexible_engine::types::ProjectionBasis;
        use flexible_engine::{FlexibleAssumptions, FlexibleProductEngine, PolicyOverrides};

        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let toml_path = crate::alm::test_fixtures::products_dir().join("ul_banded.toml");
        let lib_path = manifest_dir.join("../data/valuation-methods/library.toml");
        let library =
            flexible_engine::valuation_method::ValuationMethodLibrary::from_file(&lib_path)
                .expect("load library.toml");
        let mut cfg = flexible_engine::product_config::ProductConfigFile::from_file(&toml_path)
            .expect("load ul_banded.toml");
        cfg.hydrate_with_library(&library).expect("hydrate");

        let months = 60u32;
        let issue_age = 40u32;
        let face_amount = 250_000.0;
        let annual_premium = 4_800.0;
        let start_av = 15_000.0;
        let ul = cfg
            .build(flexible_engine::product_config::PolicyInputs {
                issue_age,
                face_amount,
                target_premium: annual_premium,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .expect("build ul_banded");

        let annual_q = 0.004;
        let annual_coi_per_1000 = 8.5;
        let annual_cr = 0.045;
        let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;

        let mort_table = MortalityTable::new(vec![annual_q; 66 * 50], 20, 85, 50, 0);
        let mort_set = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&mort_table, &[]),
        );
        let coi_rate_table = RateTableBuilder::new("explicit_coi")
            .add_dimension("issue_age", 20, 85)
            .add_dimension("policy_year", 1, 50)
            .build_with_fill(annual_coi_per_1000)
            .unwrap();

        let eng_assumptions = FlexibleAssumptions::new(&mort_set, annual_cr)
            .with_coi_table(&coi_rate_table)
            .with_max_months(months);
        let engine = FlexibleProductEngine::new();
        let overrides = PolicyOverrides {
            face_amount,
            annual_premium,
            premium_mode: None,
            minimum_monthly_premium: None,
        };
        let eng_proj = engine
            .project_ul_with_overrides(&ul, &overrides, &eng_assumptions, start_av)
            .expect("engine projection");

        let mort_gpu = vec![(1.0 - (1.0 - annual_q).powf(1.0 / 12.0)) as f32; 1440];
        let monthly_coi = (ul.coi_rate_convention.to_monthly(annual_coi_per_1000) / 1000.0) as f32;
        let coi_gpu = vec![monthly_coi; 1440];

        let entry = PolicyStateEntry {
            policy_id: "BANDED_COI_TBL".to_string(),
            product_id: ul.product_id.clone(),
            product_key: ul.product_id.clone(),
            issue_date: chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            state: flexible_engine::PolicyState::from_ul_product(&ul, start_av),
            overrides,
            vul_returns: None,
            contract: Default::default(),
        };
        let (modal_prem, prem_interval) =
            resolve_gpu_premium_schedule(&entry, ul.premium_mode, ReservePremiumMode::MatchActual);
        let snap = build_policy_snapshot(&entry, Some(&ul), modal_prem, prem_interval, 0, 0.0, 0.0);
        let gpu_policy =
            crate::alm::reserve_dispatch::LocalDispatcher::snapshot_to_gpu_input(&snap);
        let charge_tables = build_gpu_charge_tables(Some(&ul), ProjectionBasis::Current);
        let sc_table = build_gpu_surrender_charge_table(Some(&ul));
        let corridor_table = build_gpu_corridor_table(Some(&ul));
        let banded_coi_table = build_gpu_banded_coi_table(Some(&ul));
        let coi_disc = build_gpu_coi_discount_rate_monthly(Some(&ul));

        let params = PairProjectionParams {
            mortality_table: &mort_gpu,
            aux: actuarial_math::gpu::AuxTableRefs {
                surrender_charge_table: &sc_table,
                corridor_table: &corridor_table,
                coi_table: &coi_gpu,
                charge_per_policy_table: &charge_tables.per_policy,
                charge_per_unit_table: &charge_tables.per_unit,
                premium_load_table: &charge_tables.premium_load,
                expense_rate_av_table: &charge_tables.percent_of_av,
                banded_coi_table: &banded_coi_table,
                ..Default::default()
            },
            coi_discount_rate_monthly: coi_disc,
            ..Default::default()
        };
        let credited_rates = vec![monthly_cr as f32; months as usize];
        let kernel_f64 = project_pair_ncf_f64(&gpu_policy, &credited_rates, &params);
        assert_eq!(kernel_f64.ncf.len(), eng_proj.periods.len());
        for (m, (&k_ncf, p)) in kernel_f64
            .ncf
            .iter()
            .zip(eng_proj.periods.iter())
            .enumerate()
        {
            let e_ncf = p.premium - p.death_claims - p.surrender_benefits;
            let diff = (k_ncf - e_ncf).abs();
            let tol = 1e-2_f64.max(1e-3 * e_ncf.abs());
            assert!(
                diff <= tol,
                "explicit coi_table month {m}: kernel NCF ({k_ncf:.6}) vs engine NCF ({e_ncf:.6}), diff={diff:.6}"
            );
        }
    }

    #[test]
    fn local_dispatcher_isolates_banded_coi_across_heterogeneous_cells() {
        use crate::alm::reserve_dispatch::{
            BatchAssumptionCell, LocalDispatcher, PolicySnapshot, partition_policies,
            populate_synthetic_asset_context,
        };

        let mort = vec![0.002_f32; 1440];
        let banded_cell = vec![100_000.0_f32, 0.25, 0.0, 2.5];
        let p0 = PolicySnapshot {
            policy_id: "UNBANDED_P0".to_string(),
            stochastic: true,
            cell_index: 0,
            input: actuarial_math::gpu::UlPolicyInputF64 {
                account_value: 25_000.0,
                face_amount: 300_000.0,
                premium_monthly: 200.0,
                attained_age_months: 55 * 12,
                remaining_months: 360,
                policy_month: 12,
                weight: 1.0,
                ..Default::default()
            },
        };
        let p1 = PolicySnapshot {
            policy_id: "BANDED_P1".to_string(),
            cell_index: 1,
            ..p0.clone()
        };
        let mut hetero = partition_policies("banded_iso", 0, &[p0.clone(), p1.clone()], 8, 100);
        populate_synthetic_asset_context(&mut hetero);
        hetero[0].params.max_months = 240;
        hetero[0].mortality_table = mort.clone();
        hetero[0].aux.banded_coi_table = Vec::new();
        hetero[0].assumption_cells = vec![
            BatchAssumptionCell {
                cell_key: "CELL_UNBANDED".to_string(),
                mortality_table: mort.clone(),
                aux: actuarial_math::gpu::AuxTableSet {
                    banded_coi_table: Vec::new(),
                    ..Default::default()
                },
                ..Default::default()
            },
            BatchAssumptionCell {
                cell_key: "CELL_BANDED".to_string(),
                mortality_table: mort,
                aux: actuarial_math::gpu::AuxTableSet {
                    banded_coi_table: banded_cell.clone(),
                    ..Default::default()
                },
                ..Default::default()
            },
        ];

        // Reverse which cell owns banded_coi_table, plus compare against both-unbanded
        // and both-banded blocks (stochastic reserves allocate by AV pro-rata, so
        // block total reserve tests cell isolation across `LocalDispatcher`).
        let mut swapped = hetero[0].clone();
        swapped.assumption_cells[0].aux.banded_coi_table = banded_cell.clone();
        swapped.assumption_cells[1].aux.banded_coi_table = Vec::new();
        swapped.aux.banded_coi_table = banded_cell.clone();

        let mut both_unbanded = hetero[0].clone();
        both_unbanded.assumption_cells[1]
            .aux
            .banded_coi_table
            .clear();

        let mut both_banded = hetero[0].clone();
        both_banded.assumption_cells[0].aux.banded_coi_table = banded_cell.clone();
        both_banded.aux.banded_coi_table = banded_cell;

        let disp = LocalDispatcher::default();
        let sum_stoch = |batches: Vec<_>| -> f64 {
            disp.dispatch(batches)[0].policy_reserves["stochastic"]
                .iter()
                .map(|(_, r)| *r)
                .sum()
        };
        let total_hetero = sum_stoch(hetero);
        let total_swapped = sum_stoch(vec![swapped]);
        let total_unbanded = sum_stoch(vec![both_unbanded]);
        let total_banded = sum_stoch(vec![both_banded]);

        assert!(
            (total_hetero - total_swapped).abs() < 1e-6,
            "swapping cell indices must leave hetero block reserve unchanged ({total_hetero} vs {total_swapped})"
        );
        assert!(
            (total_hetero - total_unbanded).abs() > 10.0,
            "hetero block ({total_hetero}) must not leak cell 0 unbanded onto cell 1 ({total_unbanded})"
        );
        assert!(
            (total_hetero - total_banded).abs() > 10.0,
            "hetero block ({total_hetero}) must not leak cell 1 banded onto cell 0 ({total_banded})"
        );
    }

    #[test]
    fn non_standard_cycle_step_order_routes_to_full_engine() {
        use flexible_engine::types::CycleStep;

        // 1. Mortality before lapse (swapped decrement order)
        let mut mort_first = UniversalLifeProduct::new("MORT_FIRST", 35, 100_000.0, 2_400.0);
        mort_first.cycle_steps = vec![
            CycleStep::ApplyPremium,
            CycleStep::DeductExpenseCharges,
            CycleStep::CalculateDeathBenefit,
            CycleStep::CalculateNAAR,
            CycleStep::DeductCOI,
            CycleStep::CreditInterest,
            CycleStep::ApplyMortality,
            CycleStep::ApplyLapse,
            CycleStep::RecordEndOfPeriod,
        ];
        assert_eq!(
            gpu_kernel_unsupported_reason(&mort_first),
            Some("non-standard cycle step order")
        );

        // 2. VUL-style interest before COI
        let mut interest_before_coi =
            UniversalLifeProduct::new("INT_BEFORE_COI", 35, 100_000.0, 2_400.0);
        interest_before_coi.cycle_steps = CycleStep::standard_vul_cycle();
        assert_eq!(
            gpu_kernel_unsupported_reason(&interest_before_coi),
            Some("non-standard cycle step order")
        );

        // 3. Withdrawals present in cycle
        let mut with_withdrawal = UniversalLifeProduct::new("WITH_WD", 35, 100_000.0, 2_400.0);
        with_withdrawal
            .cycle_steps
            .push(CycleStep::ProcessWithdrawal);
        assert_eq!(
            gpu_kernel_unsupported_reason(&with_withdrawal),
            Some("non-standard cycle step order")
        );
    }

    #[test]
    fn basic_nlg_deficit_carry_matches_engine_month_by_month() {
        use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
        use actuarial_math::gpu::aggregate::project_pair_ncf_f64;
        use actuarial_math::gpu::{GpuPolicyInput, PairProjectionParams};
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use flexible_engine::nlg::BasicNoLapseGuaranteeSpec;
        use flexible_engine::types::ProjectionBasis;
        use flexible_engine::{FlexibleAssumptions, FlexibleProductEngine};

        // Low starting AV ($100) + steep year-1 unit load ($4/K = $400/mo vs $150/mo
        // premium) drives AV deeply negative in year 1; in years 2..5 unit load drops
        // to $0 so premiums must repay the carried negative-AV deficit before AV
        // becomes positive again and generates surrender values.
        // Without basic NLG the policy terminates in month 1; with basic NLG
        // (period = 60, MMP = $150), both FlexibleProductEngine and the GPU kernel
        // carry the deficit and agree month-by-month across all 60 months.
        let months = 60u32;
        let annual_q = 0.005;
        let annual_w = 0.08;
        let annual_cr = 0.04;
        let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;

        let mort_table = MortalityTable::new(vec![annual_q; 66 * 50], 20, 85, 50, 0);
        let mort_set = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&mort_table, &[]),
        );
        let mort_gpu = vec![(1.0 - (1.0 - annual_q).powf(1.0 / 12.0)) as f32; 1440];
        let lapse_table = LapseTable::new_simple(
            vec![annual_w; 10],
            LapseMetadata::new(
                "bnlg_l".into(),
                "test".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            10,
        )
        .unwrap();
        let lapse_gpu = vec![(1.0 - (1.0 - annual_w).powf(1.0 / 12.0)) as f32; 120];

        let mut ul = UniversalLifeProduct::new("BASIC_NLG_PARITY", 40, 100_000.0, 1_800.0)
            .with_premium_mode(12)
            .with_guaranteed_rate(annual_cr)
            .with_charges(vec![
                Charge::new("unit_load", 0.0)
                    .with_frequency(ChargeFrequency::Monthly)
                    .with_basis(ChargeBasis::PerThousand)
                    .with_schedule(vec![4.0, 0.0]),
            ]);
        ul.basic_nlg = Some(BasicNoLapseGuaranteeSpec {
            period_months: 60,
            rate_table_name: None,
        });

        let engine = FlexibleProductEngine::new();
        let assumptions = FlexibleAssumptions::new(&mort_set, annual_cr)
            .with_lapse(&lapse_table)
            .with_max_months(months);
        let overrides = flexible_engine::PolicyOverrides {
            face_amount: 100_000.0,
            annual_premium: 1_800.0,
            premium_mode: Some(12),
            minimum_monthly_premium: Some(150.0),
        };
        let eng_proj = engine
            .project_ul_with_overrides(&ul, &overrides, &assumptions, 100.0)
            .unwrap();
        assert_eq!(
            eng_proj.periods.len(),
            months as usize,
            "engine must keep basic-NLG policy in force through all 60 months"
        );
        // Confirm AV genuinely went negative in year 1 and later recovered positive.
        assert!(
            eng_proj.periods[12].bom_account_value < -1_000.0,
            "year-1 AV must be deeply negative to test deficit carry (got {})",
            eng_proj.periods[12].bom_account_value
        );
        assert!(
            eng_proj.periods[59].bom_account_value > 1_000.0,
            "year-5 AV must recover positive after repaying the deficit (got {})",
            eng_proj.periods[59].bom_account_value
        );

        let charge_tables = build_gpu_charge_tables(Some(&ul), ProjectionBasis::Current);
        let credited_rates = vec![monthly_cr as f32; months as usize];
        let params = PairProjectionParams {
            mortality_table: &mort_gpu,
            aux: actuarial_math::gpu::AuxTableRefs {
                lapse_table: &lapse_gpu,
                charge_per_policy_table: &charge_tables.per_policy,
                charge_per_unit_table: &charge_tables.per_unit,
                premium_load_table: &charge_tables.premium_load,
                expense_rate_av_table: &charge_tables.percent_of_av,
                ..Default::default()
            },
            coi_discount_rate_monthly: ul.guaranteed_rate_monthly,
            ..Default::default()
        };

        let protected = GpuPolicyInput {
            account_value: 100.0,
            face_amount: 100_000.0,
            premium_monthly: 150.0,
            attained_age_months: 40 * 12,
            remaining_months: 240,
            policy_month: 0,
            weight: 1.0,
            guaranteed_rate_monthly: ul.guaranteed_rate_monthly as f32,
            basic_nlg_period_months: 60,
            basic_nlg_mmp: 150.0,
            basic_nlg_credited: 0.0,
            basic_nlg_required: 0.0,
            ..Default::default()
        };
        let unprotected = GpuPolicyInput {
            basic_nlg_period_months: 0,
            basic_nlg_mmp: 0.0,
            ..protected
        };

        let res_unprotected = project_pair_ncf_f64(&unprotected, &credited_rates, &params);
        let res_protected = project_pair_ncf_f64(&protected, &credited_rates, &params);

        assert_eq!(
            res_unprotected.ncf.len(),
            1,
            "unprotected policy must terminate in month 1 when AV goes negative"
        );
        assert_eq!(res_protected.ncf.len(), eng_proj.periods.len());
        for (m, (&k_ncf, p)) in res_protected
            .ncf
            .iter()
            .zip(eng_proj.periods.iter())
            .enumerate()
        {
            let e_ncf = p.premium - p.death_claims - p.surrender_benefits;
            let diff = (k_ncf - e_ncf).abs();
            let tol = 1e-2_f64.max(1e-3 * e_ncf.abs());
            assert!(
                diff <= tol,
                "basic_nlg deficit carry month {m}: kernel NCF ({k_ncf:.6}) vs engine NCF ({e_ncf:.6}), diff={diff:.6}"
            );
        }
    }

    #[test]
    fn resolve_gpu_premium_schedule_honors_policy_override_and_recipe_mode() {
        use flexible_engine::reserve_recipe::ReservePremiumMode;

        let ul =
            UniversalLifeProduct::new("MODE_TEST", 35, 100_000.0, 2_400.0).with_premium_mode(12);
        let state = flexible_engine::PolicyState::from_ul_product(&ul, 10_000.0);

        let make_entry = |policy_mode: Option<u32>| PolicyStateEntry {
            policy_id: "P1".into(),
            product_id: "MODE_TEST".into(),
            product_key: "MODE_TEST".into(),
            issue_date: chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            state: state.clone(),
            overrides: flexible_engine::PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 2_400.0,
                premium_mode: policy_mode,
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract: Default::default(),
        };

        // 1. Policy override (annual = 1) beats monthly (12) product default.
        let (modal, interval) =
            resolve_gpu_premium_schedule(&make_entry(Some(1)), 12, ReservePremiumMode::MatchActual);
        assert!((modal - 2_400.0).abs() < 1e-12);
        assert_eq!(interval, 12);

        // 2. Absent policy override falls back to product default (monthly = 12).
        let (modal, interval) =
            resolve_gpu_premium_schedule(&make_entry(None), 12, ReservePremiumMode::MatchActual);
        assert!((modal - 200.0).abs() < 1e-12);
        assert_eq!(interval, 1);

        // 3. Recipe `ReservePremiumMode::Annual` overrides a monthly policy to annual.
        let (modal, interval) =
            resolve_gpu_premium_schedule(&make_entry(Some(12)), 12, ReservePremiumMode::Annual);
        assert!((modal - 2_400.0).abs() < 1e-12);
        assert_eq!(interval, 12);
    }

    #[test]
    fn unsupported_mechanics_route_to_full_engine() {
        let flat_sc = UniversalLifeProduct::new("FLAT_SC", 35, 100_000.0, 200.0)
            .with_surrender_schedule(SurrenderChargeSchedule::flat(vec![1000.0, 500.0]));
        assert_eq!(
            gpu_kernel_unsupported_reason(&flat_sc),
            Some("flat-dollar surrender charge schedule")
        );

        let annual_chg =
            UniversalLifeProduct::new("ANN_CHG", 35, 100_000.0, 200.0).with_charges(vec![
                Charge::new("annual_fee", 120.0)
                    .with_frequency(ChargeFrequency::Annual)
                    .with_basis(ChargeBasis::Flat),
            ]);
        assert_eq!(
            gpu_kernel_unsupported_reason(&annual_chg),
            None,
            "annual-frequency charges are now supported by the GPU kernel"
        );

        let opt_c = UniversalLifeProduct::new("OPT_C", 35, 100_000.0, 200.0)
            .with_db_option(flexible_engine::DeathBenefitOption::ReturnOfPremiumC);
        assert_eq!(
            gpu_kernel_unsupported_reason(&opt_c),
            Some("ReturnOfPremium (Option C) death benefit")
        );

        // Level monthly charges + percentage surrender schedule is supported.
        let level_ok = UniversalLifeProduct::new("LEVEL_OK", 35, 100_000.0, 200.0)
            .with_surrender_schedule(SurrenderChargeSchedule::percentage(vec![0.10, 0.05]))
            .with_charges(vec![
                Charge::new("admin", 10.0)
                    .with_frequency(ChargeFrequency::Monthly)
                    .with_basis(ChargeBasis::Flat),
            ]);
        assert_eq!(gpu_kernel_unsupported_reason(&level_ok), None);
    }

    #[test]
    fn production_snapshot_builder_has_zero_one_month_shift_on_surrender_and_lapse() {
        // PolicyState starts at 1-based policy_month = 1 (Year 1 = months 1..=12,
        // Year 2 = months 13..=24). The GPU kernel indexes lapse_table and
        // surrender_charge_table at 0-based `policy_month + m`. Verify that
        // `build_policy_snapshot` converts 1-based → 0-based so policy month 12
        // reads the Year 1 rate (index 11), NOT Year 2 (index 12).
        let ul = UniversalLifeProduct::new("SHIFT_TEST", 35, 100_000.0, 200.0)
            .with_surrender_schedule(SurrenderChargeSchedule::percentage(vec![0.10, 0.05]));
        let sc_table = build_gpu_surrender_charge_table(Some(&ul));

        let state = flexible_engine::PolicyState::from_ul_product(&ul, 10_000.0);
        assert_eq!(state.policy_month, 1);

        let make_entry = |pm: u32| {
            let mut s = state.clone();
            s.policy_month = pm;
            PolicyStateEntry {
                policy_id: format!("P_{pm}"),
                product_id: "SHIFT_TEST".into(),
                product_key: "SHIFT_TEST".into(),
                issue_date: chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                state: s,
                overrides: flexible_engine::PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: 2_400.0,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: Default::default(),
            }
        };

        // Month 1 (Year 1) -> index 0 -> 10%
        let snap1 = build_policy_snapshot(&make_entry(1), Some(&ul), 200.0, 1, 0, 0.0, 0.0);
        assert_eq!(snap1.input.policy_month, 0);
        assert!((sc_table[snap1.input.policy_month as usize] - 0.10).abs() < 1e-6);

        // Month 12 (last month of Year 1) -> index 11 -> STILL 10% (no 1-month shift!)
        let snap12 = build_policy_snapshot(&make_entry(12), Some(&ul), 200.0, 1, 0, 0.0, 0.0);
        assert_eq!(snap12.input.policy_month, 11);
        assert!((sc_table[snap12.input.policy_month as usize] - 0.10).abs() < 1e-6);

        // Month 13 (first month of Year 2) -> index 12 -> 5%
        let snap13 = build_policy_snapshot(&make_entry(13), Some(&ul), 200.0, 1, 0, 0.0, 0.0);
        assert_eq!(snap13.input.policy_month, 12);
        assert!((sc_table[snap13.input.policy_month as usize] - 0.05).abs() < 1e-6);

        // Month 24 (last month of Year 2) -> index 23 -> STILL 5%
        let snap24 = build_policy_snapshot(&make_entry(24), Some(&ul), 200.0, 1, 0, 0.0, 0.0);
        assert_eq!(snap24.input.policy_month, 23);
        assert!((sc_table[snap24.input.policy_month as usize] - 0.05).abs() < 1e-6);

        // Month 25 (past end of 2-year schedule) -> index 24 -> 0.0% runoff sentinel
        let snap25 = build_policy_snapshot(&make_entry(25), Some(&ul), 200.0, 1, 0, 0.0, 0.0);
        assert_eq!(snap25.input.policy_month, 24);
        assert_eq!(sc_table[snap25.input.policy_month as usize], 0.0);
    }

    #[test]
    fn build_policy_snapshot_preserves_midstream_loan_and_nlg_state() {
        use flexible_engine::loans::{LoanState, PolicyLoanSpec};
        use flexible_engine::nlg::{BasicNlgState, NlgType, NoLapseGuaranteeSpec};
        use flexible_engine::product_config::{LoanInterestConvention, NlgTestFrequency};

        let mut ul = UniversalLifeProduct::new("MIDSTREAM_SNAP", 40, 100_000.0, 2_400.0);
        ul.loan_spec = Some(PolicyLoanSpec {
            loan_interest_rate_monthly: 0.005,
            loan_credited_rate_monthly: 0.003,
            interest_convention: LoanInterestConvention::Arrears,
            preferred_loan_after_year: 0,
            preferred_interest_rate_monthly: 0.0,
            preferred_credited_rate_monthly: 0.0,
        });
        ul.nlg = Some(NoLapseGuaranteeSpec {
            enabled: true,
            nlg_type: NlgType::PremiumFunding,
            catch_up_allowed: false,
            test_frequency: NlgTestFrequency::PremiumDate,
            accumulate_with_interest: true,
            accumulation_rate_monthly: 0.0025,
            schedule_table_name: "sched".to_string(),
            shadow_accounts: Vec::new(),
            cg_buckets: None,
            guarantee_months: Some(240),
        });

        let mut state = flexible_engine::PolicyState::from_ul_product(&ul, 25_000.0);
        state.policy_month = 18;
        state.loan_state = Some(LoanState {
            loan_balance: 4_200.0,
            accrued_interest: 105.0,
            loaned_av: 4_200.0,
            overloan: false,
        });
        state.nlg_accumulated_value = 3_600.0;
        state.nlg_active = true;
        state.nlg_ever_failed = true;
        state.basic_nlg = Some(BasicNlgState {
            period_months: 60,
            minimum_monthly_premium: 150.0,
            credited: 2_500.0,
            required: 2_700.0,
            loan_at_start: 1_000.0,
            in_period: true,
        });

        let entry = PolicyStateEntry {
            policy_id: "MID_1".into(),
            product_id: ul.product_id.clone(),
            product_key: ul.product_id.clone(),
            issue_date: chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            state,
            overrides: flexible_engine::PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 2_400.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract: Default::default(),
        };

        let snap = build_policy_snapshot(&entry, Some(&ul), 200.0, 1, 0, 0.0, 0.35);
        assert_eq!(snap.input.has_nlg, 2);
        assert!((snap.input.nlg_accum_value - 3_600.0).abs() < 1e-12);
        assert!((snap.input.nlg_accum_rate_monthly - 0.0025).abs() < 1e-12);
        assert_eq!(snap.input.nlg_guarantee_months, 240);
        // bit 0 (active=1) | bit 1 (ever_failed=2) | bit 3 (PremiumDate=8) = 11
        assert_eq!(snap.input.nlg_flags, 1 | 2 | 8);
        assert_eq!(snap.input.loan_mode, 2);
        assert!((snap.input.loan_balance - 4_200.0).abs() < 1e-12);
        assert!((snap.input.loan_accrued_interest - 105.0).abs() < 1e-12);
        assert!((snap.input.loaned_av - 4_200.0).abs() < 1e-12);
        assert!((snap.input.loan_credited_rate_monthly - 0.003).abs() < 1e-12);
        assert!((snap.input.loan_utilization_rate - 0.35).abs() < 1e-12);
        assert!((snap.input.basic_nlg_credited - 3_500.0).abs() < 1e-12);

        let gpu = crate::alm::reserve_dispatch::LocalDispatcher::snapshot_to_gpu_input(&snap);
        assert_eq!(gpu.has_nlg, 2);
        assert_eq!(gpu.loan_mode, 2);
        assert_eq!(gpu.nlg_flags, 1 | 2 | 8);
        assert!((gpu.loan_accrued_interest - 105.0).abs() < 1e-5);
        assert!((gpu.loan_utilization_rate - 0.35).abs() < 1e-6);
    }

    #[test]
    fn orchestrator_caches_gpu_table_set_across_firings_and_clears_on_reset() {
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use flexible_engine::{FlexibleAssumptions, InnerLoopFrequency, InnerLoopValuation};

        let ul = UniversalLifeProduct::new("CACHE_UL", 40, 100_000.0, 2_400.0)
            .with_surrender_schedule(SurrenderChargeSchedule::percentage(vec![0.10, 0.05]));
        let mut products = HashMap::new();
        products.insert(
            ul.product_id.clone(),
            Arc::new(crate::alm::BlockProduct::UniversalLife(ul.clone())),
        );
        let orch = AlmOrchestrator::new(products);

        let mort_table = MortalityTable::new(vec![0.003; 66 * 50], 20, 85, 50, 0);
        let mort_set = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&mort_table, &[]),
        );
        let assumptions = FlexibleAssumptions::new(&mort_set, 0.04);
        let valuation = InnerLoopValuation {
            basis_name: "statutory".to_string(),
            assumptions,
            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        };
        let mut configs = HashMap::new();
        configs.insert(
            ul.product_id.clone(),
            InnerLoopConfig {
                valuations: vec![valuation],
                frequency: InnerLoopFrequency::Monthly,
                stochastic: None,
            },
        );

        let entry = PolicyStateEntry {
            policy_id: "P_CACHE".into(),
            product_id: ul.product_id.clone(),
            product_key: ul.product_id.clone(),
            issue_date: chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            state: flexible_engine::PolicyState::from_ul_product(&ul, 10_000.0),
            overrides: flexible_engine::PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 2_400.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract: Default::default(),
        };

        let mut bounds = UlCellHorizonBounds::default();
        bounds.extend_with_policy(&entry, ul.maturity_age, 120);
        let (h1, ts1) = orch
            .get_or_build_gpu_table_set(&[&entry], &[bounds], &configs, "statutory")
            .unwrap();
        let (h2, ts2) = orch
            .get_or_build_gpu_table_set(&[&entry], &[bounds], &configs, "statutory")
            .unwrap();
        assert_eq!(h1, h2);
        assert!(
            Arc::ptr_eq(&ts1, &ts2),
            "subsequent firings must reuse cached Arc<TableSet> without rebuilding"
        );
        assert!(!ts1.is_empty());

        orch.reset_run_state();
        let (h3, ts3) = orch
            .get_or_build_gpu_table_set(&[&entry], &[bounds], &configs, "statutory")
            .unwrap();
        assert_eq!(h1, h3);
        assert!(
            !Arc::ptr_eq(&ts1, &ts3),
            "reset_run_state must clear cached GPU table sets"
        );
    }

    #[test]
    fn dispatch_stochastic_reserves_values_all_configured_bases_not_just_first() {
        use crate::alm::reserve_dispatch::{BatchResult, ReserveBatch, ReserveDispatcher};
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use std::sync::Mutex;

        struct CaptureDispatcher {
            seen: Mutex<Vec<(String, f64, f32)>>,
        }
        impl ReserveDispatcher for CaptureDispatcher {
            fn dispatch(&self, batches: Vec<ReserveBatch>) -> Vec<BatchResult> {
                batches
                    .into_iter()
                    .map(|b| {
                        let mort_age40 = b
                            .resolved_tables
                            .as_ref()
                            .map(|ts| ts.mortality_table[40 * 12])
                            .unwrap_or(0.0);
                        self.seen.lock().unwrap().push((
                            b.batch_id.clone(),
                            b.params.discount_rate_annual,
                            mort_age40,
                        ));
                        let reserve_val = b.params.discount_rate_annual * 100_000.0;
                        let shares: Vec<(String, f64)> = b
                            .policies
                            .iter()
                            .map(|p| (p.policy_id.clone(), reserve_val))
                            .collect();
                        let mut policy_reserves = HashMap::new();
                        policy_reserves.insert("stochastic".to_string(), shares);
                        BatchResult {
                            batch_id: b.batch_id,
                            policy_reserves,
                            elapsed: std::time::Duration::from_millis(1),
                            used_gpu: false,
                            gpu_execution: None,
                            worker_id: "capture".into(),
                            model_tier: actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel,
                            protocol_version:
                                super::super::reserve_dispatch::RESERVE_BATCH_PROTOCOL_VERSION,
                            kernel_id: b.kernel_id,
                            schema_fingerprint: b.schema_fingerprint,
                            provenance: Some(actuarial_math::gpvad::AggregateReserveProvenance {
                                regulatory_basis: "vm20".into(),
                                starting_asset_basis: "explicit".into(),
                                starting_assets: 0.0,
                                discount_path_source: "scenario".into(),
                                cash_flow_timing: "beginning_of_month".into(),
                                cte_level: 0.70,
                                num_scenarios: 2,
                                allocation_basis: "account_value".into(),
                                num_tiles: 1,
                                accumulation_mode:
                                    actuarial_math::gpvad::AccumulationMode::ExactCpuF64,
                                post_cte_adjustment: 0.0,
                                earned_rate_source: None,
                                model_tier:
                                    actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel,
                            }),
                            ul_greeks: None,
                            ul_greeks_error: None,
                        }
                    })
                    .collect()
            }
            fn name(&self) -> &str {
                "capture"
            }
            fn has_gpu(&self) -> bool {
                false
            }
        }

        let flat_mort = |q: f64| {
            let t = MortalityTable::new(vec![q; 66 * 100], 20, 85, 100, 0);
            MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
                &t,
                &[],
            ))
        };
        let mort_be = flat_mort(0.002);
        let mort_stat = flat_mort(0.008);

        let ul = UniversalLifeProduct::new("UL_MULTI_BASIS", 40, 100_000.0, 2_400.0);
        let mut products = HashMap::new();
        products.insert(
            ul.product_id.clone(),
            Arc::new(super::super::BlockProduct::UniversalLife(ul.clone())),
        );
        let orch = AlmOrchestrator::new(products);

        let val_be = InnerLoopValuation {
            basis_name: "best_estimate".into(),
            assumptions: FlexibleAssumptions::new(&mort_be, 0.05),
            reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: true,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        };
        let val_stat = InnerLoopValuation {
            basis_name: "statutory".into(),
            assumptions: FlexibleAssumptions::new(&mort_stat, 0.03),
            reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: true,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        };
        let mut configs = HashMap::new();
        configs.insert(
            ul.product_id.clone(),
            InnerLoopConfig {
                valuations: vec![val_be, val_stat],
                frequency: flexible_engine::InnerLoopFrequency::Annual,
                stochastic: Some(flexible_engine::StochasticInnerConfig {
                    num_scenarios: 4,
                    seed: 7,
                    cte_level: 0.70,
                    scenario_template:
                        actuarial_math::scenario::ScenarioConfig::goes_style_prescribed(),
                }),
            },
        );

        let entry = PolicyStateEntry {
            policy_id: "P_MB".into(),
            product_id: ul.product_id.clone(),
            product_key: ul.product_id.clone(),
            issue_date: chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            state: flexible_engine::PolicyState::from_ul_product(&ul, 10_000.0),
            overrides: flexible_engine::PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 2_400.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract: Default::default(),
        };

        let dispatcher = CaptureDispatcher {
            seen: Mutex::new(Vec::new()),
        };
        let collector = DiagnosticCollector::new();
        let econ = super::super::MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: Some([0.02, 0.02, 0.01]),
            derived: Vec::new(),
            equity_return: None,
        };
        let economic_scenario = super::super::EconomicScenario {
            months: vec![econ.clone()],
        };
        let portfolio = AssetPortfolio::new(0.0);
        let outer_assumptions = HashMap::new();
        let reserve_ctx = ReserveComputeContext {
            econ: &econ,
            economic_scenario: &economic_scenario,
            asset_portfolio: &portfolio,
            credited_rate_history: &[],
            earned_rate_history: &[],
            current_credited_rate: 0.04,
            initializers: None,
            assumptions_by_product: &outer_assumptions,
            credited_rate_strategies: None,
        };
        let mut total_reserves = HashMap::new();
        let outcome = orch.dispatch_stochastic_reserves(
            &dispatcher,
            &[entry],
            0,
            chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            &configs,
            "blk",
            &collector,
            &reserve_ctx,
            &mut total_reserves,
        );

        assert!(outcome.dispatched_ids.contains("P_MB"));
        assert!(outcome.gpu_bases.contains("best_estimate"));
        assert!(outcome.gpu_bases.contains("statutory"));
        assert_eq!(
            outcome.carry_seeds.len(),
            2,
            "every dispatched UL basis must emit a carry seed"
        );
        let seen = dispatcher.seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "must dispatch one batch per valuation basis");
        assert!(seen[0].0.contains("best_estimate"));
        assert!((seen[0].1 - 0.05).abs() < 1e-12);
        assert!(seen[1].0.contains("statutory"));
        assert!((seen[1].1 - 0.03).abs() < 1e-12);
        assert!(
            seen[1].2 > seen[0].2 * 3.0,
            "statutory batch must carry statutory mortality ({}), not best_estimate ({})",
            seen[1].2,
            seen[0].2
        );
        assert!((total_reserves["best_estimate"] - 5_000.0).abs() < 1e-9);
        assert!((total_reserves["statutory"] - 3_000.0).abs() < 1e-9);
        let prov = orch
            .stochastic_reserve_provenance()
            .expect("provenance lock");
        assert!(prov.contains_key("blk_m0_best_estimate_stoch"));
        assert!(prov.contains_key("blk_m0_statutory_stoch"));
    }

    #[test]
    fn gpu_allow_list_rejects_withdrawals_and_active_enforce_tax_limits() {
        let mut with_wd = UniversalLifeProduct::new("WD", 40, 100_000.0, 2_400.0);
        with_wd.withdrawal_spec = Some(flexible_engine::loans::WithdrawalSpec {
            free_withdrawal_pct: 0.10,
            fee_per_withdrawal: 25.0,
            available_after_year: 1,
            min_remaining_face: 50_000.0,
        });
        assert_eq!(
            gpu_kernel_unsupported_reason(&with_wd),
            Some("partial withdrawal specification")
        );

        let mut with_tax = UniversalLifeProduct::new("TAX", 40, 100_000.0, 2_400.0);
        with_tax.tax_qualification = Some(flexible_engine::tax7702::TaxQualificationSpec {
            test: flexible_engine::tax7702::TaxQualificationTest::GPT,
            statutory_interest_rate: 0.04,
            mortality_basis: "2001_CSO".into(),
        });
        // `standard_ul_cycle()` includes `EnforceTaxLimits`, which enforces
        // GPT premium caps/refunds once `tax_qualification` is GPT.
        assert_eq!(
            gpu_kernel_unsupported_reason(&with_tax),
            Some("IRC 7702 GPT premium cap")
        );
    }

    #[test]
    fn ul_stochastic_carry_preserves_reserves_movements_and_model_tier_across_firings() {
        use crate::alm::asset_model::{AssetModel, SimpleAssetModel};
        use crate::alm::credited_rate::{CreditedRateStrategy, PriorMonthEarned};
        use crate::alm::reserve_dispatch::LocalDispatcher;
        use crate::alm::{
            AlmParallelConfig, AlmRunConfig, BlockProduct, BlockState, ContractState,
            EconomicScenario, MonthlyEconomicData,
        };
        use crate::clickhouse_client::build_block_reserve_rows;
        use actuarial_math::gpvad::ReserveModelTier;
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use actuarial_math::scenario::ScenarioConfig;
        use flexible_engine::InnerLoopFrequency;
        use flexible_engine::PolicyOverrides;
        use std::collections::BTreeMap;

        let ul = UniversalLifeProduct::new("UL_CARRY", 45, 250_000.0, 2_400.0);
        let mort_table = MortalityTable::new(vec![0.015; 66 * 100], 20, 85, 100, 0);
        let mort_set = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&mort_table, &[]),
        );
        let outer_assumptions = FlexibleAssumptions::new(&mort_set, 0.03)
            .with_discount_rate(0.04)
            .with_max_months(24);
        let stat_assumptions = FlexibleAssumptions::new(&mort_set, 0.03)
            .with_discount_rate(0.035)
            .with_max_months(24);
        let be_assumptions = FlexibleAssumptions::new(&mort_set, 0.03)
            .with_discount_rate(0.045)
            .with_max_months(24);

        let scenario_template = ScenarioConfig {
            num_scenarios: 4,
            projection_months: 12,
            seed: 901,
            ..ScenarioConfig::goes_style_prescribed()
        };
        let economic_scenario = EconomicScenario {
            months: (0..=5)
                .map(|m| MonthlyEconomicData {
                    month: m,
                    risk_free_rate: 0.03,
                    credit_spread: 0.005,
                    yield_curve: None,
                    factor_values: Some([0.02, 0.025, 0.03]),
                    derived: Vec::new(),
                    equity_return: None,
                })
                .collect(),
        };

        let build_block = || {
            let mut s0 = PolicyState::with_details(25_000.0, 250_000.0, 45);
            s0.inforce = 0.85;
            let mut s1 = PolicyState::with_details(40_000.0, 250_000.0, 45);
            s1.inforce = 0.60;
            let policies = vec![
                PolicyStateEntry {
                    policy_id: "UL_P0".into(),
                    product_id: "UL_CARRY".into(),
                    product_key: "UL_CARRY".into(),
                    state: s0,
                    issue_date: NaiveDate::from_ymd_opt(2025, 1, 15).unwrap(),
                    overrides: PolicyOverrides {
                        face_amount: 250_000.0,
                        annual_premium: 2_400.0,
                        premium_mode: Some(12),
                        minimum_monthly_premium: None,
                    },
                    vul_returns: None,
                    contract: ContractState::default(),
                },
                PolicyStateEntry {
                    policy_id: "UL_P1".into(),
                    product_id: "UL_CARRY".into(),
                    product_key: "UL_CARRY".into(),
                    state: s1,
                    issue_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                    overrides: PolicyOverrides {
                        face_amount: 250_000.0,
                        annual_premium: 2_400.0,
                        premium_mode: Some(12),
                        minimum_monthly_premium: None,
                    },
                    vul_returns: None,
                    contract: ContractState::default(),
                },
            ];
            BlockState {
                block_id: "UL_BLK".into(),
                asset_portfolio: AssetPortfolio::new(100_000.0),
                policies,
                credited_rates: BTreeMap::new(),
                earned_rate_history: Vec::new(),
                credited_rate_history: Vec::new(),
                credited_rate_histories: BTreeMap::new(),
                dividend_scales: Default::default(),
                month_results: Vec::new(),
            }
        };

        let products: HashMap<String, Arc<BlockProduct>> =
            HashMap::from([("UL_CARRY".into(), Arc::new(BlockProduct::UniversalLife(ul)))]);
        let asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::from([(
            "UL_BLK".into(),
            Box::new(SimpleAssetModel) as Box<dyn AssetModel>,
        )]);
        let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::from([(
            "UL_BLK".into(),
            Box::new(PriorMonthEarned) as Box<dyn CreditedRateStrategy>,
        )]);
        let assump_map = HashMap::from([("UL_CARRY".into(), outer_assumptions)]);
        let inner_cfgs = HashMap::from([(
            "UL_CARRY".into(),
            InnerLoopConfig {
                valuations: vec![
                    InnerLoopValuation {
                        basis_name: "statutory".into(),
                        assumptions: stat_assumptions,
                        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                        premium_per_payment: Some(200.0),
                        floor_at_zero: true,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    },
                    InnerLoopValuation {
                        basis_name: "best_estimate".into(),
                        assumptions: be_assumptions,
                        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                        premium_per_payment: Some(200.0),
                        floor_at_zero: true,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    },
                ],
                frequency: InnerLoopFrequency::quarterly(4),
                stochastic: Some(flexible_engine::StochasticInnerConfig {
                    num_scenarios: 4,
                    cte_level: 0.70,
                    scenario_template,
                    seed: 901,
                }),
            },
        )]);

        let config = AlmRunConfig {
            projection_months: 4,
            seed_credited_rate: 0.03,
            economic_scenario,
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        };

        let run_case = |use_dispatcher: bool, parallel: AlmParallelConfig| {
            let mut orch = AlmOrchestrator::with_parallel_config(products.clone(), parallel);
            if use_dispatcher {
                let mut disp = LocalDispatcher::with_worker_id("test-ul-carry");
                disp.use_gpu = false;
                orch = orch.with_reserve_dispatcher(Arc::new(disp));
            }
            let mut blocks = vec![build_block()];
            orch.run(
                &mut blocks,
                &config,
                &asset_models,
                &strategies,
                &assump_map,
                Some(&inner_cfgs),
                None,
            )
        };

        let par_cfg = AlmParallelConfig {
            policy_parallel_threshold: 1,
            block_parallel_threshold: 1,
        };
        let full_seq = run_case(false, AlmParallelConfig::sequential());
        let full_par = run_case(false, par_cfg.clone());
        let kern_seq = run_case(true, AlmParallelConfig::sequential());
        let kern_par = run_case(true, par_cfg);

        for (label, res, par_res, expected_tier, expected_ch_tier) in [
            (
                "FullEngine",
                &full_seq,
                &full_par,
                ReserveModelTier::FullEngine,
                "full_engine",
            ),
            (
                "SimplifiedKernel",
                &kern_seq,
                &kern_par,
                ReserveModelTier::SimplifiedKernel,
                "simplified_kernel",
            ),
        ] {
            let missing_diags: Vec<_> = res
                .diagnostics
                .iter()
                .filter(|d| {
                    d.message
                        .contains("stochastic_reserve_completeness_missing")
                })
                .collect();
            assert!(
                missing_diags.is_empty(),
                "{label}: unexpected completeness diagnostics across firing+carry months: {missing_diags:?}"
            );

            let months = &res.block_results["UL_BLK"];
            let par_months = &par_res.block_results["UL_BLK"];
            assert_eq!(months.len(), 5);

            for basis in ["statutory", "best_estimate"] {
                let mut prev_total = 0.0;
                for m in 0..5 {
                    let is_firing = m == 0 || m == 3;
                    let total = months[m]
                        .total_reserves
                        .get(basis)
                        .copied()
                        .unwrap_or_else(|| panic!("{label} m={m} missing basis {basis}"));
                    assert!(
                        total.is_finite() && total > 0.0,
                        "{label} m={m} basis={basis} reserve must stay positive on firing & carry months, got {total}"
                    );
                    let mv = months[m]
                        .reserve_movements
                        .get(basis)
                        .unwrap_or_else(|| panic!("{label} m={m} missing movement for {basis}"));
                    if is_firing {
                        assert_eq!(mv.fired, 2, "{label} m={m} basis={basis} fired count");
                        assert_eq!(mv.carried_flat, 0);
                    } else {
                        assert_eq!(mv.fired, 0, "{label} m={m} basis={basis} fired count");
                        assert_eq!(
                            mv.carried_flat, 2,
                            "{label} m={m} basis={basis} carried_flat count"
                        );
                    }
                    assert_eq!(
                        mv.model_tier, expected_tier,
                        "{label} m={m} basis={basis} model_tier mismatch"
                    );
                    let delta = total - prev_total;
                    assert!(
                        (mv.total() - delta).abs() < 1e-6,
                        "{label} m={m} basis={basis}: movement {} != reserve delta {} (prev={prev_total}, curr={total})",
                        mv.total(),
                        delta
                    );

                    // ClickHouse `block_reserve_monthly` row serialization must stamp truthful tier & source.
                    let ch_rows = build_block_reserve_rows(
                        uuid::Uuid::nil(),
                        "UL_BLK",
                        m as u32,
                        &months[m].total_reserves,
                        &months[m].reserve_movements,
                    );
                    let ch_row = ch_rows
                        .iter()
                        .find(|r| r.basis_name == basis)
                        .expect("ClickHouse row for basis");
                    assert_eq!(
                        ch_row.model_tier, expected_ch_tier,
                        "{label} m={m} basis={basis} ClickHouse model_tier"
                    );
                    assert_eq!(
                        ch_row.source,
                        if is_firing { "fired" } else { "carried_flat" },
                        "{label} m={m} basis={basis} ClickHouse source"
                    );

                    // Sequential vs parallel bit-identical parity across firing and carried months.
                    assert_eq!(
                        total.to_bits(),
                        par_months[m].total_reserves[basis].to_bits(),
                        "{label} m={m} basis={basis} seq vs par reserve mismatch"
                    );
                    assert_eq!(
                        mv, &par_months[m].reserve_movements[basis],
                        "{label} m={m} basis={basis} seq vs par movement mismatch"
                    );

                    prev_total = total;
                }
            }
        }
    }

    #[test]
    fn ul_stochastic_incomplete_dispatch_leaves_no_partial_carry_and_falls_back_to_full_engine() {
        use crate::alm::asset_model::{AssetModel, SimpleAssetModel};
        use crate::alm::credited_rate::{CreditedRateStrategy, PriorMonthEarned};
        use crate::alm::reserve_dispatch::{BatchResult, ReserveBatch, ReserveDispatcher};
        use crate::alm::{
            AlmParallelConfig, AlmRunConfig, BlockProduct, BlockState, ContractState,
            EconomicScenario, MonthlyEconomicData,
        };
        use actuarial_math::gpvad::ReserveModelTier;
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use actuarial_math::scenario::ScenarioConfig;
        use flexible_engine::InnerLoopFrequency;
        use flexible_engine::PolicyOverrides;
        use std::collections::BTreeMap;

        /// Returns reserves only for `statutory`, omitting `best_estimate` to force `!all_complete`.
        struct PartialDispatcher;
        impl ReserveDispatcher for PartialDispatcher {
            fn dispatch(&self, batches: Vec<ReserveBatch>) -> Vec<BatchResult> {
                batches
                    .into_iter()
                    .map(|b| {
                        let mut policy_reserves = HashMap::new();
                        let has_statutory = b.batch_id.contains("statutory");
                        if has_statutory {
                            let shares: Vec<(String, f64)> = b
                                .policies
                                .iter()
                                .map(|p| (p.policy_id.clone(), 9_999.0))
                                .collect();
                            policy_reserves.insert("stochastic".into(), shares);
                        }
                        BatchResult {
                            batch_id: b.batch_id,
                            policy_reserves,
                            elapsed: std::time::Duration::from_millis(1),
                            used_gpu: false,
                            gpu_execution: None,
                            worker_id: "partial".into(),
                            model_tier: ReserveModelTier::SimplifiedKernel,
                            protocol_version:
                                super::super::reserve_dispatch::RESERVE_BATCH_PROTOCOL_VERSION,
                            kernel_id: b.kernel_id,
                            schema_fingerprint: b.schema_fingerprint,
                            provenance: has_statutory.then(|| {
                                actuarial_math::gpvad::AggregateReserveProvenance {
                                    regulatory_basis: "vm20".into(),
                                    starting_asset_basis: "explicit".into(),
                                    starting_assets: 50_000.0,
                                    discount_path_source: "scenario".into(),
                                    cash_flow_timing: "beginning_of_month".into(),
                                    cte_level: 0.70,
                                    num_scenarios: 4,
                                    allocation_basis: "account_value".into(),
                                    num_tiles: 1,
                                    accumulation_mode:
                                        actuarial_math::gpvad::AccumulationMode::ExactCpuF64,
                                    post_cte_adjustment: 0.0,
                                    earned_rate_source: None,
                                    model_tier: ReserveModelTier::SimplifiedKernel,
                                }
                            }),
                            ul_greeks: None,
                            ul_greeks_error: None,
                        }
                    })
                    .collect()
            }
            fn name(&self) -> &str {
                "partial-test"
            }
            fn has_gpu(&self) -> bool {
                false
            }
        }

        let ul = UniversalLifeProduct::new("UL_PARTIAL", 45, 250_000.0, 2_400.0);
        let mort_table = MortalityTable::new(vec![0.015; 66 * 100], 20, 85, 100, 0);
        let mort_set = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&mort_table, &[]),
        );
        let outer_assumptions = FlexibleAssumptions::new(&mort_set, 0.03)
            .with_discount_rate(0.04)
            .with_max_months(24);
        let stat_assumptions = FlexibleAssumptions::new(&mort_set, 0.03)
            .with_discount_rate(0.035)
            .with_max_months(24);
        let be_assumptions = FlexibleAssumptions::new(&mort_set, 0.03)
            .with_discount_rate(0.045)
            .with_max_months(24);
        let scenario_template = ScenarioConfig {
            num_scenarios: 4,
            projection_months: 12,
            seed: 902,
            ..ScenarioConfig::goes_style_prescribed()
        };
        let economic_scenario = EconomicScenario {
            months: (0..=2)
                .map(|m| MonthlyEconomicData {
                    month: m,
                    risk_free_rate: 0.03,
                    credit_spread: 0.005,
                    yield_curve: None,
                    factor_values: Some([0.02, 0.025, 0.03]),
                    derived: Vec::new(),
                    equity_return: None,
                })
                .collect(),
        };

        let state = PolicyState::with_details(25_000.0, 250_000.0, 45);
        let mut blocks = vec![BlockState {
            block_id: "UL_PARTIAL_BLK".into(),
            asset_portfolio: AssetPortfolio::new(50_000.0),
            policies: vec![PolicyStateEntry {
                policy_id: "UL_PP0".into(),
                product_id: "UL_PARTIAL".into(),
                product_key: "UL_PARTIAL".into(),
                state,
                issue_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                overrides: PolicyOverrides {
                    face_amount: 250_000.0,
                    annual_premium: 2_400.0,
                    premium_mode: Some(12),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: ContractState::default(),
            }],
            credited_rates: BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        }];
        let products = HashMap::from([(
            "UL_PARTIAL".into(),
            Arc::new(BlockProduct::UniversalLife(ul)),
        )]);
        let asset_models = HashMap::from([(
            "UL_PARTIAL_BLK".into(),
            Box::new(SimpleAssetModel) as Box<dyn AssetModel>,
        )]);
        let strategies = HashMap::from([(
            "UL_PARTIAL_BLK".into(),
            Box::new(PriorMonthEarned) as Box<dyn CreditedRateStrategy>,
        )]);
        let assump_map = HashMap::from([("UL_PARTIAL".into(), outer_assumptions)]);
        let inner_cfgs = HashMap::from([(
            "UL_PARTIAL".into(),
            InnerLoopConfig {
                valuations: vec![
                    InnerLoopValuation {
                        basis_name: "statutory".into(),
                        assumptions: stat_assumptions,
                        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                        premium_per_payment: Some(200.0),
                        floor_at_zero: true,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    },
                    InnerLoopValuation {
                        basis_name: "best_estimate".into(),
                        assumptions: be_assumptions,
                        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                        premium_per_payment: Some(200.0),
                        floor_at_zero: true,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    },
                ],
                frequency: InnerLoopFrequency::Annual,
                stochastic: Some(flexible_engine::StochasticInnerConfig {
                    num_scenarios: 4,
                    cte_level: 0.70,
                    scenario_template,
                    seed: 902,
                }),
            },
        )]);

        let orch = AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
            .with_reserve_dispatcher(Arc::new(PartialDispatcher));
        let config = AlmRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.03,
            economic_scenario,
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        };
        let res = orch.run(
            &mut blocks,
            &config,
            &asset_models,
            &strategies,
            &assump_map,
            Some(&inner_cfgs),
            None,
        );

        assert!(
            res.diagnostics.iter().any(|d| {
                d.category == crate::diagnostics::DiagnosticCategory::KernelFallback
                    && d.message.contains("incomplete policy/basis coverage")
            }),
            "incomplete UL dispatch must emit KernelFallback diagnostic"
        );
        assert!(
            orch.stochastic_reserve_provenance()
                .expect("provenance lock")
                .is_empty(),
            "incomplete UL dispatch must not leak partial SimplifiedKernel provenance on fallback"
        );
        let months = &res.block_results["UL_PARTIAL_BLK"];
        for basis in ["statutory", "best_estimate"] {
            for (m, month_res) in months.iter().enumerate().take(2) {
                let total = month_res.total_reserves[basis];
                assert!(
                    total.is_finite() && total > 0.0 && (total - 9_999.0).abs() > 1.0,
                    "m={m} basis={basis} must carry FullEngine reserve, not partial mock 9999.0 (got {total})"
                );
                assert_eq!(
                    month_res.reserve_movements[basis].model_tier,
                    ReserveModelTier::FullEngine,
                    "m={m} basis={basis} fallback must tag FullEngine on firing and carry months"
                );
            }
        }
    }

    #[test]
    fn ul_gpu_table_builders_use_real_issue_age_select_mortality_and_no_makeham_fallback() {
        use actuarial_math::common::rate_table::RateTableBuilder;
        use actuarial_math::decrement::LapseTable;
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };

        // Select-and-ultimate mortality table covering issue ages 30..=60, 10 policy years:
        // - For issue_age 35, policy_year 5 (attained age 39): q = 0.004
        // - For issue_age 39, policy_year 1 (attained age 39): q = 0.030
        // If build_gpu_mortality_table wrongly queried (attained_age, 1), age 39 would get 0.030.
        let min_age = 30u32;
        let max_age = 60u32;
        let max_yr = 10u32;
        let mut rates = Vec::with_capacity(((max_age - min_age + 1) * max_yr) as usize);
        for ia in min_age..=max_age {
            for yr in 1..=max_yr {
                let q = if ia == 35 && yr == 5 {
                    0.004
                } else if ia == 39 && yr == 1 {
                    0.030
                } else {
                    0.010
                };
                rates.push(q);
            }
        }
        let mort_tbl = MortalityTable::new(rates, min_age, max_age, max_yr, 5);
        let mort_set = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&mort_tbl, &[]),
        );

        // Age-dependent lapse table covering issue ages 35..=55 and policy years 1..=5:
        // - issue_age 35 -> 0.09 annual lapse
        // - issue_age 50 -> 0.02 annual lapse (old hardcoded issue_age: 50 would pick this!)
        // - policy years 6..=60 -> past the table's end, so they hold year 5's rate
        //   flat (`LapseTable::holds_flat_at`) and are flagged as held, not missing
        let lapse_rt_builder = RateTableBuilder::new("age_dep_lapse")
            .add_dimension("issue_age", 35, 55)
            .add_dimension("policy_year", 1, 5);
        let mut lapse_vals = Vec::with_capacity(21 * 5);
        for ia in 35..=55u32 {
            for _yr in 1..=5u32 {
                // RateTableBuilder defaults to per-thousand units: 90.0 -> 0.09, 20.0 -> 0.02.
                lapse_vals.push(if ia == 35 { 90.0 } else { 20.0 });
            }
        }
        let lapse_rt = lapse_rt_builder.build(lapse_vals).unwrap();
        let lapse_tbl = LapseTable::from_rate_table(&lapse_rt, "age_dep_lapse").unwrap();

        let assumptions = FlexibleAssumptions::new(&mort_set, 0.04).with_lapse(&lapse_tbl);
        let val = InnerLoopValuation {
            basis_name: "statutory".into(),
            assumptions,
            reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: true,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        };

        let (mort_vec, has_imp, missing_mort_mask) = build_gpu_mortality_table(&val, 35);
        assert!(!has_imp);
        let expected_age39_monthly = (1.0 - (1.0 - 0.004_f64).powf(1.0 / 12.0)) as f32;
        assert!(
            (mort_vec[39 * 12] - expected_age39_monthly).abs() < 1e-7,
            "attained age 39 for issue_age=35 must use (35, yr=5) rate {expected_age39_monthly}, got {}",
            mort_vec[39 * 12]
        );
        // Uncovered age 15 (< min_age 30) and age 90 (> max_age 60 + 10) must be 0.0 (NO Makeham!)
        // and recorded in missing_mort_mask.
        assert_eq!(
            mort_vec[15 * 12],
            0.0,
            "uncovered age 15 must not use synthetic Makeham"
        );
        assert_eq!(
            mort_vec[90 * 12],
            0.0,
            "uncovered age 90 must not use synthetic Makeham"
        );
        assert_ne!(missing_mort_mask & (1u128 << 15), 0);
        assert_ne!(missing_mort_mask & (1u128 << 90), 0);
        assert_eq!(missing_mort_mask & (1u128 << 39), 0);

        let (lapse_vec, missing_lapse_mask, held_flat_lapse_mask) = build_gpu_lapse_table(&val, 35);
        assert_eq!(lapse_vec.len(), 720);
        let expected_lapse_35 = (1.0 - (1.0 - 0.09_f64).powf(1.0 / 12.0)) as f32;
        assert!(
            (lapse_vec[0] - expected_lapse_35).abs() < 1e-7,
            "issue_age=35 lapse must use real issue_age rate {expected_lapse_35}, not hardcoded age 50 ({})",
            lapse_vec[0]
        );
        // Years 1..=5 tabulated; years 6..=60 hold year 5's rate flat.
        assert_eq!(missing_lapse_mask, 0);
        for yr in 1..=5u32 {
            assert_eq!(held_flat_lapse_mask & (1u64 << (yr - 1)), 0);
        }
        for yr in 6..=60u32 {
            assert_ne!(held_flat_lapse_mask & (1u64 << (yr - 1)), 0);
            assert_eq!(lapse_vec[((yr - 1) * 12) as usize], lapse_vec[4 * 12]);
        }

        // An issue age the table does not cover is still missing, not extended.
        let (_, missing_uncovered_age, held_uncovered_age) = build_gpu_lapse_table(&val, 60);
        assert_eq!(missing_uncovered_age, u64::MAX >> 4);
        assert_eq!(held_uncovered_age, 0);
    }

    #[test]
    fn ul_gpu_table_validation_routes_missing_tables_and_improvement_to_full_engine() {
        use crate::alm::reserve_dispatch::{BatchResult, ReserveBatch, ReserveDispatcher};
        use crate::alm::{BlockProduct, EconomicScenario, MonthlyEconomicData};
        use actuarial_math::common::rate_table::RateTableBuilder;
        use actuarial_math::decrement::LapseTable;
        use actuarial_math::mortality::{
            ImprovementScale, MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use actuarial_math::scenario::ScenarioConfig;
        use flexible_engine::{InnerLoopFrequency, PolicyOverrides};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingDispatcher {
            calls: AtomicUsize,
        }
        impl ReserveDispatcher for CountingDispatcher {
            fn dispatch(&self, _batches: Vec<ReserveBatch>) -> Vec<BatchResult> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Vec::new()
            }
            fn name(&self) -> &str {
                "counting-test"
            }
            fn has_gpu(&self) -> bool {
                false
            }
        }

        let ul = UniversalLifeProduct::new("UL_F6", 40, 100_000.0, 2_400.0);
        let products = HashMap::from([(
            ul.product_id.clone(),
            Arc::new(BlockProduct::UniversalLife(ul.clone())),
        )]);

        // Mortality covering issue ages 20..=55, max policy_year = 15 (so issue_age 40 covers attained ages 40..=54).
        let short_mort_tbl = MortalityTable::new(vec![0.005; 36 * 15], 20, 55, 15, 0);
        let short_mort = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&short_mort_tbl, &[]),
        );
        let full_mort_tbl = MortalityTable::new(vec![0.005; 66 * 100], 20, 85, 100, 0);
        let full_mort = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&full_mort_tbl, &[]),
        );
        let imp_mort = full_mort.clone().with_improvement(Arc::new(
            ImprovementScale::one_dimensional(
                "test_imp",
                2025,
                &(40..=80).map(|age| (age, 0.01)).collect::<Vec<_>>(),
            )
            .unwrap(),
        ));
        // Lapse that does not cover issue age 40. Years past a table's end hold
        // flat (`LapseTable::holds_flat_at`), so an uncovered issue age is what
        // leaves a lapse lookup genuinely missing.
        let short_lapse_rt = RateTableBuilder::new("short_lapse")
            .add_dimension("issue_age", 45, 50)
            .add_dimension("policy_year", 1, 2)
            .build_with_fill(0.05)
            .unwrap();
        let short_lapse = LapseTable::from_rate_table(&short_lapse_rt, "short_lapse").unwrap();

        let make_entry = |id: &str, age_years: u32, policy_month: u32| {
            let mut state = PolicyState::with_details(10_000.0, 100_000.0, age_years);
            state.policy_month = policy_month;
            PolicyStateEntry {
                policy_id: id.into(),
                product_id: ul.product_id.clone(),
                product_key: ul.product_id.clone(),
                issue_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                state,
                overrides: PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: 2_400.0,
                    premium_mode: Some(12),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: Default::default(),
            }
        };

        let scenario_template = ScenarioConfig {
            num_scenarios: 2,
            projection_months: 36, // 3 years
            seed: 42,
            ..ScenarioConfig::goes_style_prescribed()
        };
        let econ = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.03,
            credit_spread: 0.005,
            yield_curve: None,
            factor_values: Some([0.02, 0.025, 0.03]),
            derived: Vec::new(),
            equity_return: None,
        };
        let economic_scenario = EconomicScenario {
            months: vec![econ.clone()],
        };
        let portfolio = AssetPortfolio::new(50_000.0);
        let outer_assumptions = HashMap::new();
        let reserve_ctx = ReserveComputeContext {
            econ: &econ,
            economic_scenario: &economic_scenario,
            asset_portfolio: &portfolio,
            credited_rate_history: &[],
            earned_rate_history: &[],
            current_credited_rate: 0.03,
            initializers: None,
            assumptions_by_product: &outer_assumptions,
            credited_rate_strategies: None,
        };

        // 1. Multi-policy cell envelope: policy 0 at age 40 (covered) + policy 1 at age 53
        //    (projects to age 55, past short_mort's max yr=15 at age 54) -> rejected!
        let orch = AlmOrchestrator::new(products.clone());
        let short_mort_cfg = HashMap::from([(
            ul.product_id.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "statutory".into(),
                    assumptions: FlexibleAssumptions::new(&short_mort, 0.04),
                    reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: true,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Monthly,
                stochastic: Some(flexible_engine::StochasticInnerConfig {
                    num_scenarios: 2,
                    cte_level: 0.70,
                    scenario_template: scenario_template.clone(),
                    seed: 42,
                }),
            },
        )]);

        // First populate cache with a covered policy (age 40, 36m -> ages 40..42),
        // then verify a cached-hit firing with policy 1 at age 53 STILL fails F6 validation!
        let p_ok = make_entry("P_OK", 40, 1);
        let p_over = make_entry("P_OVER", 53, 157);
        let mut ok_bounds = UlCellHorizonBounds::default();
        ok_bounds.extend_with_policy(&p_ok, ul.maturity_age, 36);
        assert!(
            orch.get_or_build_gpu_table_set(&[&p_ok], &[ok_bounds], &short_mort_cfg, "statutory")
                .is_ok(),
            "covered horizon must build and populate cache"
        );
        let disp_mort = CountingDispatcher {
            calls: AtomicUsize::new(0),
        };
        let collector_mort = DiagnosticCollector::new();
        let mut totals = HashMap::new();
        let out_mort = orch.dispatch_stochastic_reserves(
            &disp_mort,
            &[p_ok.clone(), p_over],
            0,
            NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            &short_mort_cfg,
            "BLK_MORT",
            &collector_mort,
            &reserve_ctx,
            &mut totals,
        );
        assert!(out_mort.dispatched_ids.is_empty());
        assert_eq!(disp_mort.calls.load(Ordering::SeqCst), 0);
        assert!(
            collector_mort.snapshot().iter().any(|d| {
                d.category == crate::diagnostics::DiagnosticCategory::AssumptionsMissing
                    && d.message
                        .contains("mortality lookup missing within active horizon")
            }),
            "cached cell advancing into uncovered mortality age must fail loudly"
        );

        // 2. Missing lapse within active horizon (issue age 40 not in the lapse table) -> rejected!
        let short_lapse_cfg = HashMap::from([(
            ul.product_id.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "statutory".into(),
                    assumptions: FlexibleAssumptions::new(&full_mort, 0.04)
                        .with_lapse(&short_lapse),
                    reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: true,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Monthly,
                stochastic: Some(flexible_engine::StochasticInnerConfig {
                    num_scenarios: 2,
                    cte_level: 0.70,
                    scenario_template: scenario_template.clone(),
                    seed: 42,
                }),
            },
        )]);
        let disp_lapse = CountingDispatcher {
            calls: AtomicUsize::new(0),
        };
        let collector_lapse = DiagnosticCollector::new();
        let out_lapse = orch.dispatch_stochastic_reserves(
            &disp_lapse,
            std::slice::from_ref(&p_ok),
            0,
            NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            &short_lapse_cfg,
            "BLK_LAPSE",
            &collector_lapse,
            &reserve_ctx,
            &mut totals,
        );
        assert!(out_lapse.dispatched_ids.is_empty());
        assert_eq!(disp_lapse.calls.load(Ordering::SeqCst), 0);
        assert!(
            collector_lapse.snapshot().iter().any(|d| {
                d.category == crate::diagnostics::DiagnosticCategory::AssumptionsMissing
                    && d.message
                        .contains("lapse lookup missing within active horizon")
            }),
            "missing lapse policy year within horizon must emit AssumptionsMissing and abort GPU"
        );

        // 2b. Issue #742: a 30-year lapse table valued at policy month 13 over a
        //     360-month horizon reaches policy year 31. Year 31 holds year 30's
        //     rate flat, so the cell dispatches instead of falling back.
        let lapse_30yr_rt = RateTableBuilder::new("lapse_30yr")
            .add_dimension("issue_age", 18, 80)
            .add_dimension("policy_year", 1, 30)
            .build_with_fill(40.0)
            .unwrap();
        let lapse_30yr = LapseTable::from_rate_table(&lapse_30yr_rt, "lapse_30yr").unwrap();
        let held_flat_cfg = HashMap::from([(
            ul.product_id.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "statutory".into(),
                    assumptions: FlexibleAssumptions::new(&full_mort, 0.04).with_lapse(&lapse_30yr),
                    reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: true,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Monthly,
                stochastic: Some(flexible_engine::StochasticInnerConfig {
                    num_scenarios: 2,
                    cte_level: 0.70,
                    scenario_template: ScenarioConfig {
                        projection_months: 360,
                        ..scenario_template.clone()
                    },
                    seed: 42,
                }),
            },
        )]);
        let p_month_12 = make_entry("P_M12", 40, 13);
        let disp_held = CountingDispatcher {
            calls: AtomicUsize::new(0),
        };
        let collector_held = DiagnosticCollector::new();
        orch.dispatch_stochastic_reserves(
            &disp_held,
            std::slice::from_ref(&p_month_12),
            12,
            NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            &held_flat_cfg,
            "BLK_HELD_FLAT",
            &collector_held,
            &reserve_ctx,
            &mut totals,
        );
        assert_eq!(
            disp_held.calls.load(Ordering::SeqCst),
            1,
            "a horizon past the lapse table's end must dispatch with the rate held flat"
        );
        assert!(
            !collector_held.snapshot().iter().any(|d| {
                d.category == crate::diagnostics::DiagnosticCategory::AssumptionsMissing
            }),
            "held-flat lapse years are not missing assumptions"
        );
        assert!(
            collector_held.snapshot().iter().any(|d| {
                d.category == crate::diagnostics::DiagnosticCategory::LapseTableTailCarryForward
                    && d.severity == crate::diagnostics::Severity::Info
            }),
            "held-flat lapse years must emit LapseTableTailCarryForward info diagnostic"
        );
        assert!(lapse_30yr.held_flat_notice_raised());

        // Reusing the same uncloned LapseTable in a fresh scenario must still emit
        // the structured diagnostic even though the table's AtomicBool is already set.
        orch.reset_run_state();
        let collector_held_s2 = DiagnosticCollector::new();
        orch.dispatch_stochastic_reserves(
            &disp_held,
            std::slice::from_ref(&p_month_12),
            12,
            NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            &held_flat_cfg,
            "BLK_HELD_FLAT",
            &collector_held_s2,
            &reserve_ctx,
            &mut totals,
        );
        assert_eq!(
            collector_held_s2
                .snapshot()
                .iter()
                .filter(|d| {
                    d.category == crate::diagnostics::DiagnosticCategory::LapseTableTailCarryForward
                        && d.severity == crate::diagnostics::Severity::Info
                })
                .count(),
            1,
            "fresh scenario reusing cached uncloned LapseTable must re-emit LapseTableTailCarryForward once"
        );

        // 3. Generational mortality improvement -> rejected to FullEngine!
        let imp_cfg = HashMap::from([(
            ul.product_id.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "statutory".into(),
                    assumptions: FlexibleAssumptions::new(&imp_mort, 0.04),
                    reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: true,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Monthly,
                stochastic: Some(flexible_engine::StochasticInnerConfig {
                    num_scenarios: 2,
                    cte_level: 0.70,
                    scenario_template,
                    seed: 42,
                }),
            },
        )]);
        let disp_imp = CountingDispatcher {
            calls: AtomicUsize::new(0),
        };
        let collector_imp = DiagnosticCollector::new();
        let out_imp = orch.dispatch_stochastic_reserves(
            &disp_imp,
            &[p_ok],
            0,
            NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            &imp_cfg,
            "BLK_IMP",
            &collector_imp,
            &reserve_ctx,
            &mut totals,
        );
        assert!(out_imp.dispatched_ids.is_empty());
        assert_eq!(disp_imp.calls.load(Ordering::SeqCst), 0);
        assert!(
            collector_imp.snapshot().iter().any(|d| {
                d.category == crate::diagnostics::DiagnosticCategory::AssumptionsMissing
                    && d.message
                        .contains("generational mortality improvement requires FullEngine")
            }),
            "generational mortality improvement must emit AssumptionsMissing and route to FullEngine"
        );
    }

    #[test]
    fn alm_ul_greeks_end_to_end_parity_discontinuity_and_full_engine_policies() {
        use crate::alm::asset_model::{AssetModel, SimpleAssetModel};
        use crate::alm::credited_rate::{CreditedRateStrategy, PriorMonthEarned};
        use crate::alm::reserve_dispatch::LocalDispatcher;
        use crate::alm::scenario_runner::ScenarioSummary;
        use crate::alm::{
            AlmParallelConfig, AlmRunConfig, AssetPortfolio, BlockProduct, BlockState,
            ContractState, EconomicScenario, MonthlyEconomicData, ul_greeks_manifest_provenance,
        };
        use crate::diagnostics::DiagnosticCategory::{KernelFallback, ReserveCalculationFailed};
        use actuarial_math::ad::{FullEngineGreeksPolicy as FePol, GreeksMethod};
        use actuarial_math::common::rate_table::RateTableBuilder;
        use actuarial_math::decrement::LapseTable;
        use actuarial_math::gpu::{
            DiscontinuityPolicy as DiscPol, UlGreeksConfig, UlSensitivity as Us,
        };
        use actuarial_math::gpvad::ReserveModelTier as Tier;
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use actuarial_math::scenario::ScenarioConfig;
        use flexible_engine::{InnerLoopFrequency, PolicyOverrides};

        let d0 = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        let ul = UniversalLifeProduct::new("UL_GRK", 40, 100_000.0, 2_400.0);
        let pid = ul.product_id.clone();
        let products = HashMap::from([(pid.clone(), Arc::new(BlockProduct::UniversalLife(ul)))]);
        let mort_tbl = MortalityTable::new(vec![0.004; 66 * 100], 20, 85, 100, 0);
        let mort = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&mort_tbl, &[]),
        );
        let lapse_rt = RateTableBuilder::new("flat_3pct")
            .add_dimension("issue_age", 20, 80)
            .add_dimension("policy_year", 1, 60)
            .build_with_fill(30.0)
            .unwrap();
        let lapse = LapseTable::from_rate_table(&lapse_rt, "flat_3pct").unwrap();
        let outer = FlexibleAssumptions::new(&mort, 0.04).with_lapse(&lapse);
        let tpl = ScenarioConfig {
            num_scenarios: 4,
            projection_months: 36,
            seed: 77,
            ..ScenarioConfig::goes_style_prescribed()
        };
        let inner_cfgs = HashMap::from([(
            pid.clone(),
            InnerLoopConfig {
                valuations: vec![InnerLoopValuation {
                    basis_name: "statutory".into(),
                    assumptions: outer.clone(),
                    reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: true,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                frequency: InnerLoopFrequency::Annual,
                stochastic: Some(flexible_engine::StochasticInnerConfig {
                    num_scenarios: 4,
                    cte_level: 0.70,
                    scenario_template: tpl,
                    seed: 77,
                }),
            },
        )]);
        let em = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: Some([0.04, 0.045, 0.05]),
            derived: Vec::new(),
            equity_return: None,
        };
        let run_cfg = AlmRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.04,
            economic_scenario: EconomicScenario {
                months: vec![em.clone(), em],
            },
            projection_start_date: d0,
        };
        let am: HashMap<String, Box<dyn AssetModel>> =
            HashMap::from([("BLK_UL".into(), Box::new(SimpleAssetModel) as _)]);
        let st_map: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("BLK_UL".into(), Box::new(PriorMonthEarned) as _)]);
        let assump_map = HashMap::from([(pid.clone(), outer)]);

        let run_case = |av: f64, prem: f64, disp: bool, gpu: bool, cfg: Option<UlGreeksConfig>| {
            let mut st = PolicyState::with_details(av, 100_000.0, 40);
            st.policy_month = 1;
            let mut blocks = vec![BlockState {
                block_id: "BLK_UL".into(),
                asset_portfolio: AssetPortfolio::new(av.max(5_000.0)),
                policies: vec![PolicyStateEntry {
                    policy_id: "P1".into(),
                    product_id: pid.clone(),
                    product_key: pid.clone(),
                    issue_date: d0,
                    state: st,
                    overrides: PolicyOverrides {
                        face_amount: 100_000.0,
                        annual_premium: prem,
                        premium_mode: Some(12),
                        minimum_monthly_premium: None,
                    },
                    vul_returns: None,
                    contract: ContractState::default(),
                }],
                credited_rates: Default::default(),
                earned_rate_history: Vec::new(),
                credited_rate_history: Vec::new(),
                credited_rate_histories: Default::default(),
                dividend_scales: Default::default(),
                month_results: Vec::new(),
            }];
            let mut orch = AlmOrchestrator::with_parallel_config(
                products.clone(),
                AlmParallelConfig::sequential(),
            );
            if disp {
                orch = orch.with_reserve_dispatcher(Arc::new(
                    LocalDispatcher::default().with_use_gpu(gpu),
                ));
            }
            if let Some(c) = cfg {
                orch = orch.with_ul_greeks(c).unwrap();
            }
            orch.run(
                &mut blocks,
                &run_cfg,
                &am,
                &st_map,
                &assump_map,
                Some(&inner_cfgs),
                None,
            )
        };
        let mk_cfg = |sens, disc, fe| UlGreeksConfig {
            enabled: true,
            sensitivities: sens,
            discontinuity_policy: disc,
            full_engine_policy: fe,
            ..Default::default()
        };
        let get_g = |r: &crate::alm::AlmRunResult| {
            r.block_results["BLK_UL"][0].ul_greeks.as_ref().unwrap()["statutory"].clone()
        };
        let has_diag = |r: &crate::alm::AlmRunResult, cat, needle: &str| {
            r.diagnostics
                .iter()
                .any(|d| d.category == cat && d.message.contains(needle))
        };

        // 1. Disabled 0-ULP bit-identity (`None` vs `enabled: false`).
        let r_none = run_case(20_000.0, 2_400.0, true, false, None);
        let r_off = run_case(
            20_000.0,
            2_400.0,
            true,
            false,
            Some(UlGreeksConfig::default()),
        );
        let (m0, m1) = (
            &r_none.block_results["BLK_UL"][0],
            &r_off.block_results["BLK_UL"][0],
        );
        assert!(m0.ul_greeks.is_none() && m1.ul_greeks.is_none());
        assert_eq!(
            m0.total_reserves["statutory"].to_bits(),
            m1.total_reserves["statutory"].to_bits()
        );

        // 2. Enabled 5-sensitivity (2 chunks + host-only) CPU vs GPU parity + manifest + ScenarioSummary.
        let five = vec![
            Us::DiscountOnlyRho,
            Us::FullAlRho,
            Us::CreditingSpread,
            Us::Mortality,
            Us::Lapse,
        ];
        let five_cfg = mk_cfg(five, DiscPol::FallbackToBumpAndRevalue, FePol::Refuse);
        let r_cpu = run_case(20_000.0, 2_400.0, true, false, Some(five_cfg.clone()));
        let g_cpu = get_g(&r_cpu);
        assert_eq!(g_cpu.chunk_count, 2);
        assert_eq!(g_cpu.sensitivities.len(), 5);
        assert_eq!(g_cpu.reserve_model_tier, Tier::SimplifiedKernel);
        assert_eq!(g_cpu.greeks_model_tier, Tier::SimplifiedKernel);
        assert_eq!(g_cpu.method, GreeksMethod::AdForward);
        assert!(g_cpu.sensitivities.values().all(|v| v.is_finite()));
        let prov = ul_greeks_manifest_provenance(Some(&five_cfg), std::iter::once(&g_cpu)).unwrap();
        assert_eq!(prov.kernel_id, "ul_standard_greeks");
        assert_eq!(prov.sensitivities.len(), 5);

        let r_gpu = run_case(20_000.0, 2_400.0, true, true, Some(five_cfg));
        let g_gpu = get_g(&r_gpu);
        assert!(
            (g_cpu.block_reserve - g_gpu.block_reserve).abs()
                <= 1e-2 * g_cpu.block_reserve.abs().max(1.0)
        );
        for (&k, &v_cpu) in &g_cpu.sensitivities {
            assert!(
                (v_cpu - g_gpu.sensitivities[&k]).abs() <= 5e-2 * v_cpu.abs().max(1.0),
                "parity {k:?}"
            );
        }
        assert_eq!(r_none.gpu_routing, r_cpu.gpu_routing);
        assert_eq!(
            ScenarioSummary::from_alm_result(0, r_cpu).ul_greeks_profile["statutory"].len(),
            1
        );

        // 3. Discontinuity gating (`av = 20.0`, `prem = 0.0` -> av == 0 jump): Refuse vs Bump fallback.
        let j_ref = mk_cfg(vec![Us::Mortality], DiscPol::Refuse, FePol::Refuse);
        let r_jref = run_case(20.0, 0.0, true, false, Some(j_ref));
        assert!(r_jref.block_results["BLK_UL"][0].ul_greeks.is_none());
        assert!(
            r_jref.block_results["BLK_UL"][0]
                .total_reserves
                .contains_key("statutory")
        );
        assert!(has_diag(&r_jref, ReserveCalculationFailed, ""));

        let j_fb = mk_cfg(
            vec![Us::Mortality],
            DiscPol::FallbackToBumpAndRevalue,
            FePol::Refuse,
        );
        let r_jfb = run_case(20.0, 0.0, true, false, Some(j_fb));
        let g_fb = get_g(&r_jfb);
        assert_eq!(g_fb.method, GreeksMethod::BumpAndRevalueFallback);
        assert!(g_fb.jump_events > 0);
        assert!(has_diag(
            &r_jfb,
            KernelFallback,
            "ul_ad_discontinuity_bump_fallback"
        ));

        // 4. FullEngine-reserved UL block (no dispatcher): Refuse, SimplifiedKernelProxy, BumpFullEngine.
        let c_ref = mk_cfg(
            vec![Us::Mortality],
            DiscPol::FallbackToBumpAndRevalue,
            FePol::Refuse,
        );
        let fe_ref = run_case(20_000.0, 2_400.0, false, false, Some(c_ref));
        assert!(fe_ref.block_results["BLK_UL"][0].ul_greeks.is_none());
        assert!(has_diag(&fe_ref, ReserveCalculationFailed, ""));

        let c_prx = mk_cfg(
            vec![Us::Mortality],
            DiscPol::FallbackToBumpAndRevalue,
            FePol::SimplifiedKernelProxy,
        );
        let fe_proxy = run_case(20_000.0, 2_400.0, false, false, Some(c_prx));
        let g_prx = get_g(&fe_proxy);
        assert_eq!(g_prx.reserve_model_tier, Tier::FullEngine);
        assert_eq!(g_prx.greeks_model_tier, Tier::SimplifiedKernel);
        assert!(has_diag(
            &fe_proxy,
            KernelFallback,
            "greeks_simplified_kernel_proxy_for_full_engine"
        ));
        // UL Greeks SimplifiedKernelProxy must never record GPU routing telemetry units.
        assert!(fe_proxy.gpu_routing.is_none());

        let c_fe = mk_cfg(
            vec![Us::Mortality, Us::DiscountOnlyRho, Us::CreditingSpread],
            DiscPol::FallbackToBumpAndRevalue,
            FePol::BumpFullEngine,
        );
        let fe_bump = run_case(20_000.0, 2_400.0, false, false, Some(c_fe));
        let g_fe = get_g(&fe_bump);
        assert_eq!(g_fe.reserve_model_tier, Tier::FullEngine);
        assert_eq!(g_fe.greeks_model_tier, Tier::FullEngine);
        assert_eq!(g_fe.method, GreeksMethod::FullEngineBump);
        assert_eq!(g_fe.sensitivities.len(), 3);
        assert!(g_fe.sensitivities.values().all(|v| v.is_finite()));
        assert!(
            g_fe.sensitivities[&Us::CreditingSpread].abs() > 1.0,
            "FullEngine CreditingSpread bump via crediting_spread_shift_annual must move reserve: {:?}",
            g_fe.sensitivities[&Us::CreditingSpread]
        );

        // Non-node `KeyRateTenor(84)` on `BumpFullEngine` must refuse loudly via
        // `ReserveCalculationFailed` instead of silently returning 0.0.
        let c_bad_tenor = mk_cfg(
            vec![Us::KeyRateTenor(84)],
            DiscPol::FallbackToBumpAndRevalue,
            FePol::BumpFullEngine,
        );
        let fe_bad_tenor = run_case(20_000.0, 2_400.0, false, false, Some(c_bad_tenor));
        assert!(fe_bad_tenor.block_results["BLK_UL"][0].ul_greeks.is_none());
        assert!(has_diag(
            &fe_bad_tenor,
            ReserveCalculationFailed,
            "not a node"
        ));

        // 5. Verify `crediting_spread_shift_annual` isolates CreditingSpread from
        //    `m.risk_free_rate` (does not perturb scenario-based expense inflation and
        //    applies cleanly over `credited_rate_series`).
        {
            use flexible_engine::FlexibleProductEngine;
            let engine = FlexibleProductEngine::new();
            let mut a0 = FlexibleAssumptions::new(&mort, 0.04)
                .with_max_months(36)
                .with_credited_rate_series(Arc::new(vec![0.003; 48]));
            let mut st0 = PolicyState::with_details(20_000.0, 250_000.0, 40);
            st0.policy_month = 12;
            let ov = PolicyOverrides {
                face_amount: 250_000.0,
                annual_premium: 2_400.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            };
            let ul_ref = products[&pid].as_universal_life().unwrap();
            let base = engine
                .project_ul_with_overrides(ul_ref, &ov, &a0, 0.0)
                .expect("base projection");
            a0.crediting_spread_shift_annual = 0.01;
            let shifted = engine
                .project_ul_with_overrides(ul_ref, &ov, &a0, 0.0)
                .expect("shifted projection");
            let base_av = base.periods.last().unwrap().eom_account_value;
            let shifted_av = shifted.periods.last().unwrap().eom_account_value;
            assert!(
                shifted_av > base_av + 10.0,
                "crediting_spread_shift_annual must increase credited_rate_series AV: base={base_av} shifted={shifted_av}"
            );
        }
    }
}

/// Compute the signed fractional month offset between a policy month boundary
/// and the valuation date.
///
/// The inner loop computes reserves at policy month boundaries. This function
/// returns how far the snap point (policy month boundary) is from the valuation
/// date, in fractional months:
///
/// - Positive: snap point is *after* the valuation date → discount back
/// - Negative: snap point is *before* the valuation date → accumulate forward
/// - Zero: exact match → no adjustment needed
///
/// Uses actual days in the month containing the valuation date for precision.
/// Compute the Conditional Tail Expectation at a given level.
///
/// CTE(α) = average of the worst (1 - α) fraction of scenarios.
/// For CTE(70), α = 0.70, so we average the worst 30%.
/// When α = 0.0, returns the simple average of all values.
/// VR-4: build a proxy `VulReturnAssumption::Scenario` for an inner-loop
/// scenario that carries no asset-class returns. Each allocated class credits at
/// its rate-derived proxy — the scenario's risk-free yield at the proxy tenor
/// (linear-interpolated) plus the proxy spread, per month. Returns `None` only
/// when the product declares no proxy for a class (non-VUL / unconfigured).
/// The inner-loop assumptions for one policy under one generated scenario —
/// the overrides the stochastic reserve path applies, shared with the
/// stochastic liability-duration pass so the two can never drift (REQ-206).
///
/// VR-1: VUL inner-loop. When the policy carries `vul_returns`, credit at THIS
/// scenario's allocation-weighted asset-class return — build a per-scenario
/// Scenario VulReturnAssumption from the policy allocation + the scenario's
/// `asset_class_returns` (the inner-loop analog of the outer ScenarioRunner
/// override, VA-7). If the scenario carries no asset-class returns
/// (interest-only template), the strict bridge errors and we fall back to the
/// risk-free credited rate — non-VUL byte-identical. (Slice 1: the scenario
/// returns are used as the credited rate; per-option M&E netting in the inner
/// loop is a follow-up.)
///
/// `blend` is the policy's [`VulBlend`], built by the caller once per policy
/// rather than once per scenario; `None` for a non-VUL policy.
pub(super) fn scenario_assumptions_with<'a>(
    product: &UniversalLifeProduct,
    valuation: &InnerLoopValuation<'a>,
    scenario: actuarial_math::scenario::ScenarioView<'_>,
    blend: Option<&VulBlend>,
) -> FlexibleAssumptions<'a> {
    let mut scenario_assumptions = valuation.assumptions.clone();

    let scenario_vul = blend.and_then(|blend| {
        // (1) the scenario's own asset-class returns (VR-1); else
        // (2) the product's rate-derived proxy (VR-4) — never the bare
        // risk-free rate for a VUL policy. Both are GROSS asset returns;
        // net the per-class M&E/fee down to the credited rate (VR-5).
        blend.under_scenario(scenario).or_else(|| {
            build_proxy_vul_returns(&blend.allocations, product, scenario)
                .map(|vr| net_inner_vul_returns(vr, product))
        })
    });
    // spec/iul-indexed-crediting FR-6/FR-7: an IUL product's index segments
    // read this scenario's equity path on the current basis; a guaranteed
    // basis keeps no series and credits floors.
    if let Some(ic) = product.indexed_crediting.as_ref()
        && scenario_assumptions.projection_basis == actuarial_math::ProjectionBasis::Current
        && let Some(base) = scenario.base_scenario()
    {
        scenario_assumptions = scenario_assumptions.with_index_series_from_scenario(ic, base);
    }
    if let Some(scenario_vr) = scenario_vul {
        scenario_assumptions.vul_returns = Some(scenario_vr);
    } else {
        // Interest path: credited rate = the scenario's first-month short rate.
        let avg_rate = match scenario.first_month() {
            None => valuation.assumptions.credited_rate_monthly,
            Some(m0) => {
                let annual = m0.risk_free_rate();
                actuarial_math::common::det_math::compound_monthly_rate(annual)
            }
        };
        scenario_assumptions.credited_rate_monthly = avg_rate;
    }
    scenario_assumptions
}

/// [`scenario_assumptions_with`] building the policy's [`VulBlend`] itself.
#[cfg(test)]
pub(super) fn scenario_assumptions_for<'a>(
    entry: &PolicyStateEntry,
    product: &UniversalLifeProduct,
    valuation: &InnerLoopValuation<'a>,
    scenario: &actuarial_math::scenario::generator::GeneratedScenario,
) -> FlexibleAssumptions<'a> {
    let blend = VulBlend::for_policy(entry, product);
    scenario_assumptions_with(
        product,
        valuation,
        actuarial_math::scenario::ScenarioView::Base(scenario),
        blend.as_ref(),
    )
}

/// The scenario-independent half of a VUL policy's inner-loop credited rate:
/// each allocated class with its weight and monthly M&E, in
/// [`AssetClass::ALL`] order. Built once per policy so the per-scenario step
/// is a single pass over the months.
///
/// [`AssetClass::ALL`]: flexible_engine::AssetClass::ALL
pub(super) struct VulBlend {
    allocations: Arc<HashMap<flexible_engine::AssetClass, f64>>,
    /// `(class, allocation, monthly expense)`.
    classes: Vec<(flexible_engine::AssetClass, f64, f64)>,
    /// The allocation passes the strict bridge's checks: non-empty,
    /// non-negative, summing to 1 within 1e-6.
    valid: bool,
}

impl VulBlend {
    /// `None` for a non-VUL policy.
    pub(super) fn for_policy(
        entry: &PolicyStateEntry,
        product: &UniversalLifeProduct,
    ) -> Option<Self> {
        let allocations = entry.vul_returns.as_ref()?.allocations();
        let total: f64 = allocations.values().sum();
        let valid = !allocations.is_empty()
            && allocations.values().all(|&a| a >= 0.0)
            && (total - 1.0).abs() <= 1e-6;
        let classes = flexible_engine::AssetClass::ALL
            .iter()
            .filter_map(|&class| {
                let alloc = *allocations.get(&class)?;
                // Monthly-equivalent of the annual M&E, as `net_inner_vul_returns`.
                let expense_monthly = actuarial_math::common::det_math::compound_monthly_rate(
                    product.expense_for_class(class),
                );
                Some((class, alloc, expense_monthly))
            })
            .collect();
        Some(Self {
            allocations: Arc::new(allocations.clone()),
            classes,
            valid,
        })
    }

    /// The weighted net return path under `scenario`'s own asset-class
    /// returns — what `net_inner_vul_returns` over the strict bridge credits,
    /// without building the per-class series. `None` where the strict bridge
    /// errs: an invalid allocation, or a month missing an allocated class.
    pub(super) fn under_scenario(
        &self,
        scenario: actuarial_math::scenario::ScenarioView<'_>,
    ) -> Option<flexible_engine::VulReturnAssumption> {
        use flexible_engine::product::vul_net_rate;
        if !self.valid {
            return None;
        }
        let mut monthly = Vec::with_capacity(scenario.len());
        for m in scenario.months() {
            let per_class = m.asset_class_returns()?;
            let mut weighted = 0.0;
            for &(class, alloc, expense_monthly) in &self.classes {
                let &(_, gross) = per_class.iter().find(|(c, _)| *c == class)?;
                weighted += alloc * vul_net_rate(gross, expense_monthly);
            }
            monthly.push(weighted);
        }
        Some(flexible_engine::VulReturnAssumption::Blended {
            allocations: Arc::clone(&self.allocations),
            monthly,
        })
    }
}

/// A per-scenario valuation carrying `assumptions` in place of the basis's
/// own, with a placeholder `reserve_fn` (the caller applies the real one to
/// the accumulator) and no zero floor.
pub(super) fn scenario_valuation_for<'a>(
    assumptions: FlexibleAssumptions<'a>,
    valuation: &InnerLoopValuation<'a>,
) -> InnerLoopValuation<'a> {
    InnerLoopValuation {
        basis_name: valuation.basis_name.clone(),
        assumptions,
        reserve_fn: Arc::clone(&valuation.reserve_fn),
        premium_per_payment: valuation.premium_per_payment,
        floor_at_zero: false,
        recipe: valuation.recipe.clone(),
        prescribed_assumptions: valuation.prescribed_assumptions.clone(),
        alt_min_assumptions: valuation.alt_min_assumptions.clone(),
        scenario_registry: valuation.scenario_registry,
    }
}

pub(super) fn build_proxy_vul_returns(
    allocations: &HashMap<flexible_engine::AssetClass, f64>,
    product: &UniversalLifeProduct,
    scenario: actuarial_math::scenario::ScenarioView<'_>,
) -> Option<flexible_engine::VulReturnAssumption> {
    use flexible_engine::VulReturnAssumption;
    let mut return_series = HashMap::new();
    for &class in allocations.keys() {
        let proxy = product.proxy_for_class(class)?;
        let series: Vec<f64> = scenario
            .months()
            .map(|m| {
                let annual = m.interp_yield_at(proxy.tenor_months) + proxy.spread;
                actuarial_math::common::det_math::compound_monthly_rate(annual)
            })
            .collect();
        return_series.insert(class, series);
    }
    Some(VulReturnAssumption::Scenario {
        allocations: allocations.clone(),
        return_series,
    })
}

/// VR-5: net the inner-loop VUL returns down to the credited rate by subtracting
/// each class's per-option M&E + fund-fee expense (monthly-equivalent of the
/// annual rate). Applied to the `Scenario` returns built from either the
/// scenario's asset-class returns (VR-1) or the rate-derived proxy (VR-4), so the
/// inner loop credits NET — consistent with the outer loop's `net_returns_by_class`.
pub(super) fn net_inner_vul_returns(
    mut vr: flexible_engine::VulReturnAssumption,
    product: &UniversalLifeProduct,
) -> flexible_engine::VulReturnAssumption {
    use flexible_engine::VulReturnAssumption;
    use flexible_engine::product::vul_net_rate;
    if let VulReturnAssumption::Scenario { return_series, .. } = &mut vr {
        for (class, series) in return_series.iter_mut() {
            // Monthly-equivalent of the annual M&E; multiplicative netting so this
            // compounds exactly to the outer (annual) net (see `vul_net_rate`).
            let expense_monthly = actuarial_math::common::det_math::compound_monthly_rate(
                product.expense_for_class(*class),
            );
            for r in series.iter_mut() {
                *r = vul_net_rate(*r, expense_monthly);
            }
        }
    }
    vr
}

/// Generate the stochastic inner-loop scenario set for one firing.
///
/// The config is built from the template with the outer loop's current CIR
/// factor state and a seed combined with the ALM month for determinism across
/// time steps. Nothing here depends on the policy — the same seed across
/// policies is deliberate (one consistent economy for CTE aggregation).
/// Returns `None` when the template fails generator validation.
pub(super) fn generate_inner_scenarios(
    stochastic: &flexible_engine::StochasticInnerConfig,
    factor_values: [f64; 3],
    alm_month: u32,
) -> Option<Vec<actuarial_math::scenario::generator::GeneratedScenario>> {
    use actuarial_math::scenario::ScenarioGenerator;

    let mut scenario_config = stochastic.scenario_template.clone();
    scenario_config.initial_factors = factor_values;
    scenario_config.seed = stochastic.seed.wrapping_add(alm_month as u64 * 10_000);
    scenario_config.num_scenarios = stochastic.num_scenarios;

    let generator = ScenarioGenerator::new(scenario_config).ok()?;
    Some(generator.generate())
}

// ── aggregate-gpvad-reserve PR-4: the block-level stochastic reserve pass ──

/// What the stochastic block pass needs from one block firing.
pub(super) struct StochasticBlockInputs<'i, 'a> {
    pub(super) policies: &'i [PolicyStateEntry],
    pub(super) inner_loop_configs: &'i HashMap<String, InnerLoopConfig<'a>>,
    pub(super) stochastic_scenarios: &'i HashMap<String, ScenarioSet>,
    pub(super) alm_month: u32,
    pub(super) valuation_date: NaiveDate,
    /// Policies the dispatch pre-pass already reserved.
    pub(super) dispatched_ids: &'i HashSet<String>,
    /// Project the policies of a group on the Rayon pool.
    pub(super) parallel: bool,
    pub(super) block_id: &'i str,
    pub(super) collector: &'i DiagnosticCollector,
    /// recipe-path-gpvad: the block asset portfolio's statement value at the
    /// firing (the `Explicit` starting-asset basis) and the block asset
    /// model's annualised earned rate at the firing (the D-3 earned-path
    /// fallback).
    pub(super) starting_assets_explicit: f64,
    pub(super) block_earned_annual: f64,
    /// The firing's economic scenario, for resolving a scenario-driven expense
    /// inflation path in the GPVAD fan-out (`spec/scenario-expense-inflation`).
    /// The fan-out builds its own assumptions clone, so without this it fires
    /// with no inflation series and every VM-20 stochastic evaluation fails.
    pub(super) economic_scenario: &'i EconomicScenario,
}

/// Where a GPVAD-eligible basis takes its scenarios from (design §0).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum GpvadSource<'s> {
    /// The recipe's `scenario_set` fan-out over the run-scoped registry.
    FanOut(&'s str),
    /// The product's `inner_loop.stochastic` outer-firing set.
    OuterFiring,
}

/// What one policy hands the block pass for a GPVAD-eligible basis.
struct GpvadPolicyProjection {
    /// `[scenario]` net cash flow vectors (`None` = that projection failed).
    vectors: Vec<Option<Vec<f64>>>,
    /// Fan-out scenario names in fan-out order (empty for the outer-firing source).
    scenario_names: Vec<String>,
    /// The policy's NPR floor value (raw, at the monthiversary) when the
    /// recipe carries a `NetPremiumReserve` floor.
    npr_floor: Option<f64>,
    /// The breakdown, for audit persistence.
    breakdown: Option<ReserveBreakdown>,
}

/// One policy the pass projects, with the per-firing values the reserve walk
/// derives for it.
struct StochasticPassPolicy<'p> {
    entry: &'p PolicyStateEntry,
    product: &'p UniversalLifeProduct,
    premium_per_payment: f64,
    payment_interval: u32,
    fractional_months: f64,
}

impl AlmOrchestrator {
    /// The block's stochastic reserves (aggregate-gpvad-reserve PR-4,
    /// REQ-401): `CTE_s(Σ_p reserve[p][s])` — the CTE over scenarios of the
    /// block's per-scenario aggregate — not `Σ_p CTE_s(reserve[p][s])`, so the
    /// in-process path reports the same statistic shape as the batch path.
    ///
    /// **Aggregation unit: (product key, basis) within the block** — the
    /// policies that share one hoisted scenario set. The shared seed is a
    /// *prerequisite* of this statistic, not an optimisation (REQ-403,
    /// `perf-013`): summing policy reserves within scenario `s` is only
    /// meaningful when `s` is the same economy for every policy, which
    /// [`build_stochastic_scenario_sets`] guarantees by generating once per
    /// product key per firing from `(seed, alm_month, factor state)` alone.
    /// Netting across product keys within a block is the subgroup follow-on
    /// recorded under design D-7.
    ///
    /// Each per-scenario policy value carries the calendar adjustment and
    /// inforce scaling the per-policy walk applied (both linear, so they
    /// commute with the sum). The block reserve is allocated back to
    /// policies as each policy's mean over the **biting scenarios** — the
    /// tail-contribution split design §1.5 defers on the kernel path (no
    /// per-policy flows there), available here because the inner loop
    /// yields per-policy per-scenario values; additive by construction
    /// (`Σ_p alloc[p] == CTE` to rounding).
    ///
    /// Returns `(policy_id, basis_name) → allocated reserve`. A policy whose
    /// projection fails in every scenario is absent (as before); one that
    /// fails in some scenarios contributes nothing to those.
    #[cfg(test)]
    pub(super) fn stochastic_block_reserves(
        &self,
        inputs: &StochasticBlockInputs<'_, '_>,
    ) -> HashMap<(String, String), f64> {
        self.stochastic_block_reserves_with_sert(inputs, None)
    }

    pub(super) fn stochastic_block_reserves_with_sert(
        &self,
        inputs: &StochasticBlockInputs<'_, '_>,
        block_group_sert: Option<
            &HashMap<
                String,
                HashMap<
                    flexible_engine::Vm20ReservingCategory,
                    flexible_engine::GroupExclusionDecision,
                >,
            >,
        >,
    ) -> HashMap<(String, String), f64> {
        let mut out = HashMap::new();
        // Eligible policies grouped by product key, block order preserved (`O(P)`).
        let mut groups: Vec<(String, Vec<StochasticPassPolicy<'_>>)> = Vec::new();
        let mut group_idx_by_key: HashMap<&str, usize> = HashMap::new();
        for entry in inputs.policies {
            if !entry.state.is_inforce() || inputs.dispatched_ids.contains(&entry.policy_id) {
                continue;
            }
            let Some(inner_config) = inputs.inner_loop_configs.get(&entry.product_key) else {
                continue;
            };
            if !inner_config
                .frequency
                .should_fire_for(inputs.alm_month, entry.state.policy_month)
            {
                continue;
            }
            let fires_stochastic = inner_config.stochastic.is_some()
                && inputs.stochastic_scenarios.contains_key(&entry.product_key);
            // recipe-path-gpvad PR-2: a product with no stochastic firing still
            // joins the pass when one of its bases is a GPVAD-eligible fan-out.
            let fan_out = inner_config
                .valuations
                .iter()
                .any(|v| matches!(self.gpvad_source(v, false), Some(GpvadSource::FanOut(_))));
            if !fires_stochastic && !fan_out {
                continue;
            }
            let Some(product) = self
                .products
                .get(&entry.product_key)
                .and_then(|p| p.as_universal_life())
            else {
                continue;
            };
            // Same premium schedule and calendar adjustment as the reserve walk.
            let premium_mode = entry
                .overrides
                .premium_mode
                .unwrap_or(product.premium_mode)
                .max(1);
            let fractional_months = if inputs.alm_month == 0 {
                0.0
            } else {
                let snap_idx = next_monthiversary_index(entry.issue_date, inputs.valuation_date);
                fractional_month_offset(entry.issue_date, snap_idx, inputs.valuation_date)
            };
            let (premium_per_payment, payment_interval) =
                actuarial_math::policy_month::conventions::modal_schedule(
                    entry.overrides.annual_premium,
                    premium_mode,
                );
            let policy = StochasticPassPolicy {
                entry,
                product,
                premium_per_payment,
                payment_interval,
                fractional_months,
            };
            if let Some(&idx) = group_idx_by_key.get(entry.product_key.as_str()) {
                groups[idx].1.push(policy);
            } else {
                let idx = groups.len();
                group_idx_by_key.insert(entry.product_key.as_str(), idx);
                groups.push((entry.product_key.clone(), vec![policy]));
            }
        }

        // The CTE bases of every product key run as ONE parallel pass over
        // (key × basis) jobs' policies, not one small pass per key × basis:
        // a block of many affinity-group keys (issue-age splits) gave each
        // pass only a few dozen policies, and the ramp-up and tail of dozens
        // of small passes idled the pool. Folding stays per job, in policy
        // order, so the reserves are unchanged bitwise.
        struct CteJob<'j, 'a> {
            product_key: &'j str,
            is_iul: bool,
            stochastic: &'a flexible_engine::inner_loop::StochasticInnerConfig,
            group: &'j [StochasticPassPolicy<'j>],
            valuation: &'j InnerLoopValuation<'a>,
            scenarios: &'j [actuarial_math::scenario::generator::GeneratedScenario],
            cte_level: f64,
            monthly_rate: f64,
        }
        let mut jobs: Vec<CteJob<'_, '_>> = Vec::new();
        for (product_key, group) in &groups {
            let inner_config = &inputs.inner_loop_configs[product_key];
            let stochastic_set = inputs.stochastic_scenarios.get(product_key);
            let is_iul = group
                .first()
                .is_some_and(|p| p.product.indexed_crediting.is_some());
            for valuation in &inner_config.valuations {
                // recipe-path-gpvad PR-2: GPVAD-eligible bases reserve on the
                // block-level statistic; everything else keeps PR-4's rule.
                match self.gpvad_source(valuation, stochastic_set.is_some()) {
                    Some(GpvadSource::FanOut(_)) => {
                        self.gpvad_basis(
                            inputs,
                            inner_config,
                            group,
                            valuation,
                            None,
                            block_group_sert,
                            &mut out,
                        );
                        continue;
                    }
                    Some(GpvadSource::OuterFiring) => {
                        self.gpvad_basis(
                            inputs,
                            inner_config,
                            group,
                            valuation,
                            stochastic_set.map(Arc::as_ref),
                            block_group_sert,
                            &mut out,
                        );
                        continue;
                    }
                    None => {}
                }
                let (Some(scenarios), Some(stochastic)) =
                    (stochastic_set, inner_config.stochastic.as_ref())
                else {
                    continue;
                };
                jobs.push(CteJob {
                    product_key: product_key.as_str(),
                    is_iul,
                    stochastic,
                    group,
                    valuation,
                    scenarios,
                    cte_level: stochastic.cte_level,
                    monthly_rate: valuation_monthly_rate(&valuation.assumptions, None),
                });
            }
        }

        // Job-major task order: `collect` preserves it, so each job's results
        // come back as one contiguous run in policy order.
        let tasks: Vec<(usize, &StochasticPassPolicy<'_>)> = jobs
            .iter()
            .enumerate()
            .flat_map(|(j, job)| job.group.iter().map(move |p| (j, p)))
            .collect();
        let project = |&(j, p): &(usize, &StochasticPassPolicy<'_>)| -> Option<Vec<Option<f64>>> {
            let job = &jobs[j];
            let raw = self.compute_stochastic_scenario_reserves(
                p.entry,
                p.product,
                job.valuation,
                p.premium_per_payment,
                p.payment_interval,
                job.scenarios,
            )?;
            Some(
                raw.into_iter()
                    .map(|r| {
                        r.map(|r| {
                            adjust_reserve_to_valuation_date(
                                r,
                                job.monthly_rate,
                                p.fractional_months,
                            ) * p.entry.state.inforce
                        })
                    })
                    .collect(),
            )
        };
        let results: Vec<Option<Vec<Option<f64>>>> = if inputs.parallel {
            tasks.par_iter().map(project).collect()
        } else {
            tasks.iter().map(project).collect()
        };

        // Slice per-job results cleanly, then bucket jobs by the configured
        // `CteAggregationGrouping` (F3) so `Block`, `ProductFamily`, and
        // `ProductKey` apply uniformly on FullEngine as well as SimplifiedKernel.
        let mut job_slices: Vec<&[Option<Vec<Option<f64>>>]> = Vec::with_capacity(jobs.len());
        let mut offset = 0;
        for job in &jobs {
            job_slices.push(&results[offset..offset + job.group.len()]);
            offset += job.group.len();
        }

        // Bucket key: `(basis_name, group_key)` preserving encounter order.
        let mut buckets: Vec<Vec<usize>> = Vec::new();
        let mut bucket_index: HashMap<(String, String), usize> = HashMap::new();
        for (j, job) in jobs.iter().enumerate() {
            let group_key = match self.cte_aggregation_grouping {
                actuarial_math::gpvad::CteAggregationGrouping::ProductKey => {
                    job.product_key.to_string()
                }
                actuarial_math::gpvad::CteAggregationGrouping::ProductFamily => {
                    let family = if job.is_iul { "iul" } else { "ul" };
                    let tpl_json = serde_json::to_string(&job.stochastic.scenario_template)
                        .unwrap_or_default();
                    format!(
                        "{family}:{}:{}:{}:{tpl_json}",
                        job.scenarios.len(),
                        job.stochastic.seed,
                        job.cte_level.to_bits(),
                    )
                }
                actuarial_math::gpvad::CteAggregationGrouping::Block => {
                    let tpl_json = serde_json::to_string(&job.stochastic.scenario_template)
                        .unwrap_or_default();
                    format!(
                        "block:{}:{}:{}:{tpl_json}",
                        job.scenarios.len(),
                        job.stochastic.seed,
                        job.cte_level.to_bits(),
                    )
                }
            };
            let bkey = (job.valuation.basis_name.clone(), group_key);
            if let Some(&bidx) = bucket_index.get(&bkey) {
                buckets[bidx].push(j);
            } else {
                let bidx = buckets.len();
                bucket_index.insert(bkey, bidx);
                buckets.push(vec![j]);
            }
        }

        for bucket_jobs in buckets {
            let lead = &jobs[bucket_jobs[0]];
            // Per-scenario aggregate across all jobs sharing this CTE bucket,
            // folded in deterministic policy order.
            let mut sums = vec![0.0f64; lead.scenarios.len()];
            let mut any = false;
            for &j in &bucket_jobs {
                for values in job_slices[j].iter().flatten() {
                    any = true;
                    for (s, value) in values.iter().enumerate() {
                        if let Some(value) = value {
                            sums[s] += value;
                        }
                    }
                }
            }
            if !any {
                continue;
            }
            let cte = aggregate_cte(&sums, lead.cte_level);
            if cte.tail_indices.is_empty() {
                continue;
            }
            for &j in &bucket_jobs {
                let job = &jobs[j];
                for (policy, values) in job.group.iter().zip(job_slices[j]) {
                    let Some(values) = values else { continue };
                    let allocated = cte
                        .tail_indices
                        .iter()
                        .map(|&s| values[s].unwrap_or(0.0))
                        .sum::<f64>()
                        / cte.tail_indices.len() as f64;
                    out.insert(
                        (
                            policy.entry.policy_id.clone(),
                            job.valuation.basis_name.clone(),
                        ),
                        allocated,
                    );
                }
            }
        }
        out
    }
}

/// recipe-path-gpvad PR-2 (design §2.1): does this recipe value a cash-flow
/// walk that the block GPVAD can fold — a PV-shaped identity recipe or
/// `CashFlowMethod` — and report a single computed value (`max_of` is PR-3)?
pub fn recipe_is_gpvad_shaped(recipe: &ReserveRecipe) -> bool {
    recipe.is_cash_flow_linear()
        || matches!(
            recipe.valuation_premium,
            ValuationPremiumSpec::CashFlowMethod { .. }
        )
}

/// The registry set a GPVAD-shaped recipe fans out over with `cte`
/// aggregation, if any (the fan-out scenario source, design §0).
pub fn recipe_gpvad_fan_out_set(recipe: &ReserveRecipe) -> Option<&str> {
    if !recipe_is_gpvad_shaped(recipe) {
        return None;
    }
    let set = recipe.requires_scenario_set_fanout()?;
    matches!(recipe.aggregation, AggregationSpec::Cte { .. }).then_some(set)
}

impl AlmOrchestrator {
    /// recipe-path-gpvad PR-2 (design §2.1): the scenario source of a
    /// GPVAD-eligible basis, or `None` when the basis keeps its pre-feature
    /// rule. Eligible: the run opted in (`inner_loop.gpvad`), the basis is
    /// not graded, its recipe is GPVAD-shaped ([`recipe_is_gpvad_shaped`]) or
    /// absent (a PV closure), and either the recipe fans out over a registry
    /// set with `cte` aggregation or the product fires stochastically.
    pub(super) fn gpvad_source<'v>(
        &self,
        valuation: &'v InnerLoopValuation<'_>,
        fires_stochastic: bool,
    ) -> Option<GpvadSource<'v>> {
        let cfg = self.gpvad.as_ref().filter(|c| c.enabled)?;
        if self.grade_configs.contains_key(&valuation.basis_name) {
            return None;
        }
        // The outer-firing source is opt-in (D-10) and takes single-value
        // recipes only: a `max_of` under a stochastic firing would need a
        // deterministic DR per scenario, which is not a defined quantity.
        let outer = |single: bool| {
            (fires_stochastic && cfg.outer_firing && single).then_some(GpvadSource::OuterFiring)
        };
        let Some(recipe) = valuation.recipe.as_ref() else {
            return outer(true);
        };
        if !recipe_is_gpvad_shaped(recipe) {
            return None;
        }
        if let Some(set) = recipe_gpvad_fan_out_set(recipe)
            && valuation.scenario_registry.is_some()
        {
            return Some(GpvadSource::FanOut(set));
        }
        outer(matches!(
            recipe.reported_reserve_rule,
            ReportedReserveRule::SingleComputed
        ))
    }

    /// One GPVAD-eligible basis of one product group at one firing (design
    /// §2.2): project every policy with `emit_net_cash_flows` on — once
    /// through the recipe fan-out, or once per hoisted scenario for the
    /// outer-firing source (`stochastic_set`) — build the block's per-scenario
    /// paths once, seed the starting assets, and run
    /// [`block_gpvad_reserve`]. The allocated, calendar-adjusted per-policy
    /// shares land in `out`; the firing's provenance on the orchestrator.
    #[expect(clippy::too_many_arguments)]
    fn gpvad_basis(
        &self,
        inputs: &StochasticBlockInputs<'_, '_>,
        inner_config: &InnerLoopConfig<'_>,
        group: &[StochasticPassPolicy<'_>],
        valuation: &InnerLoopValuation<'_>,
        stochastic_set: Option<&Vec<actuarial_math::scenario::generator::GeneratedScenario>>,
        block_group_sert: Option<
            &HashMap<
                String,
                HashMap<
                    flexible_engine::Vm20ReservingCategory,
                    flexible_engine::GroupExclusionDecision,
                >,
            >,
        >,
        out: &mut HashMap<(String, String), f64>,
    ) {
        let Some(gpvad) = self.gpvad.as_ref() else {
            return;
        };
        let Some(first_policy) = group.first() else {
            return;
        };
        let basis = valuation.basis_name.as_str();
        let recipe = valuation.recipe.as_ref();
        let npr_index = recipe.and_then(|r| {
            r.floors
                .stack
                .iter()
                .position(|f| matches!(f, FloorKind::NetPremiumReserve { .. }))
        });

        // All policies in `group` share one `product_key` and hence one VM-20
        // reserving category; resolve group SERT once outside `par_iter()`.
        let group_cat = first_policy.product.effective_vm20_category();
        let owned_group_sert;
        let cached_group_sert: Option<&flexible_engine::GroupExclusionDecision> =
            if let Some(map) = block_group_sert {
                map.get(basis).and_then(|m| m.get(&group_cat))
            } else {
                owned_group_sert = self.cached_group_sert_decision(
                    basis,
                    inputs.block_id,
                    group_cat,
                    inputs.alm_month,
                );
                owned_group_sert.as_ref()
            };
        if cached_group_sert.is_some_and(|d| d.is_pass()) {
            // Excluded by group-level VM-20 SERT: do not fold into block GPVAD SR;
            // let the per-policy walk hold the deterministic DR with SERT metadata.
            return;
        }

        let val_date_str = inputs.valuation_date.format("%Y-%m-%d").to_string();
        let inner_engine = self.inner_loop_engine();

        // Precompute firing-invariant inflation series and non-audit emitting
        // valuation once per group instead of per policy.
        let shared_emitting: Option<InnerLoopValuation<'_>> = if stochastic_set.is_none() {
            let mut assumptions = valuation.assumptions.clone();
            assumptions.emit_net_cash_flows = true;
            assumptions.expense_inflation_series = firing_inflation_series(
                assumptions.expenses,
                inputs.economic_scenario,
                inputs.alm_month,
            );
            Some(scenario_valuation_for(assumptions, valuation))
        } else {
            None
        };

        // ── Project every policy with emission on ──
        let project = |p: &StochasticPassPolicy<'_>| -> Option<GpvadPolicyProjection> {
            let is_audit = !self.audit_policy_ids.is_empty()
                && self.audit_policy_ids.contains(&p.entry.policy_id);
            match stochastic_set {
                None => {
                    // Fan-out: one dispatcher call yields every scenario.
                    let base_emitting = shared_emitting.as_ref().expect("built for fan-out");
                    let audit_emitting;
                    let emitting: &InnerLoopValuation<'_> = if is_audit {
                        let mut assumptions = base_emitting.assumptions.clone();
                        assumptions.audit = true;
                        assumptions.policy_id.clone_from(&p.entry.policy_id);
                        audit_emitting = Some(scenario_valuation_for(assumptions, valuation));
                        audit_emitting.as_ref().unwrap()
                    } else {
                        base_emitting
                    };
                    let result = inner_engine
                        .project_inner_loop_with_face_amount_recipe_aware_with_sert(
                            &p.entry.state,
                            p.product,
                            emitting,
                            p.premium_per_payment,
                            p.payment_interval,
                            p.entry.overrides.face_amount,
                            self.at_issue_solve_injection(
                                &inner_engine,
                                &p.entry.product_key,
                                p.product,
                                emitting,
                                p.premium_per_payment,
                                p.payment_interval,
                                p.entry.overrides.face_amount,
                                p.entry.state.issue_year,
                                emitting.assumptions.expense_inflation_series.is_some(),
                            )
                            .as_deref(),
                            None,
                            true,
                            cached_group_sert,
                            Some(val_date_str.as_str()),
                            None,
                        )
                        .map_err(|e| {
                            inputs.collector.alm_reserve_failed(
                                inputs.block_id,
                                &p.entry.policy_id,
                                basis,
                                inputs.alm_month,
                                &format!("GPVAD fan-out firing failed: {e}"),
                            );
                        })
                        .ok()?;
                    let mut breakdown = result.breakdown?;
                    // A policy whose SET short-circuited the fan-out has no
                    // per-scenario detail: it keeps its own (DR) reserve on the
                    // per-policy walk — the D-7 deviation, recorded.
                    let per = breakdown.scenario_breakdowns.as_mut()?;
                    let scenario_names: Vec<String> = per
                        .iter()
                        .map(|b| b.scenario_name.clone())
                        .collect::<Option<Vec<_>>>()?;
                    // Move net_cash_flows out of `breakdown` for non-audit
                    // policies so we avoid cloning the multi-GB cash-flow cube.
                    let vectors = if is_audit {
                        per.iter().map(|b| b.net_cash_flows.clone()).collect()
                    } else {
                        per.iter_mut().map(|b| b.net_cash_flows.take()).collect()
                    };
                    Some(GpvadPolicyProjection {
                        vectors,
                        scenario_names,
                        npr_floor: npr_index.and_then(|i| breakdown.floor_values.get(i).copied()),
                        breakdown: Some(breakdown),
                    })
                }
                Some(scenarios) => {
                    let results = self.project_policy_under_scenarios(
                        p.entry,
                        p.product,
                        valuation,
                        p.premium_per_payment,
                        p.payment_interval,
                        scenarios,
                        true,
                    );
                    if results.iter().all(Option::is_none) {
                        return None;
                    }
                    let npr_floor = results.iter().flatten().find_map(|r| {
                        r.breakdown
                            .as_ref()
                            .and_then(|b| npr_index.and_then(|i| b.floor_values.get(i).copied()))
                    });
                    let vectors = results
                        .into_iter()
                        .map(|r| r.and_then(|r| r.net_cash_flows))
                        .collect();
                    Some(GpvadPolicyProjection {
                        vectors,
                        scenario_names: Vec::new(),
                        npr_floor,
                        breakdown: None,
                    })
                }
            }
        };
        let projections: Vec<Option<GpvadPolicyProjection>> = if inputs.parallel {
            group.par_iter().map(project).collect()
        } else {
            group.iter().map(project).collect()
        };

        // ── The scenario set the block shares ──
        let owned_refs: Vec<&actuarial_math::scenario::generator::GeneratedScenario>;
        let scenario_refs: Vec<&actuarial_math::scenario::generator::GeneratedScenario> =
            match stochastic_set {
                Some(set) => set.iter().collect(),
                None => {
                    let Some(names) = projections
                        .iter()
                        .flatten()
                        .map(|pr| &pr.scenario_names)
                        .next()
                    else {
                        return;
                    };
                    let Some(registry) = valuation.scenario_registry else {
                        return;
                    };
                    let Some(refs) = names
                        .iter()
                        .map(|n| registry.get(n))
                        .collect::<Option<Vec<_>>>()
                    else {
                        return;
                    };
                    owned_refs = refs;
                    owned_refs.clone()
                }
            };
        // Every contributing policy must have projected the same set in the
        // same order (REQ-403); a policy that did not is excluded and reported.
        let canonical: Option<&Vec<String>> = projections
            .iter()
            .flatten()
            .map(|pr| &pr.scenario_names)
            .next();
        let mut usable: Vec<Option<&GpvadPolicyProjection>> = Vec::with_capacity(group.len());
        for (p, pr) in group.iter().zip(&projections) {
            match pr {
                Some(pr) if canonical.is_some_and(|c| c == &pr.scenario_names) => {
                    usable.push(Some(pr))
                }
                Some(_) => {
                    inputs.collector.alm_reserve_failed(
                        inputs.block_id,
                        &p.entry.policy_id,
                        basis,
                        inputs.alm_month,
                        "gpvad: policy projected a different scenario set than the block",
                    );
                    usable.push(None);
                }
                None => usable.push(None),
            }
        }
        let horizon = usable
            .iter()
            .flatten()
            .flat_map(|pr| pr.vectors.iter().flatten().map(Vec::len))
            .max()
            .unwrap_or(0);
        if horizon == 0 || scenario_refs.is_empty() {
            return;
        }

        // ── Paths, once per (basis, firing) ──
        let naer = recipe.and_then(|r| match &r.valuation_premium {
            ValuationPremiumSpec::CashFlowMethod { naer_config, .. } => naer_config.as_ref(),
            _ => None,
        });
        let paths =
            BlockScenarioPaths::vm20(&scenario_refs, horizon, naer, inputs.block_earned_annual);
        let cte_level = match stochastic_set {
            Some(_) => inner_config.stochastic.as_ref().map(|s| s.cte_level),
            None => recipe.and_then(|r| match r.aggregation {
                AggregationSpec::Cte { level } => Some(level),
                _ => None,
            }),
        };
        let Some(cte_level) = cte_level else { return };

        // ── Starting assets (design §2.4) ──
        let monthly_rate = valuation_monthly_rate(&valuation.assumptions, None);
        let adjusted = |raw: f64, p: &StochasticPassPolicy<'_>| {
            adjust_reserve_to_valuation_date(raw, monthly_rate, p.fractional_months)
                * p.entry.state.inforce
        };
        let starting_assets = match gpvad.starting_asset_basis {
            StartingAssetBasis::Explicit => {
                StartingAssets::explicit(inputs.starting_assets_explicit)
            }
            StartingAssetBasis::Npr => {
                let mut sum = 0.0;
                for (p, pr) in group.iter().zip(&usable) {
                    let Some(pr) = pr else { continue };
                    match pr.npr_floor {
                        Some(npr) => sum += adjusted(npr, p),
                        None => {
                            inputs.collector.alm_reserve_failed(
                                inputs.block_id,
                                &p.entry.policy_id,
                                basis,
                                inputs.alm_month,
                                "gpvad: starting_asset_basis = npr but the recipe carries no \
                                 net_premium_reserve floor",
                            );
                            return;
                        }
                    }
                }
                StartingAssets::npr(sum)
            }
            StartingAssetBasis::DeterministicReserve => {
                let Some(dr_basis) = gpvad.deterministic_reserve_basis.as_deref() else {
                    return;
                };
                let Some(dr_valuation) = inner_config
                    .valuations
                    .iter()
                    .find(|v| v.basis_name == dr_basis)
                else {
                    inputs.collector.record(crate::diagnostics::Diagnostic {
                        severity: crate::diagnostics::Severity::Warning,
                        category: crate::diagnostics::DiagnosticCategory::ReserveCalculationFailed,
                        context: crate::diagnostics::DiagnosticContext::alm(
                            inputs.block_id,
                            inputs.alm_month,
                        ),
                        message: format!(
                            "gpvad: deterministic_reserve_basis '{dr_basis}' is not a basis of \
                             this product; basis '{basis}' not reserved"
                        ),
                    });
                    return;
                };
                let eval_dr = |(p, pr): (
                    &StochasticPassPolicy<'_>,
                    &Option<&GpvadPolicyProjection>,
                )|
                 -> f64 {
                    if pr.is_none() {
                        return 0.0;
                    }
                    let Ok(dr) = inner_engine.project_inner_loop_with_face_amount_recipe_aware(
                        &p.entry.state,
                        p.product,
                        dr_valuation,
                        p.premium_per_payment,
                        p.payment_interval,
                        p.entry.overrides.face_amount,
                        self.at_issue_solve_injection(
                            &inner_engine,
                            &p.entry.product_key,
                            p.product,
                            dr_valuation,
                            p.premium_per_payment,
                            p.payment_interval,
                            p.entry.overrides.face_amount,
                            p.entry.state.issue_year,
                            false,
                        )
                        .as_deref(),
                    ) else {
                        return 0.0;
                    };
                    adjusted(dr.reserve, p)
                };
                let dr_values: Vec<f64> = if inputs.parallel {
                    group
                        .par_iter()
                        .zip(usable.par_iter())
                        .map(eval_dr)
                        .collect()
                } else {
                    group.iter().zip(usable.iter()).map(eval_dr).collect()
                };
                let sum: f64 = dr_values.into_iter().sum();
                StartingAssets::deterministic_reserve(sum)
            }
        };

        // ── The block reserve (zero-copy borrowed slices) ──
        let borrowed_vectors: Vec<Option<&[Option<Vec<f64>>]>> = usable
            .iter()
            .map(|pr| pr.map(|pr| pr.vectors.as_slice()))
            .collect();
        let inforce: Vec<f64> = group.iter().map(|p| p.entry.state.inforce).collect();
        let account_values: Vec<f64> = group.iter().map(|p| p.entry.state.account_value).collect();
        let Some(outcome) = block_gpvad_reserve_slices(&BlockGpvadSliceInputs {
            vectors: &borrowed_vectors,
            inforce: &inforce,
            account_values: &account_values,
            paths: &paths,
            starting_assets,
            cte_level,
            allocation_basis: gpvad.allocation_basis,
            timing: CashFlowTiming::BeginningOfMonth,
        }) else {
            return;
        };
        tracing::info!(
            block = inputs.block_id,
            month = inputs.alm_month,
            basis,
            policies = outcome.contributing_policies,
            scenarios = scenario_refs.len(),
            reserve = format!("{:.2}", outcome.reserve),
            starting_assets = format!("{:.2}", starting_assets.amount),
            allocation = outcome.allocation_used.as_str(),
            "block GPVAD reserve computed (recipe path)",
        );
        // D-9: the calendar adjustment on the allocated amount; inforce is
        // already inside the folded vectors. `None` for a policy the block
        // did not reserve.
        let sr_share: Vec<Option<f64>> = group
            .iter()
            .zip(outcome.allocated.iter().zip(&usable))
            .map(|(p, (allocated, pr))| {
                pr.map(|_| {
                    adjust_reserve_to_valuation_date(*allocated, monthly_rate, p.fractional_months)
                })
            })
            .collect();
        let block_sr: f64 = sr_share.iter().flatten().sum();

        // ── PR-3 (REQ-301): the reported reserve at the block under `max_of` ──
        // Σ NPR, Σ DR (each policy's dispatcher components, adjusted), the
        // block SR; the max over the recipe's listed components; allocated on
        // the SR's shares (account value when the SR allocated nothing).
        let mut block_components: std::collections::BTreeMap<String, f64> =
            std::collections::BTreeMap::new();
        let posted: Vec<Option<f64>> = match recipe.map(|r| &r.reported_reserve_rule) {
            Some(ReportedReserveRule::MaxOf { components }) => {
                let component = |p: &StochasticPassPolicy<'_>,
                                 pr: Option<&GpvadPolicyProjection>,
                                 which: ReserveComponent|
                 -> Option<f64> {
                    pr?.breakdown
                        .as_ref()?
                        .reported_reserve_components
                        .as_ref()?
                        .get(&which)
                        .map(|&raw| adjusted(raw, p))
                };
                let per_policy: Vec<Option<(Option<f64>, Option<f64>)>> = group
                    .iter()
                    .zip(&usable)
                    .map(|(p, pr)| {
                        pr.map(|pr| {
                            (
                                component(p, Some(pr), ReserveComponent::Npr),
                                component(p, Some(pr), ReserveComponent::Dr),
                            )
                        })
                    })
                    .collect();
                let npr: f64 = per_policy.iter().flatten().filter_map(|c| c.0).sum();
                let dr: f64 = per_policy.iter().flatten().filter_map(|c| c.1).sum();
                let value_of = |c: &ReserveComponent| match c {
                    ReserveComponent::Npr => npr,
                    ReserveComponent::Dr => dr,
                    ReserveComponent::Sr => block_sr,
                };
                let reported = components
                    .iter()
                    .map(value_of)
                    .fold(f64::NEG_INFINITY, f64::max);
                for c in components {
                    block_components.insert(
                        match c {
                            ReserveComponent::Npr => "npr",
                            ReserveComponent::Dr => "dr",
                            ReserveComponent::Sr => "sr",
                        }
                        .into(),
                        value_of(c),
                    );
                }
                block_components.insert("reported".into(), reported);
                // Sub-bases the per-policy walk would have emitted
                // (`emit_reserve_components`): `{basis}_npr/_dr/_sr`, for the
                // components the recipe lists.
                for ((p, comps), share) in group.iter().zip(&per_policy).zip(&sr_share) {
                    let Some((npr_p, dr_p)) = comps else { continue };
                    if let Some(v) = npr_p {
                        out.insert((p.entry.policy_id.clone(), format!("{basis}_npr")), *v);
                    }
                    if let Some(v) = dr_p {
                        out.insert((p.entry.policy_id.clone(), format!("{basis}_dr")), *v);
                    }
                    if components.contains(&ReserveComponent::Sr) {
                        out.insert(
                            (p.entry.policy_id.clone(), format!("{basis}_sr")),
                            share.unwrap_or(0.0),
                        );
                    }
                }
                let weights: Vec<f64> = if block_sr > 0.0 {
                    sr_share.iter().map(|s| s.unwrap_or(0.0).max(0.0)).collect()
                } else {
                    group
                        .iter()
                        .zip(&usable)
                        .map(|(p, pr)| {
                            pr.map(|_| p.entry.state.account_value.max(0.0) * p.entry.state.inforce)
                                .unwrap_or(0.0)
                        })
                        .collect()
                };
                let shares = actuarial_math::gpvad::AllocationBasis::AccountValue
                    .allocate(reported, &weights)
                    .expect("account_value weights");
                usable
                    .iter()
                    .zip(shares)
                    .map(|(pr, share)| pr.map(|_| share))
                    .collect()
            }
            _ => sr_share.clone(),
        };
        for (p, value) in group.iter().zip(&posted) {
            if let Some(value) = value {
                out.insert((p.entry.policy_id.clone(), basis.to_string()), *value);
            }
        }
        // Audit persistence of the fan-out breakdowns (T-5b.2 parity), with
        // the block statistic attached (PR-3) so the audit record ties the
        // posted share to what the block reserved.
        for ((p, pr), value) in group.iter().zip(projections.iter()).zip(&posted) {
            if let Some(pr) = pr
                && self.audit_policy_ids.contains(&p.entry.policy_id)
                && let Some(bd) = pr.breakdown.as_ref()
                && let Ok(mut map) = self.audit_reserve_breakdowns.lock()
            {
                map.entry((
                    p.entry.policy_id.clone(),
                    inputs.alm_month,
                    basis.to_string(),
                ))
                .or_insert_with(|| {
                    let mut bd = bd.clone();
                    bd.block_gpvad = Some(flexible_engine::breakdown::BlockGpvadAudit {
                        scenario_reserves: outcome.scenario_reserves.clone(),
                        starting_assets: starting_assets.amount,
                        stochastic_reserve: block_sr,
                        cte_level,
                        allocated: value.unwrap_or(0.0),
                        components: block_components.clone(),
                    });
                    bd
                });
            }
        }
        let pk = format!("{}_m{}_{basis}", inputs.block_id, inputs.alm_month);
        self.record_provenance_entries(
            [(pk, outcome.provenance)],
            inputs.collector,
            inputs.block_id,
            inputs.alm_month,
        );
    }
}

impl AlmOrchestrator {
    /// recipe-path-gpvad PR-2: opt the run's GPVAD-eligible bases onto the
    /// block-level GPVAD statistic (`inner_loop.gpvad`). `None` (the default)
    /// leaves every basis on its pre-feature rule.
    pub fn set_gpvad_config(&mut self, config: Option<GpvadReserveConfig>) {
        self.gpvad = config;
    }
}

/// One product key's generated inner-loop scenario set, shared by reference.
pub(super) type ScenarioSet = Arc<Vec<actuarial_math::scenario::generator::GeneratedScenario>>;

/// Build the per-product-key stochastic scenario sets for one block firing
/// (perf-audit hoist): the scenario config depends only on `(seed, alm_month,
/// factor state)` — identical for every policy sharing a product key — so each
/// set is generated ONCE here and shared across the policy loop instead of
/// being regenerated per policy × basis.
///
/// Only product keys that will actually reserve stochastically this firing
/// (in-force policy, stochastic config present, frequency fires) get an entry.
/// A key whose generation fails is absent — the policy loop then skips it,
/// matching the old per-policy `None` behavior.
pub(super) fn build_stochastic_scenario_sets<'a>(
    policies: &[PolicyStateEntry],
    inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
    factor_values: Option<[f64; 3]>,
    alm_month: u32,
    dispatched_ids: &HashSet<String>,
) -> HashMap<String, ScenarioSet> {
    let mut sets = HashMap::new();
    let Some(factors) = factor_values else {
        return sets;
    };
    // Product keys with identical stochastic configs generate identical sets:
    // generation reads only the template, seed and count, plus this firing's
    // factors and month, which every key here shares. Affinity-group keys
    // typically inherit the one run-level config, so each distinct config is
    // generated once and its set shared. A failed generation is kept (`None`)
    // so it is not retried.
    let mut by_config: HashMap<String, Option<ScenarioSet>> = HashMap::new();
    for entry in policies {
        if !entry.state.is_inforce()
            || dispatched_ids.contains(&entry.policy_id)
            || sets.contains_key(&entry.product_key)
        {
            continue;
        }
        let Some(inner_config) = inner_loop_configs.get(&entry.product_key) else {
            continue;
        };
        if !inner_config
            .frequency
            .should_fire_for(alm_month, entry.state.policy_month)
        {
            continue;
        }
        if let Some(stochastic) = &inner_config.stochastic {
            // An unserializable config (none today) just doesn't share.
            let identity = serde_json::to_string(&(
                &stochastic.scenario_template,
                stochastic.seed,
                stochastic.num_scenarios,
            ))
            .unwrap_or_else(|_| format!("unshared:{}", entry.product_key));
            let set = by_config
                .entry(identity)
                .or_insert_with(|| {
                    generate_inner_scenarios(stochastic, factors, alm_month).map(Arc::new)
                })
                .clone();
            if let Some(set) = set {
                sets.insert(entry.product_key.clone(), set);
            }
        }
    }
    sets
}

/// Outcome of a graded recipe reserve at one (policy, basis, firing)
/// (reserve-horizon-grading PR-3b2b). All values are pre valuation-date
/// adjustment / inforce scaling.
pub(super) struct GradedOutcome {
    /// The reserve the basis reports (zone 1: full `max(NPR,DR,SR)`; zones 2–3:
    /// `max(NPR, DR, graded_SR)`).
    pub(super) reported: f64,
    /// Net premium reserve component — `None` when the recipe carries no `Npr`
    /// (emitted only when present, mirroring `emit_reserve_components` so a
    /// graded run adds no keys the ungraded run lacks).
    pub(super) npr: Option<f64>,
    /// Deterministic reserve component — `None` when the recipe carries no `Dr`.
    pub(super) dr: Option<f64>,
    /// Stochastic reserve component — raw in zone 1, graded in zones 2–3.
    pub(super) sr: f64,
}

/// Add a graded reserve outcome to a per-policy reserve map: the reported
/// reserve under the basis's own key plus the NPR/DR/SR components as separate
/// captured bases, each adjusted to the valuation date and inforce-scaled.
/// Shared by the sequential and parallel reserve loops so they cannot diverge.
fn add_graded_outcome(
    reserves: &mut HashMap<String, f64>,
    basis_name: &str,
    outcome: &GradedOutcome,
    monthly_rate: f64,
    fractional_months: f64,
    inforce: f64,
) {
    let mut add = |key: String, raw: f64| {
        let adjusted = adjust_reserve_to_valuation_date(raw, monthly_rate, fractional_months);
        *reserves.entry(key).or_insert(0.0) += adjusted * inforce;
    };
    add(basis_name.to_string(), outcome.reported);
    if let Some(npr) = outcome.npr {
        add(format!("{basis_name}_npr"), npr);
    }
    if let Some(dr) = outcome.dr {
        add(format!("{basis_name}_dr"), dr);
    }
    add(format!("{basis_name}_sr"), outcome.sr);
}

/// The rate the calendar-date step accrues at: the valuation basis's
/// discount rate, monthly, or the per-firing override of it. A reserve is
/// valued at its basis's discount rate, so the fraction of a month between
/// the policy-month grid and the calendar valuation date accrues at the same
/// rate (`spec/reserve-carry-path` design §4a; decided 2026-09-16 — it was
/// the credited rate before).
pub(super) fn valuation_monthly_rate(
    assumptions: &FlexibleAssumptions<'_>,
    discount_override: Option<f64>,
) -> f64 {
    let annual = discount_override.unwrap_or(assumptions.discount_rate);
    actuarial_math::interest::monthly_equivalent(annual)
}

type ReinsCreditSink<'a> = (&'a str, f64, &'a mut BTreeMap<String, HashMap<String, f64>>);

enum ObsSink<'a> {
    Full(&'a mut Vec<actuarial_math::common::ProducedReserveObservation>),
    Compact(&'a mut Vec<CompactReserveObs>),
}

impl<'a> ObsSink<'a> {
    fn from_owner(owner: &'a mut Phase5ReserveObs) -> Self {
        match owner {
            Phase5ReserveObs::Full(v) => Self::Full(v),
            Phase5ReserveObs::Compact(v) => Self::Compact(v),
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn push(
        &mut self,
        ctx: &PolicyReserveObsCtx<'_>,
        basis: ObsBasis,
        basis_name: &str,
        kind: actuarial_math::common::ProducedReserveKind,
        amount: f64,
        source_month: Option<u32>,
        source_date: Option<NaiveDate>,
        execution_path: &'static str,
    ) {
        match self {
            Self::Full(out) => out.push(actuarial_math::common::ProducedReserveObservation {
                scenario_id: ctx.scenario_id,
                block_id: ctx.block_id.to_string(),
                month: ctx.month,
                policy_id: ctx.policy_id.to_string(),
                basis: basis_name.to_string(),
                produced_kind: kind,
                amount,
                source_month,
                source_date,
                method: String::new(),
                edition: String::new(),
                execution_path: execution_path.to_string(),
            }),
            Self::Compact(out) => out.push(CompactReserveObs {
                policy_idx: ctx.policy_idx,
                basis,
                kind,
                amount,
                source_month,
                source_date,
                execution_path,
            }),
        }
    }
}

struct PolicyReserveObsCtx<'a> {
    scenario_id: usize,
    block_id: &'a str,
    month: u32,
    valuation_date: NaiveDate,
    policy_id: &'a str,
    policy_idx: usize,
    inner_config: &'a InnerLoopConfig<'a>,
    carry_slots: Option<&'a [Option<super::carry::CarryEntry>]>,
    default_execution_path: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReserveIntervalKind {
    Firing,
    Carry,
    NoWork,
}

struct CarryBasisIndex<'a> {
    names: Vec<&'a str>,
    cov_slots: Vec<Option<usize>>,
    cov_slot_by_name: HashMap<&'a str, usize>,
    product_slots: HashMap<&'a str, Option<Vec<usize>>>,
    eligible_global: bool,
}

impl<'a> CarryBasisIndex<'a> {
    fn build(
        configs: &'a HashMap<String, InnerLoopConfig<'_>>,
        coverage: &super::reserve_backstops::StochasticCoverageTracker<'_>,
        eligible_global: bool,
    ) -> Self {
        let mut names = Vec::new();
        let mut name_to_slot: HashMap<&'a str, usize> = HashMap::new();
        let mut cov_slots = Vec::new();
        let mut cov_slot_by_name = HashMap::new();
        let mut product_slots = HashMap::with_capacity(configs.len());
        for (prod_key, cfg) in configs {
            let mut slots = Vec::with_capacity(cfg.valuations.len());
            let mut has_dup = false;
            for (vi, v) in cfg.valuations.iter().enumerate() {
                let name = v.basis_name.as_str();
                if cfg.valuations[..vi].iter().any(|p| p.basis_name == name) {
                    has_dup = true;
                }
                let gslot = *name_to_slot.entry(name).or_insert_with(|| {
                    let s = names.len();
                    names.push(name);
                    let cs = coverage.basis_slot(name);
                    cov_slots.push(cs);
                    if let Some(c) = cs {
                        cov_slot_by_name.insert(name, c);
                    }
                    s
                });
                slots.push(gslot);
            }
            product_slots.insert(prod_key.as_str(), (!has_dup).then_some(slots));
        }
        Self {
            names,
            cov_slots,
            cov_slot_by_name,
            product_slots,
            eligible_global,
        }
    }
}

struct IndexedCarryChunk {
    reserves: Vec<Option<f64>>,
    movements: Vec<Option<ReserveMovement>>,
    dirty: bool,
}

impl IndexedCarryChunk {
    fn new(num_bases: usize) -> Self {
        Self {
            reserves: vec![None; num_bases],
            movements: vec![None; num_bases],
            dirty: false,
        }
    }

    #[inline]
    fn record(
        &mut self,
        slot: usize,
        basis: &str,
        amount: f64,
        mv: ReserveMovement,
        total_reserves: &HashMap<String, f64>,
        movements: &HashMap<String, ReserveMovement>,
    ) {
        match &mut self.reserves[slot] {
            Some(r) => *r += amount,
            None => {
                let seeded = if !total_reserves.is_empty()
                    && let Some(&prev) = total_reserves.get(basis)
                {
                    prev + amount
                } else {
                    amount
                };
                self.reserves[slot] = Some(seeded);
            }
        }
        self.record_movement(slot, basis, mv, movements);
    }

    #[inline]
    fn record_movement(
        &mut self,
        slot: usize,
        basis: &str,
        mv: ReserveMovement,
        movements: &HashMap<String, ReserveMovement>,
    ) {
        match &mut self.movements[slot] {
            Some(m) => AlmOrchestrator::merge_reserve_movement(m, mv),
            None => {
                let seeded = if !movements.is_empty()
                    && let Some(prev) = movements.get(basis)
                {
                    let mut combined = prev.clone();
                    AlmOrchestrator::merge_reserve_movement(&mut combined, mv);
                    combined
                } else {
                    mv
                };
                self.movements[slot] = Some(seeded);
            }
        }
        self.dirty = true;
    }

    fn flush(
        &mut self,
        names: &[&str],
        total_reserves: &mut HashMap<String, f64>,
        movements: &mut HashMap<String, ReserveMovement>,
    ) {
        if !self.dirty {
            return;
        }
        for (slot, &basis) in names.iter().enumerate() {
            if let Some(v) = self.reserves[slot].take() {
                if let Some(entry) = total_reserves.get_mut(basis) {
                    *entry = v;
                } else {
                    total_reserves.insert(basis.to_string(), v);
                }
            }
            if let Some(mv) = self.movements[slot].take() {
                if let Some(entry) = movements.get_mut(basis) {
                    *entry = mv;
                } else {
                    movements.insert(basis.to_string(), mv);
                }
            }
        }
        self.dirty = false;
    }
}

struct ChunkReserveOutcome {
    reserves: HashMap<String, f64>,
    reinsurance_credits_by_treaty: BTreeMap<String, HashMap<String, f64>>,
    movements: HashMap<String, ReserveMovement>,
    dur_acc: LiabilityDurationAccumulator,
    grade_anchor_updates: Vec<((String, String), GradeAnchors)>,
    carried_coverage: Vec<(usize, usize)>,
    carried_coverage_named: Vec<(usize, String)>,
    reserve_observations: Phase5ReserveObs,
    any_fired: bool,
    any_carried: bool,
    carry_fast_count: u64,
    carry_fallback_count: u64,
}

/// Result of a block reserve firing: per-basis totals plus the optional
/// PV-weighted best-estimate liability duration (R6). `liability_duration`
/// is `None` on every run without `dynamic.duration_targeting` (the
/// best-estimate basis never accumulates), keeping the portfolio field
/// untouched and the run byte-identical (NFR-001).
pub(super) struct BlockReserveOutcome {
    pub(super) reserves: HashMap<String, f64>,
    /// Per-treaty coinsurance reserve credits (`treaty_id -> basis -> credit`),
    /// empty when reinsurance is unconfigured (`spec/reinsurance-engine-wiring` REQ-301).
    pub(super) reinsurance_credits_by_treaty: BTreeMap<String, HashMap<String, f64>>,
    /// `spec/reserve-carry-path` FR-5: per-basis movement split and
    /// provenance for `reserves`.
    pub(super) movements: HashMap<String, ReserveMovement>,
    /// The value written to the portfolio — whichever measure `statistic` chose.
    pub(super) liability_duration: Option<f64>,
    /// Both measures, for the gap diagnostic (REQ-608a). Carried separately
    /// because `liability_duration` is already the *chosen* one, and a
    /// diagnostic that could see only the choice could not show what the other
    /// choice would have done.
    pub(super) liability_measures: LiabilityDurationMeasures,
    /// Per-policy produced reserve observations captured during this block-month (`#641`, `#797b`).
    pub(super) reserve_observations: Phase5ReserveObs,
    /// Policies satisfied via block-level stochastic dispatch (`#641`).
    pub(super) dispatched_ids: HashSet<String>,
    /// Mutually exclusive timing classification for this block-month (`#797c`).
    pub(super) interval_kind: ReserveIntervalKind,
}

/// Emit the per-policy reserve components (`NPR` / `DR` / `SR`) carried on a
/// Phase-14 `MaxOf` breakdown as **separate captured bases** (`"{basis}_npr"`,
/// `"{basis}_dr"`, `"{basis}_sr"`), adjusted to the valuation date and
/// inforce-scaled identically to the parent reserve.
///
/// This is **additive** (reserve-horizon-grading PR-3b1): it adds informational
/// component keys so the SR→DR convergence is visible per period in
/// `block_reserve_monthly`, while leaving the parent `reported_reserve` (the
/// per-policy `max`, posted under the basis's own key) untouched — so all
/// pre-existing reserve totals are byte-identical. No-op for any breakdown
/// without `reported_reserve_components` (every non-`MaxOf` path).
pub(super) fn emit_reserve_components(
    reserves: &mut HashMap<String, f64>,
    basis_name: &str,
    breakdown: Option<&ReserveBreakdown>,
    monthly_rate: f64,
    fractional_months: f64,
    inforce: f64,
) {
    let Some(components) = breakdown.and_then(|b| b.reported_reserve_components.as_ref()) else {
        return;
    };
    for (component, &raw) in components {
        let adjusted = adjust_reserve_to_valuation_date(raw, monthly_rate, fractional_months);
        let scaled = adjusted * inforce;
        let suffix = match component {
            ReserveComponent::Npr => "npr",
            ReserveComponent::Dr => "dr",
            ReserveComponent::Sr => "sr",
        };
        *reserves
            .entry(format!("{basis_name}_{suffix}"))
            .or_insert(0.0) += scaled;
    }
}

fn recipe_uses_statutory_group_sert(recipe: &ReserveRecipe) -> bool {
    matches!(
        &recipe.stochastic_exclusion,
        flexible_engine::reserve_recipe::StochasticExclusionSpec::Test {
            test: flexible_engine::reserve_recipe::ExclusionTest::Ratio {
                baseline_scenario: Some(_),
                ..
            },
        }
    )
}

impl AlmOrchestrator {
    /// Look up a cached annual group-level VM-20 SERT decision for
    /// `(basis_name, block_id, category)` valid at `alm_month` (`[m_sert, m_sert + 12)`).
    pub(super) fn cached_group_sert_decision(
        &self,
        basis_name: &str,
        block_id: &str,
        category: flexible_engine::Vm20ReservingCategory,
        alm_month: u32,
    ) -> Option<flexible_engine::GroupExclusionDecision> {
        let state = self.scenario_state();
        let cache = state.group_sert_cache.lock().ok()?;
        let (eval_month, decision) =
            cache.get(&(basis_name.to_owned(), block_id.to_owned(), category))?;
        (alm_month >= *eval_month && alm_month < eval_month.saturating_add(12))
            .then(|| decision.clone())
    }

    /// Ensure annual group-level VM-20 SERT outcomes are evaluated and cached for
    /// every `(basis_name, Vm20ReservingCategory)` group firing in `block_id` at
    /// `alm_month`, returning a lock-free map for per-policy dispatch.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn resolve_block_group_sert(
        &self,
        block_id: &str,
        policies: &[PolicyStateEntry],
        dispatched_ids: &HashSet<String>,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
        alm_month: u32,
        valuation_date: NaiveDate,
        val_date_str: &str,
        reserve_ctx: &ReserveComputeContext<'_>,
        collector: &DiagnosticCollector,
    ) -> HashMap<
        String,
        HashMap<flexible_engine::Vm20ReservingCategory, flexible_engine::GroupExclusionDecision>,
    > {
        let mut out: HashMap<
            String,
            HashMap<
                flexible_engine::Vm20ReservingCategory,
                flexible_engine::GroupExclusionDecision,
            >,
        > = HashMap::new();
        let has_any = inner_loop_configs.values().any(|cfg| {
            cfg.valuations
                .iter()
                .filter_map(|v| v.recipe.as_ref())
                .any(recipe_uses_statutory_group_sert)
        });
        if !has_any {
            return out;
        }

        // Collect distinct `(basis_name, category)` groups triggered by at least
        // one firing in-force policy in deterministic order.
        let mut triggered: std::collections::BTreeSet<(
            String,
            flexible_engine::Vm20ReservingCategory,
        )> = std::collections::BTreeSet::new();
        for entry in policies {
            if !entry.state.is_inforce() || dispatched_ids.contains(&entry.policy_id) {
                continue;
            }
            let Some(inner_config) = inner_loop_configs.get(&entry.product_key) else {
                continue;
            };
            if !inner_config
                .frequency
                .should_fire_for(alm_month, entry.state.policy_month)
            {
                continue;
            }
            let Some(product) = self
                .products
                .get(&entry.product_key)
                .and_then(|p| p.as_universal_life())
            else {
                continue;
            };
            let cat = product.effective_vm20_category();
            for valuation in &inner_config.valuations {
                if valuation
                    .recipe
                    .as_ref()
                    .is_some_and(recipe_uses_statutory_group_sert)
                {
                    triggered.insert((valuation.basis_name.clone(), cat));
                }
            }
        }

        let inner_engine = self.inner_loop_engine();
        let max_default = inner_engine.config().max_projection_months;
        let last_block_earned = reserve_ctx
            .earned_rate_history
            .last()
            .copied()
            .unwrap_or(0.0);

        for (basis_name, category) in triggered {
            if let Some(cached) =
                self.cached_group_sert_decision(&basis_name, block_id, category, alm_month)
            {
                out.entry(basis_name).or_default().insert(category, cached);
                continue;
            }

            // Cache miss or annual expiry (`alm_month >= evaluated_alm_month + 12`):
            // gather all in-force policies in `(block_id, basis_name, category)`
            // and evaluate group SERT once.
            struct MemberPrep<'m, 'a> {
                entry: &'m PolicyStateEntry,
                product: &'m UniversalLifeProduct,
                valuation: &'m InnerLoopValuation<'a>,
                assumptions: FlexibleAssumptions<'a>,
                actual_mode: u32,
                horizon_months: u32,
            }
            let mut members: Vec<MemberPrep<'_, '_>> = Vec::new();
            let mut group_recipe_and_reg: Option<(
                &ReserveRecipe,
                &flexible_engine::scenario_registry::ScenarioRegistry,
            )> = None;
            let mut prep_failed = false;

            // Hoist per-product overrides, inflation series, and credited-rate
            // forward suffixes so they are computed once per product_key.
            struct ProductSertCache {
                overrides: ScalarOverrides,
                inflation: Option<Arc<Vec<f64>>>,
                credited_suffix: Option<Vec<f64>>,
                credited_by_pm0: HashMap<u32, Arc<Vec<f64>>>,
            }
            let mut prod_cache: HashMap<&str, ProductSertCache> = HashMap::new();

            for entry in policies {
                if !entry.state.is_inforce() || dispatched_ids.contains(&entry.policy_id) {
                    continue;
                }
                let Some(inner_config) = inner_loop_configs.get(&entry.product_key) else {
                    continue;
                };
                let Some(product) = self
                    .products
                    .get(&entry.product_key)
                    .and_then(|p| p.as_universal_life())
                else {
                    continue;
                };
                if product.effective_vm20_category() != category {
                    continue;
                }
                let Some(valuation) = inner_config
                    .valuations
                    .iter()
                    .find(|v| v.basis_name == basis_name)
                else {
                    continue;
                };
                let Some(recipe) = valuation
                    .recipe
                    .as_ref()
                    .filter(|r| recipe_uses_statutory_group_sert(r))
                else {
                    continue;
                };
                let Some(reg) = valuation.scenario_registry else {
                    collector.alm_reserve_failed(
                        block_id,
                        &entry.policy_id,
                        &basis_name,
                        alm_month,
                        "Group SERT requires scenario_registry on InnerLoopValuation",
                    );
                    prep_failed = true;
                    break;
                };
                if group_recipe_and_reg.is_none() {
                    group_recipe_and_reg = Some((recipe, reg));
                }

                let cached = prod_cache
                    .entry(entry.product_key.as_str())
                    .or_insert_with(|| {
                        let overrides =
                            Self::get_overrides(reserve_ctx, valuation, alm_month, valuation_date);
                        let inflation = firing_inflation_series(
                            valuation.assumptions.expenses,
                            reserve_ctx.economic_scenario,
                            alm_month,
                        );
                        let credited_suffix =
                            valuation.assumptions.earned_rate_spec.as_ref().map(|spec| {
                                build_credited_rate_forward_suffix(
                                    spec,
                                    alm_month,
                                    reserve_ctx.economic_scenario,
                                    last_block_earned,
                                )
                            });
                        ProductSertCache {
                            overrides,
                            inflation,
                            credited_suffix,
                            credited_by_pm0: HashMap::new(),
                        }
                    });

                let mut a = valuation.assumptions.clone();
                if let Some(dr) = cached.overrides.discount_rate {
                    a.discount_rate = dr;
                }
                if let Some(cr) = cached.overrides.credited_rate_monthly {
                    a.credited_rate_monthly = cr;
                }
                if let Some(ref suffix) = cached.credited_suffix {
                    let fallback = a.credited_rate_monthly;
                    let series = cached
                        .credited_by_pm0
                        .entry(entry.state.policy_month)
                        .or_insert_with(|| {
                            Arc::new(credited_rate_series_from_suffix(
                                suffix,
                                entry.state.policy_month,
                                fallback,
                            ))
                        });
                    a.credited_rate_series = Some(Arc::clone(series));
                }
                if let Some(ref inf) = cached.inflation {
                    a.expense_inflation_series = Some(Arc::clone(inf));
                }

                let actual_mode = entry
                    .overrides
                    .premium_mode
                    .unwrap_or(product.premium_mode)
                    .max(1);
                let max_months = a.max_months.unwrap_or(max_default);
                let remaining =
                    (product.maturity_age * 12).saturating_sub(entry.state.attained_age_months);
                let horizon_months = max_months.min(remaining);

                members.push(MemberPrep {
                    entry,
                    product,
                    valuation,
                    assumptions: a,
                    actual_mode,
                    horizon_months,
                });
            }

            if prep_failed {
                continue;
            }
            let Some((recipe, reg)) = group_recipe_and_reg else {
                continue;
            };

            let sert_policies: Vec<flexible_engine::GroupSertPolicy<'_>> = members
                .iter()
                .map(|m| flexible_engine::GroupSertPolicy {
                    product: m.product,
                    face_amount_override: Some(m.entry.overrides.face_amount),
                    assumptions: &m.assumptions,
                    alt_min_assumptions: m.valuation.alt_min_assumptions.as_ref(),
                    prescribed_assumptions: m.valuation.prescribed_assumptions.as_ref(),
                    named_assumptions: None,
                    state: &m.entry.state,
                    gross_annual_premium: m.entry.overrides.annual_premium,
                    actual_premium_mode: m.actual_mode,
                    horizon_months: m.horizon_months,
                    policy_gmp: None,
                })
                .collect();

            self.scenario_state()
                .group_sert_evaluations
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

            match flexible_engine::evaluate_group_sert(
                recipe,
                &inner_engine,
                reg,
                &sert_policies,
                Some(val_date_str),
            ) {
                Ok(decision) => {
                    if let Ok(mut cache) = self.scenario_state().group_sert_cache.lock() {
                        cache.insert(
                            (basis_name.clone(), block_id.to_owned(), category),
                            (alm_month, decision.clone()),
                        );
                    }
                    out.entry(basis_name)
                        .or_default()
                        .insert(category, decision);
                }
                Err(e) => {
                    let first_pol = members
                        .first()
                        .map(|m| m.entry.policy_id.as_str())
                        .unwrap_or("<group_sert>");
                    collector.alm_reserve_failed(
                        block_id,
                        first_pol,
                        &basis_name,
                        alm_month,
                        &e.to_string(),
                    );
                }
            }
        }

        out
    }
}

#[cfg(test)]
mod carry_chunk_tests {
    use super::*;

    #[test]
    fn indexed_carry_chunk_preserves_exact_left_to_right_summation_order() {
        let names = ["statutory"];
        let mut total_reserves = HashMap::from([("statutory".to_string(), 10_000.0_f64)]);
        let mut movements = HashMap::from([(
            "statutory".to_string(),
            ReserveMovement {
                release: 10_000.0,
                accrual: 10_000.0,
                true_up: 10_000.0,
                fired: 1,
                ..Default::default()
            },
        )]);
        let mut chunk = IndexedCarryChunk::new(1);
        let mk = |x: f64| ReserveMovement {
            release: x,
            accrual: x,
            true_up: x,
            carried: 1,
            ..Default::default()
        };
        chunk.record(0, "statutory", 0.1, mk(0.1), &total_reserves, &movements);
        chunk.record(0, "statutory", 0.2, mk(0.2), &total_reserves, &movements);
        chunk.flush(&names, &mut total_reserves, &mut movements);

        let expected = (10_000.0_f64 + 0.1) + 0.2;
        assert_eq!(expected.to_bits(), 0x40c3882666666667);
        assert_eq!(total_reserves["statutory"].to_bits(), expected.to_bits());
        let mv = &movements["statutory"];
        assert_eq!(mv.release.to_bits(), expected.to_bits());
        assert_eq!(mv.accrual.to_bits(), expected.to_bits());
        assert_eq!(mv.true_up.to_bits(), expected.to_bits());
        assert_eq!((mv.fired, mv.carried), (1, 2));
    }
}
