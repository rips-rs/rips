//! Recipe-driven reserve dispatcher.
//!
//! Orchestrates Phases 1–4 primitives end-to-end and produces a
//! [`ReserveBreakdown`] line-item output. The dispatcher reads each slot
//! of a [`ReserveRecipe`] in turn and calls the appropriate primitive:
//!
//! ```text
//! 1. ProjectionsSpec     → engine.build_projection_map()        (Phase 1)
//! 2. ValuationPremiumSpec→ derive_commutation + solve_alpha_beta (Phase 2)
//! 3. ExpenseAllowanceSpec→ ul_crvm_1980_expense_allowance        (Phase 2)
//! 4. AdequacyRatioSpec   → compute_r_ratio                       (Phase 3)
//! 5. DeficiencySpec      → recursive dispatch on alt-min basis   (Phase 4)
//! 6. FloorsSpec          → apply_floor_stack                     (Phase 3)
//! 7. OffsetsSpec         → apply_offset_stack                    (Phase 5)
//! ```
//!
//! ## Phase 5 scope
//!
//! Phase 5 ships the **at-issue dispatcher** (valuation_month = 0). The
//! at-issue case is what UL-CRVM Stage 5 uses to solve Alpha and Beta;
//! it's also the load-bearing zero-reserve invariant from Phase 2.
//! Non-issue valuation dates require the prospective reserve formula
//! generalized to an arbitrary month — a future-phase refinement that
//! also needs the *reprojected* commutation (death benefits scaled by
//! the policy's actual AV evolution) rather than the at-issue
//! commutation. Phase 5 dispatcher returns a clean error for non-issue
//! valuation months so callers know to fall back to the engine's
//! existing reserve path until that lands.
//!
//! ## Engine-hot-path invariant
//!
//! Phase 5 does *not* auto-call this dispatcher from the engine's
//! existing reserve path (`project_inner_loop`, etc.). Existing runs
//! continue to take the bit-identical pre-recipe code path. The
//! dispatcher is reachable for recipe-driven flows that explicitly opt
//! in (Phase 6 will wire it to a recipe-aware reserve method).

use crate::adequacy::{apply_adequacy_ratio, compute_r_ratio};
use crate::breakdown::ReserveBreakdown;
use crate::commutation::{CommutationPath, derive_commutation_path_from_basis};
use crate::deficiency::{
    DeficiencyContext, compute_deficiency_addition, compute_segmented_deficiency_addition,
};
use crate::engine::FlexibleProductEngine;
use crate::engine_assumptions::FlexibleAssumptions;
use crate::floors::{FloorContext, apply_floor_stack};
use crate::offsets::{OffsetContext, apply_offset_stack};
use crate::output::MonthlyPeriod;
use crate::product::UniversalLifeProduct;
use crate::reserve_recipe::{
    AdequacyRatioSpec, DeficiencySpec, ExpenseAllowanceSpec, GatePremiumSpec, PathFundingSpec,
    ProjectionsSpec, ReserveRecipe, ValuationPremiumSpec,
};
use crate::segmentation::SegmentSolve;
use crate::solve_to_maturity::{GmpSolveResult, solve_guaranteed_maturity_premium};
use crate::state::PolicyState;
use crate::valuation_premium::{
    AlphaBeta, solve_two_tier_alpha_beta, ul_crvm_1980_expense_allowance,
};
use actuarial_math::error::{ActuarialError, ActuarialResult};
use actuarial_math::interest::DiscountSource;
use std::sync::Arc;

/// Inputs to the recipe dispatcher.
///
/// Bundled into a struct so the entry point's arity stays manageable
/// (clippy::too_many_arguments) and so future fields (audit trace
/// pointer, override premium schedule, etc.) can land without breaking
/// existing callers.
#[derive(Clone, Copy)]
pub struct DispatcherInputs<'a> {
    /// Recipe declaring which primitives to run and in what order.
    pub recipe: &'a ReserveRecipe,
    /// Engine handle — needed for `build_projection_map` /
    /// `project_at_issue_path` / `project_reprojected_path`.
    pub engine: &'a FlexibleProductEngine,
    /// UL product to project against.
    pub product: &'a UniversalLifeProduct,
    /// Per-policy face-amount override (ALM/batch inforce). When `Some`, it
    /// replaces `product.face_amount` everywhere the dispatcher and its
    /// path-storing projections read the face — the at-issue seed
    /// (`death_benefit`), the per-month cycle context, and the floor's
    /// specified amount — so the engine never clones the product to inject a
    /// per-policy face. `None` ⇒ use `product.face_amount` (byte-identical to
    /// the pre-existing single-product path).
    pub face_amount_override: Option<f64>,
    /// Basic-basis assumptions. Read for mortality, discount rate,
    /// mortality timing, etc.
    pub assumptions: &'a FlexibleAssumptions<'a>,
    /// Alt-min basis assumptions, required when the recipe's
    /// `requires_alt_min_basis()` returns `Some`. The caller is expected
    /// to look up the alt-min assumption set by the basis_id name and
    /// supply it here. `None` is fine when the recipe doesn't need an
    /// overlay.
    pub alt_min_assumptions: Option<&'a FlexibleAssumptions<'a>>,
    /// **Phase 11** — Prescribed-basis assumptions for VM-20 NPR
    /// computation, required when the recipe's floor stack contains
    /// `FloorKind::NetPremiumReserve`. Parallel to `alt_min_assumptions`
    /// — the caller looks up the prescribed basis by name (referenced
    /// in the recipe's NprConfig.prescribed_basis) and supplies the
    /// `FlexibleAssumptions` reference here. `None` errors at dispatch
    /// time if the floor is in the stack.
    pub prescribed_assumptions: Option<&'a FlexibleAssumptions<'a>>,
    /// **Phase 12** — Scenario registry for VM-20 SR / AG43 fan-out.
    /// When the recipe has any path with `scenario_set` Some, the
    /// dispatcher iterates matching scenarios from this registry and
    /// runs one inner evaluation per scenario. `None` is fine for
    /// recipes that don't use scenario fan-out.
    pub scenario_registry: Option<&'a crate::scenario_registry::ScenarioRegistry>,
    /// Current `PolicyState` at the valuation date.
    pub state: &'a PolicyState,
    /// Gross annual premium charged on the policy. Drives the deficiency
    /// gate (gross < Beta) and the DPA arithmetic.
    pub gross_annual_premium: f64,
    /// The policy's actual premium payment mode (payments per year — the
    /// per-policy value falling back to the product TOML
    /// `default_premium_mode`). Consumed under the recipe's
    /// `premium_mode = match_actual`; ignored under `annual`.
    pub actual_premium_mode: u32,
    /// Maximum projection horizon for path-storing projectors. The
    /// engine clamps to maturity internally.
    pub horizon_months: u32,
    /// Cached at-issue solve (commutation + Alpha/Beta) for this policy's
    /// `(product, basis, face, premium)`, built once by the orchestrator and
    /// reused across reserve firings (audit-perf P3 rework — the two-tier /
    /// segmented at-issue solve is firing-invariant). `None` ⇒ derive fresh
    /// from the at-issue path (unchanged behavior). Set only on the top-level
    /// dispatch; every internal recursive `DispatcherInputs` (scenario
    /// fan-out, alt-min, DR) leaves it `None` so those sub-solves build under
    /// their own assumptions. Gated by [`ReserveRecipe::cacheable_at_issue_solve`].
    pub precomputed_solve: Option<&'a AtIssueSolve>,
    /// **reserve-carry-path (current-basis fund)** — the policy's fund for
    /// the carry window, month by month from the valuation date, projected
    /// by the caller on the *current* (outer-loop) basis. The fund at a
    /// future month is a fact of the contract — current charges, expected
    /// crediting — not a valuation assumption, and where the cash-value
    /// floor or the r-ratio binds it is the reserve's growth. `None` falls
    /// back to the map's at-valuation path, then to a valuation-basis walk.
    pub carry_fund: Option<&'a crate::inner_loop::CarryFund<'a>>,
    /// The policy's GMP `(modal premium, mode)` for a recipe whose
    /// `guaranteed_policy_premium` is `gmp`. It is a time-zero, basis-level
    /// value: `compute_reserve_breakdown` settles it once, under the basis's
    /// own assumptions, before any scenario binding, and every nested
    /// dispatch (scenario fan-out, SET gate, DR re-dispatch) reuses it rather
    /// than re-solving under scenario-proxied assumptions. `None` elsewhere.
    pub policy_gmp: Option<(f64, u32)>,
    /// Whether this firing should hand back a carry path at all. The caller
    /// knows the schedule: a firing the next month replaces makes the path
    /// wasted work, and on the legacy routing a whole extra projection
    /// (spec/reserve-carry-path; `only before a gap`). Overrides
    /// `FlexibleAssumptions::emit_carry_path`, which stays the basis-level
    /// opt-in.
    pub emit_carry_path: bool,
    /// Named assumption sets for `ProjectionPathSpec.assumption_set` and
    /// `ExclusionTest::Ratio.sert_assumption_set` lookup.
    pub named_assumptions: Option<&'a std::collections::HashMap<String, FlexibleAssumptions<'a>>>,
    /// Full-horizon scenario bound by the caller (SR fan-out, SERT gate, or DR
    /// re-dispatch). Consumed by rollover NAER and `Vm20Treasury105` SR
    /// discounting when the path does not carry its own `scenario_id`.
    pub bound_scenario: Option<&'a actuarial_math::scenario::GeneratedScenario>,
    /// Cached group-level VM-20 §6.A.2 SERT outcome across `[m_sert, m_sert + 12)`.
    /// `None` evaluates single-policy standalone SERT.
    pub group_exclusion: Option<&'a GroupExclusionDecision>,
    /// Optional ISO-8601 valuation date string stamped onto `SertAuditMetadata`.
    pub valuation_date: Option<&'a str>,
}

/// Group-level VM-20 §6.A.2 Stochastic Exclusion Ratio Test outcome.
///
/// Evaluated once per `(basis, block, Vm20ReservingCategory)` group and cached
/// across 12 projection months (`[evaluated_alm_month, evaluated_alm_month + 12)`).
#[derive(Debug, Clone, PartialEq)]
pub enum GroupExclusionDecision {
    /// Group passed SERT (`(b - a) / c < threshold`): SR is excluded for the group.
    Pass(crate::breakdown::SertAuditMetadata),
    /// Group failed SERT (`(b - a) / c >= threshold` or non-finite): SR is required.
    Fail(crate::breakdown::SertAuditMetadata),
}

impl GroupExclusionDecision {
    /// Audit metadata captured when the group SERT was evaluated.
    pub fn metadata(&self) -> &crate::breakdown::SertAuditMetadata {
        match self {
            Self::Pass(meta) | Self::Fail(meta) => meta,
        }
    }

    /// True if the group passed SERT (SR excluded).
    pub fn is_pass(&self) -> bool {
        matches!(self, Self::Pass(_))
    }
}

/// Per-policy input bundle for [`evaluate_group_sert`].
#[derive(Clone, Copy)]
pub struct GroupSertPolicy<'a> {
    pub product: &'a UniversalLifeProduct,
    pub face_amount_override: Option<f64>,
    pub assumptions: &'a FlexibleAssumptions<'a>,
    pub alt_min_assumptions: Option<&'a FlexibleAssumptions<'a>>,
    pub prescribed_assumptions: Option<&'a FlexibleAssumptions<'a>>,
    pub named_assumptions: Option<&'a std::collections::HashMap<String, FlexibleAssumptions<'a>>>,
    pub state: &'a PolicyState,
    pub gross_annual_premium: f64,
    pub actual_premium_mode: u32,
    pub horizon_months: u32,
    pub policy_gmp: Option<(f64, u32)>,
}

/// Bind a [`GeneratedScenario`](actuarial_math::scenario::GeneratedScenario) onto
/// a policy's [`FlexibleAssumptions`] for full-horizon VM-20 projection.
///
/// - Always applies `with_scenario_proxy(scenario)` as baseline so legacy
///   recipes without `nge_crediting` remain byte-for-bit identical (NFR-001).
/// - Populates IUL index return series on `Current` basis when the product
///   carries `indexed_crediting` and the scenario has `asset_class_returns`.
/// - When `recipe` carries `nge_crediting = Some(nge)` on `Current` projection
///   basis, builds `credited_rate_series` across `0..(pm0 + forward_len)` where
///   entries `0..pm0` hold `base.credited_rate_monthly` and forward month `t`
///   (`policy_month = pm0 + t`) credits `max(g_min, monthly(NAER(t - lag) - spread))`.
pub(crate) fn bind_scenario_to_assumptions<'a>(
    base: &FlexibleAssumptions<'a>,
    scenario: &actuarial_math::scenario::GeneratedScenario,
    recipe: Option<&ReserveRecipe>,
    product: &UniversalLifeProduct,
    pm0: u32,
    horizon_months: u32,
) -> ActuarialResult<FlexibleAssumptions<'a>> {
    let mut out = base.clone().with_scenario_proxy(scenario);

    let is_current_basis = match recipe {
        Some(r) => r.projection_basis == crate::product_config::InnerLoopBasis::Current,
        None => out.projection_basis == crate::types::ProjectionBasis::Current,
    };

    if is_current_basis && let Some(ref ic) = product.indexed_crediting {
        out = out.with_index_series_from_scenario(ic, scenario);
    }

    if let Some(r) = recipe
        && r.projection_basis == crate::product_config::InnerLoopBasis::Current
        && let Some(ref nge) = r.nge_crediting
    {
        let naer_cfg = match &r.valuation_premium {
            ValuationPremiumSpec::CashFlowMethod { naer_config, .. } => naer_config.as_ref(),
            _ => None,
        };
        let forward_len = (horizon_months as usize).max(1);
        let raw_monthly = build_nge_monthly_raw_series(nge, naer_cfg, scenario, forward_len)?;

        let pm0_usize = pm0.max(1) as usize;
        let mut series = Vec::with_capacity(pm0_usize + raw_monthly.len());
        series.resize(pm0_usize, base.credited_rate_monthly);
        let g_min = product.guaranteed_rate_monthly;
        series.extend(raw_monthly.into_iter().map(|m| m.max(g_min)));

        out.projection_basis = crate::types::ProjectionBasis::Current;
        out.credited_rate_series = Some(Arc::new(series));
    }

    Ok(out)
}

/// Validate `nge_crediting` + optional `naer_config` and compute the
/// policy-invariant unfloored monthly credited-rate series (`(1 + max(earned -
/// spread, -0.999999))^(1/12) - 1`) for `t in 0..forward_len`.
fn build_nge_monthly_raw_series(
    nge: &crate::reserve_recipe::NgeCreditingConfig,
    naer_cfg: Option<&crate::naer::NaerConfig>,
    scenario: &actuarial_math::scenario::GeneratedScenario,
    forward_len: usize,
) -> ActuarialResult<Vec<f64>> {
    if !nge.target_spread.is_finite() {
        return Err(ActuarialError::FlexibleProduct(
            "nge_crediting.target_spread must be finite".into(),
        ));
    }
    if scenario.months.is_empty() {
        return Err(ActuarialError::FlexibleProduct(format!(
            "Scenario #{} has 0 months; cannot bind nge_crediting credited_rate_series.",
            scenario.scenario_index
        )));
    }
    if let Some(cfg) = naer_cfg {
        cfg.validate()?;
    }

    let forward_len = forward_len.max(1);
    let mut raw = Vec::with_capacity(forward_len);
    for t in 0..forward_len {
        let lagged_m = (t as u32).saturating_sub(nge.lag_months);
        let earned_annual = match naer_cfg {
            Some(cfg) => crate::naer::compute_naer(cfg, scenario, lagged_m),
            None => {
                let idx = (lagged_m as usize).min(scenario.months.len() - 1);
                let sm = &scenario.months[idx];
                crate::naer::interpolate_yield(&sm.yield_curve, 12).unwrap_or(sm.risk_free_rate)
            }
        };
        let annual_credited = earned_annual - nge.target_spread;
        raw.push(actuarial_math::interest::monthly_equivalent(
            annual_credited.max(-0.999_999),
        ));
    }
    Ok(raw)
}

/// Policy-invariant per-scenario series precomputed once per scenario across a
/// group SERT evaluation (avoiding per-policy recomputation of `compute_naer`,
/// `powf`, `index_series_from_scenario`, and `DiscountSource::from_forward_annual_rates`).
struct PrecomputedSertScenario {
    /// Precomputed `monthly_raw` (`(1 + max(earned - spread, -0.999999))^(1/12) - 1`)
    /// for `t in 0..max_horizon` when `nge_crediting` is active on `Current` basis.
    nge_monthly_raw: Option<Vec<f64>>,
    /// Precomputed NAER rollover `DiscountSource` covering `0..max_horizon`
    /// when `CashFlowMethod { discount_at_naer: true, .. }` uses a rollover strategy.
    naer_discount: Option<DiscountSource>,
    /// Precomputed per-product IUL index monthly series keyed by `product_id`.
    index_by_product:
        std::collections::HashMap<String, std::collections::HashMap<String, Arc<Vec<f64>>>>,
}

impl PrecomputedSertScenario {
    fn build(
        recipe: &ReserveRecipe,
        scenario: &actuarial_math::scenario::GeneratedScenario,
        max_horizon: usize,
        distinct_iul_products: &[(&str, &crate::product::IndexedCrediting)],
    ) -> ActuarialResult<Self> {
        let is_current_basis =
            recipe.projection_basis == crate::product_config::InnerLoopBasis::Current;

        let mut index_by_product = std::collections::HashMap::new();
        if is_current_basis {
            for &(prod_id, ic) in distinct_iul_products {
                let series = crate::engine_assumptions::index_series_from_scenario(ic, scenario);
                if !series.is_empty() {
                    index_by_product.insert(prod_id.to_string(), series);
                }
            }
        }

        let naer_cfg = match &recipe.valuation_premium {
            ValuationPremiumSpec::CashFlowMethod { naer_config, .. } => naer_config.as_ref(),
            _ => None,
        };

        let nge_monthly_raw = if is_current_basis && let Some(ref nge) = recipe.nge_crediting {
            Some(build_nge_monthly_raw_series(
                nge,
                naer_cfg,
                scenario,
                max_horizon,
            )?)
        } else {
            None
        };

        let naer_discount = if let ValuationPremiumSpec::CashFlowMethod {
            discount_at_naer: true,
            naer_config: Some(cfg),
        } = &recipe.valuation_premium
        {
            use crate::naer::{ReinvestmentStrategy, compute_naer};
            match &cfg.reinvestment_strategy {
                ReinvestmentStrategy::PortfolioRollover { .. }
                | ReinvestmentStrategy::TenorMatchedRollover { .. }
                | ReinvestmentStrategy::MultiTenorRollover { .. } => {
                    cfg.validate()?;
                    if scenario.months.is_empty() {
                        return Err(ActuarialError::FlexibleProduct(format!(
                            "Scenario #{} has 0 months; cannot build rollover NAER discount series.",
                            scenario.scenario_index
                        )));
                    }
                    let forward_len = max_horizon.max(1);
                    let mut rates = Vec::with_capacity(forward_len);
                    for m in 0..forward_len {
                        rates.push(compute_naer(cfg, scenario, m as u32));
                    }
                    Some(DiscountSource::from_forward_annual_rates(&rates))
                }
                ReinvestmentStrategy::Constant => None,
            }
        } else {
            None
        };

        Ok(Self {
            nge_monthly_raw,
            naer_discount,
            index_by_product,
        })
    }

    fn bind_assumptions<'a>(
        &self,
        base: &FlexibleAssumptions<'a>,
        scenario: &actuarial_math::scenario::GeneratedScenario,
        product: &UniversalLifeProduct,
        pm0: u32,
        horizon_months: u32,
    ) -> FlexibleAssumptions<'a> {
        let mut out = base.clone().with_scenario_proxy(scenario);
        if let Some(monthly) = self.index_by_product.get(&product.product_id) {
            let mut ia = out.index_assumptions.take().unwrap_or_default();
            for (k, v) in monthly {
                ia.monthly_by_index.insert(k.clone(), Arc::clone(v));
            }
            out.index_assumptions = Some(ia);
        }
        if let Some(ref raw) = self.nge_monthly_raw {
            let forward_len = (horizon_months as usize).max(1).min(raw.len());
            let pm0_usize = pm0.max(1) as usize;
            let mut series = Vec::with_capacity(pm0_usize + forward_len);
            series.resize(pm0_usize, base.credited_rate_monthly);
            let g_min = product.guaranteed_rate_monthly;
            for &m_raw in &raw[..forward_len] {
                series.push(m_raw.max(g_min));
            }
            out.projection_basis = crate::types::ProjectionBasis::Current;
            out.credited_rate_series = Some(Arc::new(series));
        }
        out
    }
}

/// Bind `nge_crediting` onto [`FlexibleAssumptions`] for an **unbound**
/// `Current`-basis recipe (e.g. standalone `vm20_deterministic_reserve` when no
/// `scenario_id` or `bound_scenario` is supplied). Uses the portfolio's
/// initial NAER (`gross_yield - default_charge - expense_charge`) minus
/// `target_spread`, floored at `product.guaranteed_rate_monthly`.
pub(crate) fn bind_unbound_nge_to_assumptions<'a>(
    base: &FlexibleAssumptions<'a>,
    recipe: &ReserveRecipe,
    product: &UniversalLifeProduct,
) -> ActuarialResult<FlexibleAssumptions<'a>> {
    let mut out = base.clone();
    if recipe.projection_basis == crate::product_config::InnerLoopBasis::Current
        && let Some(ref nge) = recipe.nge_crediting
    {
        if !nge.target_spread.is_finite() {
            return Err(ActuarialError::FlexibleProduct(
                "nge_crediting.target_spread must be finite".into(),
            ));
        }
        let naer_cfg = match &recipe.valuation_premium {
            ValuationPremiumSpec::CashFlowMethod { naer_config, .. } => naer_config.as_ref(),
            _ => None,
        };
        let earned_annual = match naer_cfg {
            Some(cfg) => {
                cfg.validate()?;
                cfg.gross_yield - cfg.default_charge - cfg.expense_charge
            }
            None => base.discount_rate,
        };
        let annual_credited = earned_annual - nge.target_spread;
        let monthly_raw =
            actuarial_math::interest::monthly_equivalent(annual_credited.max(-0.999_999));
        out.projection_basis = crate::types::ProjectionBasis::Current;
        out.credited_rate_monthly = monthly_raw.max(product.guaranteed_rate_monthly);
    }
    Ok(out)
}

/// Evaluate the statutory VM-20 §6.A.2 Stochastic Exclusion Ratio Test across a
/// group of policies sharing `(basis, block, Vm20ReservingCategory)`.
///
/// Aggregates gross of reinsurance:
/// - `a = sum_p ADR_p(baseline_scenario)` (unfloored `prospective_reserve`)
/// - `b = max_{scen != baseline_scenario} sum_p ADR_p(scen)` (signed unfloored)
/// - `c = sum_p pv_benefits_p(baseline_scenario)` (benefits only, excluding expenses)
/// - `ratio = (b - a) / c`, passing strictly when `ratio < threshold`.
pub fn evaluate_group_sert(
    recipe: &ReserveRecipe,
    engine: &FlexibleProductEngine,
    scenario_registry: &crate::scenario_registry::ScenarioRegistry,
    policies: &[GroupSertPolicy<'_>],
    valuation_date: Option<&str>,
) -> ActuarialResult<GroupExclusionDecision> {
    use crate::breakdown::SertAuditMetadata;
    use crate::exclusion::{ExclusionTestOutcome, compute_vm20_sert_ratio};
    use crate::reserve_recipe::{ExclusionTest, MissingSertPolicy, StochasticExclusionSpec};
    use actuarial_math::scenario::prescribed_vm20::SertSetSource;

    let StochasticExclusionSpec::Test {
        test:
            ExclusionTest::Ratio {
                threshold,
                baseline_set,
                deterministic_scenario: _,
                baseline_scenario,
                sert_assumption_set,
                on_missing_published_set,
            },
    } = &recipe.stochastic_exclusion
    else {
        return Err(ActuarialError::FlexibleProduct(
            "evaluate_group_sert requires recipe.stochastic_exclusion = Test(Ratio)".into(),
        ));
    };

    let baseline_scen_name = baseline_scenario.as_deref().ok_or_else(|| {
        ActuarialError::FlexibleProduct(
            "evaluate_group_sert requires ExclusionTest::Ratio.baseline_scenario \
             (e.g. 'vm20_set_16_009') for statutory VM-20 §6.A.2 SERT."
                .into(),
        )
    })?;

    let sert_source = scenario_registry.sert_source(baseline_set).cloned();
    let sert_as_of_date = match &sert_source {
        Some(SertSetSource::Published { as_of_date }) => Some(as_of_date.clone()),
        _ => None,
    };
    if *on_missing_published_set == MissingSertPolicy::Error
        && !matches!(sert_source, Some(SertSetSource::Published { .. }))
    {
        return Err(ActuarialError::FlexibleProduct(format!(
            "Exclusion test baseline_set = '{}' requires a published SERT scenario set \
             (on_missing_published_set = 'error'), got {:?}.",
            baseline_set, sert_source
        )));
    }

    let matching = scenario_registry.matching_set_names(baseline_set);
    if matching.is_empty() {
        return Err(ActuarialError::FlexibleProduct(format!(
            "Exclusion test's baseline_set = '{}' matches 0 scenarios in the registry.",
            baseline_set
        )));
    }
    let baseline_scen = scenario_registry.get(baseline_scen_name).ok_or_else(|| {
        ActuarialError::FlexibleProduct(format!(
            "Exclusion test's baseline_scenario = '{}' is not in the scenario_registry.",
            baseline_scen_name
        ))
    })?;
    let other_names: Vec<&str> = matching
        .into_iter()
        .filter(|&n| n != baseline_scen_name)
        .collect();
    if other_names.is_empty() {
        return Err(ActuarialError::FlexibleProduct(format!(
            "Exclusion test's baseline_set = '{}' has 0 non-baseline scenarios after \
             excluding baseline_scenario = '{}'.",
            baseline_set, baseline_scen_name
        )));
    }

    if policies.is_empty() {
        let meta = SertAuditMetadata {
            baseline_adr: 0.0,
            worst_other_adr: 0.0,
            pv_benefits_denom: 0.0,
            ratio: 0.0,
            threshold: *threshold,
            test_valuation_date: valuation_date.map(str::to_owned),
            sert_as_of_date,
            sert_source,
        };
        return Ok(GroupExclusionDecision::Pass(meta));
    }

    let other_scenarios: Vec<&actuarial_math::scenario::GeneratedScenario> = other_names
        .iter()
        .map(|&scen_name| {
            scenario_registry.get(scen_name).ok_or_else(|| {
                ActuarialError::FlexibleProduct(format!(
                    "Scenario '{}' was in matching_set_names('{}') but lookup failed",
                    scen_name, baseline_set
                ))
            })
        })
        .collect::<ActuarialResult<Vec<_>>>()?;

    // Precompute policy-invariant scenario curves (NAER discount curves, NGE
    // raw monthly credited rates, and IUL index monthly series) once per
    // scenario across the group rather than once per (policy, scenario).
    let max_horizon = policies
        .iter()
        .filter(|p| p.state.inforce > 0.0)
        .map(|p| p.horizon_months as usize)
        .max()
        .unwrap_or(1);
    let mut seen_iul: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut distinct_iul: Vec<(&str, &crate::product::IndexedCrediting)> = Vec::new();
    for pol in policies {
        if let Some(ref ic) = pol.product.indexed_crediting
            && seen_iul.insert(pol.product.product_id.as_str())
        {
            distinct_iul.push((pol.product.product_id.as_str(), ic));
        }
    }
    let pre_baseline =
        PrecomputedSertScenario::build(recipe, baseline_scen, max_horizon, &distinct_iul)?;
    let pre_others: Vec<PrecomputedSertScenario> = other_scenarios
        .iter()
        .map(|scen| PrecomputedSertScenario::build(recipe, scen, max_horizon, &distinct_iul))
        .collect::<ActuarialResult<Vec<_>>>()?;

    // Check whether the recipe's cash-flow path binds a fixed `scenario_id`
    // (if so, the path overrides `bound_scenario` and we must not substitute
    // the group scenario's precomputed discount curve).
    let path_has_explicit_scenario = match &recipe.projections {
        ProjectionsSpec::Named { paths } => {
            let cf_name = pick_cash_flow_path(&recipe.projections);
            paths
                .iter()
                .find(|p| p.name == cf_name)
                .is_some_and(|p| p.scenario_id.is_some())
        }
        ProjectionsSpec::Reprojected => false,
    };

    let eval_policy = |pol: &GroupSertPolicy<'_>| -> ActuarialResult<Option<(f64, f64, Vec<f64>)>> {
        let weight = pol.state.inforce;
        if weight <= 0.0 {
            return Ok(None);
        }
        let state = pol.state.for_inner_loop();
        let sert_base: &FlexibleAssumptions<'_> = if let Some(set_name) = sert_assumption_set {
            let map_ref = pol.named_assumptions.ok_or_else(|| {
                ActuarialError::FlexibleProduct(format!(
                    "Exclusion test declares sert_assumption_set = '{}', but no \
                     named_assumptions map was supplied.",
                    set_name
                ))
            })?;
            map_ref.get(set_name).ok_or_else(|| {
                ActuarialError::FlexibleProduct(format!(
                    "Exclusion test declares sert_assumption_set = '{}', which was not \
                     found in named_assumptions.",
                    set_name
                ))
            })?
        } else {
            pol.assumptions
        };

        // Settle GMP once under the basis's own assumptions (before scenario binding).
        let base_inputs = DispatcherInputs {
            emit_carry_path: false,
            carry_fund: None,
            recipe,
            engine,
            product: pol.product,
            face_amount_override: pol.face_amount_override,
            assumptions: pol.assumptions,
            alt_min_assumptions: pol.alt_min_assumptions,
            prescribed_assumptions: pol.prescribed_assumptions,
            scenario_registry: Some(scenario_registry),
            state: &state,
            gross_annual_premium: pol.gross_annual_premium,
            actual_premium_mode: pol.actual_premium_mode.max(1),
            horizon_months: pol.horizon_months,
            precomputed_solve: None,
            policy_gmp: pol.policy_gmp,
            named_assumptions: pol.named_assumptions,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date,
        };
        let policy_gmp = match pol.policy_gmp {
            Some(g) => Some(g),
            None => settle_policy_gmp(&base_inputs)?,
        };
        let mut local_solve: Option<AtIssueSolve> = None;
        if recipe.has_npr_floor()
            && let Some(prescribed) = pol.prescribed_assumptions
            && let Ok(npr_solve) = derive_npr_for_inputs(&base_inputs, prescribed)
        {
            local_solve = Some(AtIssueSolve {
                npr: Some(npr_solve),
                ..Default::default()
            });
        }

        let eval_scen = |scen: &actuarial_math::scenario::GeneratedScenario,
                         pre: &PrecomputedSertScenario|
         -> ActuarialResult<ReserveBreakdown> {
            let bound = pre.bind_assumptions(
                sert_base,
                scen,
                pol.product,
                state.policy_month.max(1),
                pol.horizon_months,
            );
            let scen_inputs = DispatcherInputs {
                assumptions: &bound,
                precomputed_solve: local_solve.as_ref(),
                policy_gmp,
                bound_scenario: Some(scen),
                ..base_inputs
            };
            let pre_disc = if path_has_explicit_scenario {
                None
            } else {
                pre.naer_discount.as_ref()
            };
            compute_single_scenario_breakdown_inner(&scen_inputs, false, false, pre_disc)
        };

        let base_bd = eval_scen(baseline_scen, &pre_baseline)?;
        let pol_a = base_bd.prospective_reserve * weight;
        let pol_c = base_bd.pv_benefits.unwrap_or(0.0) * weight;

        let mut pol_others = Vec::with_capacity(other_scenarios.len());
        for (scen, pre) in other_scenarios.iter().zip(pre_others.iter()) {
            let bd = eval_scen(scen, pre)?;
            pol_others.push(bd.prospective_reserve * weight);
        }
        Ok(Some((pol_a, pol_c, pol_others)))
    };

    // Parallelize across policies when the group has multiple policies,
    // collecting in policy order and folding sequentially so floating-point
    // sums are deterministic and bit-identical to sequential evaluation.
    let per_policy: Vec<Option<(f64, f64, Vec<f64>)>> = if policies.len() > 1 {
        use rayon::prelude::*;
        policies
            .par_iter()
            .map(eval_policy)
            .collect::<ActuarialResult<Vec<_>>>()?
    } else {
        policies
            .iter()
            .map(eval_policy)
            .collect::<ActuarialResult<Vec<_>>>()?
    };

    let mut group_a = 0.0_f64;
    let mut group_c = 0.0_f64;
    let mut group_other_adrs = vec![0.0_f64; other_scenarios.len()];
    for item in per_policy.into_iter().flatten() {
        let (pol_a, pol_c, pol_others) = item;
        group_a += pol_a;
        group_c += pol_c;
        for (acc, val) in group_other_adrs.iter_mut().zip(pol_others) {
            *acc += val;
        }
    }

    let (sert_res, outcome) =
        compute_vm20_sert_ratio(group_a, &group_other_adrs, group_c, *threshold)?;
    let meta = SertAuditMetadata {
        baseline_adr: sert_res.baseline_adr,
        worst_other_adr: sert_res.worst_other_adr,
        pv_benefits_denom: sert_res.pv_benefits_denom,
        ratio: sert_res.ratio,
        threshold: *threshold,
        test_valuation_date: valuation_date.map(str::to_owned),
        sert_as_of_date,
        sert_source,
    };
    match outcome {
        ExclusionTestOutcome::Pass => Ok(GroupExclusionDecision::Pass(meta)),
        ExclusionTestOutcome::Fail => Ok(GroupExclusionDecision::Fail(meta)),
    }
}

/// The firing-invariant result of a two-tier / segmented at-issue valuation
/// solve: the commutation path plus the primary Alpha/Beta and any
/// per-segment solves. Cached and reused across every reserve firing of a
/// policy — see [`ReserveRecipe::cacheable_at_issue_solve`]. Holds owned data
/// so the orchestrator can build it once (outside the dispatch, via
/// [`derive_at_issue_solve`]) and inject it through
/// [`DispatcherInputs::precomputed_solve`].
#[derive(Debug, Clone, Default)]
pub struct AtIssueSolve {
    /// Primary Alpha/Beta (first segment's, for the Segmented scheme).
    pub alpha_beta: Option<AlphaBeta>,
    /// Commutation path the solve was derived from — needed downstream by
    /// `prospective_reserve_at_month` at each firing's valuation month.
    /// Wrapped in `Arc` so cache hits clone a pointer instead of ~16 KB vectors.
    pub commutation: Option<std::sync::Arc<CommutationPath>>,
    /// Per-segment solves (Segmented scheme only); `None` for TwoTierAlphaBeta.
    pub segment_solves: Option<Vec<SegmentSolve>>,
    /// **ul-model-reg-gmf (T-320)** — the solved GMP when the recipe's
    /// solve path is GMP-funded. Cached at raw f64 (never rounded — the
    /// precision ruling); consumed by the deficiency gate on cache hits.
    pub gmp: Option<GmpSolveResult>,
    /// **ul-model-reg-gmf (T-320)** — the GMF track: per-contract EOM
    /// account value for policy month t at index `t − 1`, to maturity.
    /// Serves the `RRatioGmfTrack` GMF(v) lookup on cache hits, so an
    /// at-valuation firing needs no projection at all for the
    /// denominator.
    pub gmf_track: Option<std::sync::Arc<Vec<f64>>>,
    /// Firing-invariant VM-20 Net Premium Reserve solve under the recipe's
    /// prescribed basis (`NprConfig::prescribed_basis`). Shared across SR
    /// fan-outs, SERT, DR re-dispatch, carry paths, and firings.
    pub npr: Option<crate::npr::NprSolve>,
    /// The same solve under the recipe's alt-min deficiency basis — its own
    /// GMP_alt (REQ-304), commutation and Alpha/Beta — so the deficiency
    /// overlay reads it instead of re-solving at every firing. `None` when the
    /// recipe has no alt-min deficiency or the alt-basis build failed; the
    /// overlay then solves fresh, as it always did.
    pub alt_min: Option<Box<AtIssueSolve>>,
}

/// Derive a firing-invariant [`crate::npr::NprSolve`] under `prescribed` for `inputs`.
fn derive_npr_for_inputs(
    inputs: &DispatcherInputs<'_>,
    prescribed: &FlexibleAssumptions<'_>,
) -> ActuarialResult<crate::npr::NprSolve> {
    let npr_at_issue_horizon =
        (inputs.product.maturity_age * 12).saturating_sub(inputs.product.issue_age * 12);
    let prescribed_path = inputs.engine.project_at_issue_path(
        inputs.product,
        prescribed,
        inputs.gross_annual_premium,
        npr_at_issue_horizon,
        inputs.face_amount_override,
    )?;
    crate::npr::NprSolve::derive(
        &prescribed_path,
        prescribed,
        inputs.product.issue_age,
        inputs.state.issue_year,
    )
}

/// Return an NPR-only slice of `precomputed_solve` for scenario-bound
/// re-dispatches (SR fan-out, SERT gate, DR re-dispatch).
///
/// The VM-20 NPR solve is driven strictly by `prescribed_assumptions`, which
/// are invariant under outer scenario binding; primary/alt-min solves live on
/// the base assumptions and must not be forwarded into scenario-bound inputs.
pub(crate) fn npr_only_solve(solve: Option<&AtIssueSolve>) -> Option<AtIssueSolve> {
    solve.and_then(|s| s.npr.as_ref()).map(|npr| AtIssueSolve {
        npr: Some(npr.clone()),
        ..Default::default()
    })
}

/// Derive the at-issue solve (commutation + Alpha/Beta) from a built at-issue
/// projection path. This is exactly the firing-invariant Phase-2 work that
/// `compute_reserve_breakdown` does inline when no cached solve is injected;
/// the orchestrator calls it once per unique `(product, basis, face, premium)`
/// and reuses the result across that policy's reserve firings.
pub fn derive_at_issue_solve(
    at_issue_path: &[MonthlyPeriod],
    assumptions: &FlexibleAssumptions,
    issue_age: u32,
    issue_year: Option<u32>,
    valuation_premium: &ValuationPremiumSpec,
    expense_allowance: &ExpenseAllowanceSpec,
) -> ActuarialResult<AtIssueSolve> {
    let comm =
        derive_commutation_path_from_basis(at_issue_path, assumptions, issue_age, issue_year)?;
    let e = match expense_allowance {
        ExpenseAllowanceSpec::None => 0.0,
        ExpenseAllowanceSpec::UlCrvm1980 => ul_crvm_1980_expense_allowance(&comm),
    };
    match valuation_premium {
        ValuationPremiumSpec::TwoTierAlphaBeta { .. } => {
            let ab = solve_two_tier_alpha_beta(&comm, e)?;
            Ok(AtIssueSolve {
                alpha_beta: Some(ab),
                commutation: Some(std::sync::Arc::new(comm)),
                segment_solves: None,
                gmp: None,
                gmf_track: None,
                npr: None,
                alt_min: None,
            })
        }
        ValuationPremiumSpec::Segmented { boundary_rule, .. } => {
            use crate::segmentation::{derive_segments, solve_segmented_alpha_beta};
            let segments = derive_segments(comm.n, boundary_rule);
            let solves = solve_segmented_alpha_beta(&comm, &segments, e)?;
            // Primary = first segment's Alpha/Beta (drives the year-1
            // deficiency gate); full per-segment audit lives in segment_solves.
            let primary_ab = solves.first().map(|s| s.alpha_beta).ok_or_else(|| {
                ActuarialError::FlexibleProduct("Segmented solve produced no segments".into())
            })?;
            Ok(AtIssueSolve {
                alpha_beta: Some(primary_ab),
                commutation: Some(std::sync::Arc::new(comm)),
                segment_solves: Some(solves),
                gmp: None,
                gmf_track: None,
                npr: None,
                alt_min: None,
            })
        }
        _ => Ok(AtIssueSolve {
            alpha_beta: None,
            commutation: None,
            segment_solves: None,
            gmp: None,
            gmf_track: None,
            npr: None,
            alt_min: None,
        }),
    }
}

/// Compute the reserve breakdown for a single policy under a recipe.
///
/// **Phase 9 — per-aggregation-evaluation loop.** The dispatcher reads
/// the recipe's slot 8 (`aggregation`) to decide whether to run a single
/// per-scenario evaluation (the `Single` identity case — preserves
/// Phase 0–8 behavior) or N evaluations followed by aggregation
/// (`Cte`/`WeightedAvg`). Per-scenario projection variation (the
/// `scenario_id` modifier on `ProjectionPathSpec`) lands in Phase 10;
/// Phase 9 ships the loop with N=1 even for non-Single aggregation,
/// confirming the loop shape works without disturbing existing
/// recipes.
///
/// **Phase 9 also lifts the Phase 5 at-issue-only restriction.** Any
/// `policy_month >= 1` is valid; the dispatcher derives the valuation
/// month index from `state.policy_month - 1` and propagates it to
/// `prospective_reserve_at_month`, the floor stack, and the offset
/// stack.
///
/// ## Identity short-circuit
///
/// When the recipe is a Phase 0 identity (no slot extensions, including
/// `aggregation = Single`), the dispatcher returns a degenerate
/// breakdown built from the reprojected path's PV-accumulator output —
/// equivalent to the engine's existing reserve calc. Preserves bit-
/// identity with the pre-recipe code path on default runs.
pub fn compute_reserve_breakdown(
    inputs: &DispatcherInputs<'_>,
) -> ActuarialResult<ReserveBreakdown> {
    // A `gmp` recipe pays a guaranteed policy's GMP: settle it once here.
    let settled;
    let inputs = match settle_policy_gmp(inputs)? {
        Some(gmp) => {
            settled = DispatcherInputs {
                policy_gmp: Some(gmp),
                ..*inputs
            };
            &settled
        }
        None => inputs,
    };
    // Settle VM-20 NPR once per breakdown call when not already cached on
    // `precomputed_solve`, so SR fan-out, SERT, DR re-dispatch, and carry
    // reuse one prescribed solve instead of reprojecting to maturity 17-33x.
    let mut settled_npr_solve: Option<AtIssueSolve> = None;
    if inputs.recipe.has_npr_floor()
        && inputs
            .precomputed_solve
            .and_then(|p| p.npr.as_ref())
            .is_none()
        && let Some(prescribed) = inputs.prescribed_assumptions
    {
        let npr_solve = derive_npr_for_inputs(inputs, prescribed)?;
        let mut s = inputs.precomputed_solve.cloned().unwrap_or_default();
        s.npr = Some(npr_solve);
        settled_npr_solve = Some(s);
    }
    let settled_npr_inputs;
    let inputs = match settled_npr_solve.as_ref() {
        Some(s) => {
            settled_npr_inputs = DispatcherInputs {
                precomputed_solve: Some(s),
                ..*inputs
            };
            &settled_npr_inputs
        }
        None => inputs,
    };
    let primary = compute_primary_reserve(inputs)?;
    let mut out = apply_reported_reserve_rule(inputs, primary)?;
    // reserve-carry-path FR-7: a MaxOf reported reserve is not re-evaluated
    // per month; the carried value is the reported one, flat.
    if let (Some(reported), Some(path)) = (out.reported_reserve, out.carry_path.as_mut())
        && path.kind == crate::inner_loop::CarryKind::Path
    {
        *path = crate::inner_loop::CarryPath::flat(reported);
    }
    Ok(out)
}

/// **Phase 14** — Inner dispatcher producing the recipe's *primary*
/// computed reserve (slots 1–8 + the SET gate). Phase 14's
/// `reported_reserve_rule` post-processes this output to compute
/// per-component reserves and report the max when `MaxOf` is in play.
/// The policy's GMP `(modal, mode)` when the recipe pays it and the policy
/// carries a no-lapse guarantee and it isn't settled yet: the cached solve's
/// GMP (the ALM caches it per policy shape), else solved here at issue under
/// the basis's own assumptions (the actuary, 2026-09-29: under VM-20 the GMP
/// is the VM-20 basis's own) at the policy's actual mode.
fn settle_policy_gmp(inputs: &DispatcherInputs<'_>) -> ActuarialResult<Option<(f64, u32)>> {
    use crate::reserve_recipe::GuaranteedPolicyPremium;
    if inputs.policy_gmp.is_some()
        || inputs.recipe.guaranteed_policy_premium != Some(GuaranteedPolicyPremium::Gmp)
        || !inputs
            .state
            .carries_no_lapse_guarantee(inputs.product.nlg.as_ref())
    {
        return Ok(None);
    }
    if let Some(g) = inputs.precomputed_solve.and_then(|p| p.gmp.as_ref()) {
        return Ok(Some((g.gmp_modal, g.premium_mode)));
    }
    let g = solve_guaranteed_maturity_premium(
        inputs.engine,
        inputs.product,
        inputs.assumptions,
        inputs.face_amount_override,
        inputs.actual_premium_mode,
    )?;
    Ok(Some((g.gmp_modal, g.premium_mode)))
}

/// The recipe's premium for a guaranteed policy, resolved for the engine.
/// `gmp` needs the settled GMP; without one (no guarantee) it pays planned.
fn guaranteed_premium_plan(inputs: &DispatcherInputs<'_>) -> Option<crate::GuaranteedPremium> {
    use crate::reserve_recipe::GuaranteedPolicyPremium;
    match inputs.recipe.guaranteed_policy_premium? {
        GuaranteedPolicyPremium::KeepInForce => Some(crate::GuaranteedPremium::KeepInForce),
        GuaranteedPolicyPremium::Gmp => {
            inputs.policy_gmp.map(
                |(modal_premium, premium_mode)| crate::GuaranteedPremium::Gmp {
                    modal_premium,
                    premium_mode,
                },
            )
        }
    }
}

fn compute_primary_reserve(inputs: &DispatcherInputs<'_>) -> ActuarialResult<ReserveBreakdown> {
    use crate::aggregation::apply_aggregation;
    use crate::reserve_recipe::AggregationSpec;

    // Phase 9: aggregation slot decides whether we run one scenario or N.
    // The per-scenario inner dispatch runs slots 1-7 once; this outer
    // loop handles slot 8 (aggregation across scenario evaluations).
    //
    // For Single aggregation, the dispatcher runs the inner once and
    // returns its breakdown directly — the historical Phase 5-8 path.
    //
    // For Cte / WeightedAvg, the dispatcher runs the inner once per
    // scenario in the projection map and aggregates. Phase 9 ships
    // with one scenario per evaluation (no scenario binding yet); the
    // loop is exercised but produces a degenerate single-scenario
    // aggregation. Phase 10's `scenario_id` modifier on
    // `ProjectionPathSpec` will fan the loop out to true N>1.
    if matches!(inputs.recipe.aggregation, AggregationSpec::Single) {
        return compute_single_scenario_breakdown(inputs);
    }

    // Phase 13 — Stochastic Exclusion Test gate. Before running the
    // SR fan-out, check the recipe's `stochastic_exclusion`:
    //
    //   - `Always { method, attestation_ref }`: skip SR; evaluate the
    //     deterministic scenario only and return its breakdown with
    //     `sr_status = SkippedAlways`.
    //   - `Test(Ratio { ... })`: run the test; if Pass, return DR with
    //     `sr_status = SkippedTestPassed`; if Fail, fall through to
    //     full SR fan-out.
    //   - `Never`: skip the gate; full SR fan-out as Phase 12.
    let (sert_metadata, reusable_breakdowns) = match check_exclusion_gate(inputs)? {
        ExclusionGateResult::ShortCircuit(short_circuit) => return Ok(*short_circuit),
        ExclusionGateResult::ProceedToSr {
            sert_metadata,
            reusable_breakdowns,
        } => (sert_metadata, reusable_breakdowns),
    };

    // Phase 12 — scenario-set fan-out. When the recipe has any path
    // declaring `scenario_set`, iterate the registry's matching
    // scenarios and run one inner evaluation per scenario. Otherwise
    // fall back to the Phase 9 single-element loop (degenerate
    // aggregation; useful for sensitivity/audit work).
    let scenario_breakdowns: Vec<ReserveBreakdown> = if let Some(reused) = reusable_breakdowns {
        reused
    } else if let Some(set_name) = inputs.recipe.requires_scenario_set_fanout() {
        let registry = inputs.scenario_registry.ok_or_else(|| {
            ActuarialError::FlexibleProduct(format!(
                "Recipe declares scenario_set = '{}' but no \
                 scenario_registry was supplied to the dispatcher. Build \
                 the registry from generated scenarios and supply via \
                 DispatcherInputs.scenario_registry.",
                set_name
            ))
        })?;
        let matching = registry.matching_set_names(set_name);
        if matching.is_empty() {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Recipe's scenario_set = '{}' matches 0 scenarios in the \
                 registry. Register scenarios under '{}' (typically via \
                 register_generated_set).",
                set_name, set_name
            )));
        }
        let mut breakdowns = Vec::with_capacity(matching.len());
        for scenario_name in &matching {
            let scenario = registry.get(scenario_name).ok_or_else(|| {
                ActuarialError::FlexibleProduct(format!(
                    "Scenario '{}' was in registry.matching_set_names() but lookup \
                     failed — registry consistency bug",
                    scenario_name
                ))
            })?;
            let scenario_proxied = bind_scenario_to_assumptions(
                inputs.assumptions,
                scenario,
                Some(inputs.recipe),
                inputs.product,
                inputs.state.policy_month.max(1),
                inputs.horizon_months,
            )?;
            let npr_only = npr_only_solve(inputs.precomputed_solve);
            let scenario_inputs = DispatcherInputs {
                emit_carry_path: false,
                carry_fund: None,
                recipe: inputs.recipe,
                engine: inputs.engine,
                product: inputs.product,
                assumptions: &scenario_proxied,
                alt_min_assumptions: inputs.alt_min_assumptions,
                prescribed_assumptions: inputs.prescribed_assumptions,
                scenario_registry: inputs.scenario_registry,
                state: inputs.state,
                gross_annual_premium: inputs.gross_annual_premium,
                actual_premium_mode: inputs.actual_premium_mode,
                horizon_months: inputs.horizon_months,
                precomputed_solve: npr_only.as_ref(),
                policy_gmp: inputs.policy_gmp,
                face_amount_override: inputs.face_amount_override,
                named_assumptions: inputs.named_assumptions,
                bound_scenario: Some(scenario),
                group_exclusion: None,
                valuation_date: inputs.valuation_date,
            };
            let mut per_scenario =
                compute_single_scenario_breakdown_inner(&scenario_inputs, false, true, None)?;
            // recipe-path-gpvad REQ-104: bind the breakdown (and its
            // cash-flow vector) to the scenario that produced it.
            per_scenario.scenario_name = Some(scenario_name.to_string());
            breakdowns.push(per_scenario);
        }
        breakdowns
    } else {
        // No scenario_set declared but aggregation is non-Single
        // (sensitivity/audit shape). Run the inner once per
        // Phase 9's loop infrastructure.
        vec![compute_single_scenario_breakdown(inputs)?]
    };

    let per_scenario_reserves: Vec<f64> = scenario_breakdowns.iter().map(|b| b.nsl).collect();

    let agg = apply_aggregation(&per_scenario_reserves, &inputs.recipe.aggregation)?;

    let representative = &scenario_breakdowns[0];
    let representative_liability_duration = representative.liability_duration;
    let representative_pv_benefits = representative.pv_benefits;
    let representative_pv_expenses_by_name = representative.pv_expenses_by_name.clone();
    let parent = ReserveBreakdown {
        carry_path: None,
        carry_crvm: None,
        expense_inflation: None,
        prospective_reserve: representative.prospective_reserve,
        pv_benefits: representative_pv_benefits,
        pv_expenses_by_name: representative_pv_expenses_by_name,
        adequacy_ratio: representative.adequacy_ratio,
        crvm_reserve: representative.crvm_reserve,
        alpha: representative.alpha,
        beta: representative.beta,
        expense_allowance: representative.expense_allowance,
        pv_maturity_benefit: representative.pv_maturity_benefit,
        guaranteed_maturity_fund: representative.guaranteed_maturity_fund,
        guaranteed_maturity_premium_modal: representative.guaranteed_maturity_premium_modal,
        guaranteed_maturity_premium_annualized: representative
            .guaranteed_maturity_premium_annualized,
        alt_min_gmp_modal: representative.alt_min_gmp_modal,
        alt_min_gmp_annualized: representative.alt_min_gmp_annualized,
        alt_min_guaranteed_maturity_fund: representative.alt_min_guaranteed_maturity_fund,
        alt_min_adequacy_ratio: representative.alt_min_adequacy_ratio,
        alt_min_prospective_reserve: representative.alt_min_prospective_reserve,
        alt_min_crvm_reserve: representative.alt_min_crvm_reserve,
        deficiency_addition: representative.deficiency_addition,
        subtotal: representative.subtotal,
        floored_reserve: representative.floored_reserve,
        binding_floor_index: representative.binding_floor_index,
        binding_floor_name: representative.binding_floor_name.clone(),
        floor_values: representative.floor_values.clone(),
        offset_values: representative.offset_values.clone(),
        offset_total: representative.offset_total,
        nsl: agg.reserve,
        segments: representative.segments.clone(),
        selector_choice: representative.selector_choice,
        segment_deficiency: representative.segment_deficiency.clone(),
        scenario_breakdowns: Some(scenario_breakdowns),
        aggregation_metadata: Some(agg.metadata),
        sr_status: Some(crate::breakdown::SrStatus::Computed),
        sert_metadata,
        reported_reserve_components: None,
        reported_reserve: None,
        liability_duration: representative_liability_duration,
        net_cash_flows: None,
        scenario_name: None,
        block_gpvad: None,
    };
    Ok(parent)
}

/// Inner per-scenario dispatch — runs slots 1–7 once and produces a
/// single `ReserveBreakdown`.
fn compute_single_scenario_breakdown(
    inputs: &DispatcherInputs<'_>,
) -> ActuarialResult<ReserveBreakdown> {
    compute_single_scenario_breakdown_inner(inputs, false, false, None)
}

/// Internal implementation.
/// - `disable_deficiency`: `true` only when called from the alt-min recursion.
/// - `in_sr_fanout`: `true` ONLY inside the per-policy SR scenario fan-out loop
///   in `compute_primary_reserve` (activates `SrDiscountRule::Vm20Treasury105`
///   without affecting DR or SERT ADR).
/// - `precomputed_discount`: optional group-level precomputed scenario
///   `DiscountSource` for rollover NAER discounting (reused across policies).
fn compute_single_scenario_breakdown_inner(
    inputs: &DispatcherInputs<'_>,
    disable_deficiency: bool,
    in_sr_fanout: bool,
    precomputed_discount: Option<&DiscountSource>,
) -> ActuarialResult<ReserveBreakdown> {
    // Phase 9: non-issue dispatch lifts the Phase 5 at-issue-only gate.
    // policy_month = 1 means at-issue (valuation_month_index = 0); any
    // policy_month >= 1 is now valid. policy_month = 0 is invalid (the
    // engine convention is 1-indexed).
    if inputs.state.policy_month == 0 {
        return Err(ActuarialError::FlexibleProduct(
            "PolicyState.policy_month is 1-indexed; got 0".into(),
        ));
    }
    let valuation_month_index = (inputs.state.policy_month - 1) as usize;
    // 0-indexed month-in-year for DPA: maps month 1 → 0, month 13 → 0, etc.
    let month_in_year = (inputs.state.policy_month - 1) % 12;

    // ── Identity short-circuit ───────────────────────────────────────
    // The Phase 0 identity recipe (no slot extensions) collapses to the
    // engine's pre-recipe behavior — single reprojected path, paid-up
    // or continue premium, no expense allowance, unity adequacy, no
    // deficiency, optional zero floor, no offsets. We hand off to the
    // existing engine reserve calc to preserve bit-identity. The
    // identity path uses `project_inner_loop` which already handles
    // arbitrary `policy_month`, so non-issue identity dispatch
    // works without further code changes.
    // Phase 9: identity short-circuit operates on slots 1-7 (the per-
    // scenario inner pipeline). Slot 8 (aggregation) is the outer loop's
    // concern, handled by the caller. So even when aggregation is
    // non-Single, if everything else is identity the inner per-scenario
    // evaluation hands off to the engine's existing reserve path.
    if inputs.recipe.is_identity_inner() {
        return identity_breakdown(inputs);
    }

    // ── Phase 1: build projection map ────────────────────────────────
    // The Alpha/Beta solve always uses the at-issue projection.
    let at_issue_path_name = match &inputs.recipe.valuation_premium {
        ValuationPremiumSpec::TwoTierAlphaBeta { solve_against } => Some(solve_against.as_str()),
        ValuationPremiumSpec::Segmented { solve_against, .. } => Some(solve_against.as_str()),
        _ => None,
    };
    // When a cached at-issue solve is injected, the at-issue path is its sole
    // consumer (`cacheable_at_issue_solve` gates out any recipe that reads it
    // elsewhere), so skip rebuilding the now to-maturity path entirely. Note:
    // an `AtIssueSolve` carrying only `gmp` or `npr` has neither `alpha_beta`
    // nor `commutation`, so it must NOT skip Phase 1/2 when `at_issue_path_name`
    // is present.
    let has_cached_ab = inputs
        .precomputed_solve
        .is_some_and(|p| p.alpha_beta.is_some() || p.commutation.is_some());
    let skip_at_issue_path = if has_cached_ab {
        at_issue_path_name
    } else {
        None
    };
    // premium-mode knob: the reprojected (at-valuation) paths pay on the
    // recipe-resolved schedule — the policy's actual mode under
    // `match_actual`, annual-at-anniversaries under `annual`. The at-issue
    // statutory path inside `build_projection_map` follows the product's
    // own modal convention regardless (see `ReservePremiumMode` docs).
    let reserve_mode = inputs
        .recipe
        .premium_mode
        .resolve_mode(inputs.actual_premium_mode);
    let outer_premium_per_payment = inputs.gross_annual_premium / reserve_mode as f64;
    // ul-model-reg-gmf: solve the GMP before building the projection map
    // when any path is GMP-funded. The solve runs under THIS dispatch's
    // basis assumptions, so the alt-min recursion below automatically
    // re-solves its own GMP_alt under the alt-min basis (REQ-304).
    // T-320: on a cache hit the injected `AtIssueSolve` carries the GMP
    // (firing-invariant), so no re-solve happens per firing.
    let gmp_solve: Option<GmpSolveResult> = {
        let needs_gmp = match &inputs.recipe.projections {
            ProjectionsSpec::Named { paths } => paths
                .iter()
                .any(|p| p.funding == Some(PathFundingSpec::GmpSolve)),
            ProjectionsSpec::Reprojected => false,
        };
        if !needs_gmp {
            None
        } else if let Some(pre) = inputs.precomputed_solve
            && pre.gmp.is_some()
        {
            pre.gmp.clone()
        } else {
            Some(solve_guaranteed_maturity_premium(
                inputs.engine,
                inputs.product,
                inputs.assumptions,
                inputs.face_amount_override,
                // The policy's actual mode, not the recipe-resolved reserve
                // mode: the GMP has no annual option (2026-09-28).
                inputs.actual_premium_mode,
            )?)
        }
    };
    let projections = inputs.engine.build_projection_map(
        &inputs.recipe.projections,
        inputs.state,
        inputs.product,
        inputs.assumptions,
        inputs.gross_annual_premium,
        outer_premium_per_payment,
        12 / reserve_mode,
        inputs.horizon_months,
        inputs.face_amount_override,
        skip_at_issue_path,
        gmp_solve.as_ref().map(|g| (g.gmp_modal, g.premium_mode)),
        guaranteed_premium_plan(inputs),
        inputs.named_assumptions,
        inputs.scenario_registry,
        Some(inputs.recipe),
    )?;

    // ── Phase 2: derive commutation + solve Alpha/Beta ───────────────
    // Reuse the cached firing-invariant solve when injected (audit-perf P3
    // rework); otherwise derive it from the freshly built at-issue path. The
    // commutation clone on a cache hit is ~1% of the solve it replaces.
    let (alpha_beta, commutation, segment_solves) = if let Some(pre) = inputs
        .precomputed_solve
        .filter(|p| p.alpha_beta.is_some() || p.commutation.is_some())
    {
        (
            pre.alpha_beta,
            pre.commutation.clone(),
            pre.segment_solves.clone(),
        )
    } else if let Some(path_name) = at_issue_path_name {
        let path = projections.get(path_name).ok_or_else(|| {
            ActuarialError::FlexibleProduct(format!(
                "Recipe's valuation_premium.solve_against = '{}' but no such \
                 projection path was built; check projections slot.",
                path_name
            ))
        })?;
        let solve = derive_at_issue_solve(
            &path.path,
            inputs.assumptions,
            inputs.product.issue_age,
            inputs.state.issue_year,
            &inputs.recipe.valuation_premium,
            &inputs.recipe.expense_allowance,
        )?;
        (solve.alpha_beta, solve.commutation, solve.segment_solves)
    } else {
        (None, None, None)
    };

    // ── Prospective reserve at v=0 ───────────────────────────────────
    // For the TwoTierAlphaBeta scheme: prospective at issue = PV(DB) − Alpha
    // − Beta × annuity_y2_at_issue − E. By the solver's construction this
    // For TwoTierAlphaBeta and Segmented variants, the prospective
    // reserve at valuation month v comes from the Phase 9
    // `prospective_reserve_at_month` formula: PV at v of future deaths
    // minus PV at v of remaining Beta receipts. At v=0 this collapses
    // to the at-issue invariant (= Alpha + E by the solver's
    // construction); at later months it's the running carrier-side
    // balance.
    // **reinvest-dynamic-strategy R6 (REQ-520)** — the cash-flow-method arm
    // populates this from the same projection walk when the basis's
    // assumptions request it; every other reserve method leaves it `None`.
    let mut liability_duration: Option<f64> = None;
    let mut pv_benefits_opt: Option<f64> = None;
    let mut pv_expenses_by_name: std::collections::BTreeMap<String, f64> =
        std::collections::BTreeMap::new();
    // recipe-path-gpvad REQ-101: the walk's net cash flow, when requested.
    let mut net_cash_flows: Option<Vec<f64>> = None;
    // reserve-carry-path PR-2b: what the per-month re-evaluation needs from
    // the arms below (the cash-flow path and its discount; the deficiency
    // overlay's inputs; the prescribed path for the NPR floor).
    let mut carry_cash_flow: Option<(String, DiscountSource, usize)> = None;
    let mut carry_alt_min: Option<(f64, f64, Option<Vec<f64>>)> = None;
    let mut carry_segmented: Option<(std::sync::Arc<CommutationPath>, Vec<SegmentSolve>, f64)> =
        None;
    let mut prospective_reserve = match (alpha_beta, &commutation) {
        (Some(ab), Some(comm)) => {
            use crate::valuation_premium::prospective_reserve_at_month;
            prospective_reserve_at_month(comm, &ab, valuation_month_index)
        }
        _ => {
            if let ValuationPremiumSpec::CashFlowMethod {
                discount_at_naer,
                naer_config,
            } = &inputs.recipe.valuation_premium
            {
                let path_name = pick_cash_flow_path(&inputs.recipe.projections);
                let path = projections.get(&path_name).ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "CashFlowMethod requires path '{}' but no such path \
                         was built; check projections slot.",
                        path_name
                    ))
                })?;

                use crate::reserve_recipe::ProjectionAnchor;
                let entries_before_valuation = match path.anchor {
                    ProjectionAnchor::AtIssue => valuation_month_index,
                    ProjectionAnchor::AtValuation => 0,
                    ProjectionAnchor::AtEvent { policy_month } => valuation_month_index
                        .saturating_sub(policy_month.saturating_sub(1) as usize),
                };
                let forward_len = path.path.len().saturating_sub(entries_before_valuation);

                let path_scenario = match &inputs.recipe.projections {
                    ProjectionsSpec::Named { paths } => paths
                        .iter()
                        .find(|p| p.name == path_name)
                        .and_then(|p| p.scenario_id.as_deref())
                        .and_then(|sid| inputs.scenario_registry.and_then(|r| r.get(sid))),
                    ProjectionsSpec::Reprojected => None,
                };
                let effective_scenario = path_scenario.or(inputs.bound_scenario);

                let discount_source = if in_sr_fanout
                    && inputs.recipe.sr_discount
                        == crate::reserve_recipe::SrDiscountRule::Vm20Treasury105
                {
                    let scen = effective_scenario.ok_or_else(|| {
                        ActuarialError::FlexibleProduct(
                            "CashFlowMethod with sr_discount = vm20_treasury_105 requires a \
                             bound scenario on the SR fan-out path."
                                .into(),
                        )
                    })?;
                    if scen.months.is_empty() {
                        return Err(ActuarialError::FlexibleProduct(format!(
                            "Scenario #{} has 0 months; cannot build Vm20Treasury105 discount series.",
                            scen.scenario_index
                        )));
                    }
                    let rates: Vec<f64> = (0..forward_len.max(1))
                        .map(|m| {
                            let idx = m.min(scen.months.len() - 1);
                            let sm = &scen.months[idx];
                            let ust_1y = crate::naer::interpolate_yield(&sm.yield_curve, 12)
                                .unwrap_or(sm.risk_free_rate);
                            1.05 * ust_1y
                        })
                        .collect();
                    DiscountSource::from_forward_annual_rates(&rates)
                } else if *discount_at_naer {
                    let cfg = naer_config.as_ref().ok_or_else(|| {
                        ActuarialError::FlexibleProduct(
                            "CashFlowMethod with discount_at_naer = true requires \
                             naer_config to be Some. Author the inline naer_config \
                             on the recipe's valuation_premium slot."
                                .into(),
                        )
                    })?;
                    cfg.validate()?;
                    use crate::naer::{ReinvestmentStrategy, compute_naer};
                    match &cfg.reinvestment_strategy {
                        ReinvestmentStrategy::Constant => {
                            let naer_rate =
                                cfg.gross_yield - cfg.default_charge - cfg.expense_charge;
                            DiscountSource::Flat(naer_rate)
                        }
                        ReinvestmentStrategy::PortfolioRollover { .. }
                        | ReinvestmentStrategy::TenorMatchedRollover { .. } => {
                            if let Some(pre) = precomputed_discount {
                                pre.clone()
                            } else {
                                let scen = effective_scenario.ok_or_else(|| {
                                    ActuarialError::FlexibleProduct(
                                        "CashFlowMethod with rollover NAER strategy requires a \
                                         bound scenario via ProjectionPathSpec.scenario_id or \
                                         scenario_set fan-out (Phase 12+ scope). Use \
                                         ReinvestmentStrategy::Constant for flat-rate deterministic \
                                         reserves."
                                            .into(),
                                    )
                                })?;
                                if scen.months.is_empty() {
                                    return Err(ActuarialError::FlexibleProduct(format!(
                                        "Scenario #{} has 0 months; cannot build rollover NAER discount series.",
                                        scen.scenario_index
                                    )));
                                }
                                let mut rates = Vec::with_capacity(forward_len.max(1));
                                for m in 0..forward_len.max(1) {
                                    rates.push(compute_naer(cfg, scen, m as u32));
                                }
                                DiscountSource::from_forward_annual_rates(&rates)
                            }
                        }
                        ReinvestmentStrategy::MultiTenorRollover { .. } => {
                            if let Some(pre) = precomputed_discount {
                                pre.clone()
                            } else if let Some(scen) = effective_scenario {
                                if scen.months.is_empty() {
                                    return Err(ActuarialError::FlexibleProduct(format!(
                                        "Scenario #{} has 0 months; cannot build rollover NAER discount series.",
                                        scen.scenario_index
                                    )));
                                }
                                let mut rates = Vec::with_capacity(forward_len.max(1));
                                for m in 0..forward_len.max(1) {
                                    rates.push(compute_naer(cfg, scen, m as u32));
                                }
                                DiscountSource::from_forward_annual_rates(&rates)
                            } else {
                                let naer_rate =
                                    cfg.gross_yield - cfg.default_charge - cfg.expense_charge;
                                DiscountSource::Flat(naer_rate)
                            }
                        }
                    }
                } else {
                    inputs.assumptions.discount_source()
                };

                let mut dur = None;
                let mut ncf = inputs.assumptions.emit_net_cash_flows.then(Vec::new);
                let mut attribution = std::collections::BTreeMap::new();
                let mut pv_b = 0.0_f64;
                let prospective = compute_cash_flow_prospective_with_benefits(
                    &path.path,
                    entries_before_valuation,
                    &discount_source,
                    inputs
                        .assumptions
                        .accumulate_liability_duration
                        .then_some(&mut dur),
                    ncf.as_mut(),
                    Some(&mut attribution),
                    Some(&mut pv_b),
                );
                pv_benefits_opt = Some(pv_b);
                liability_duration = dur;
                net_cash_flows = ncf;
                pv_expenses_by_name = attribution;
                carry_cash_flow = Some((
                    path_name.clone(),
                    discount_source.clone(),
                    entries_before_valuation,
                ));
                prospective
            } else {
                return Err(ActuarialError::FlexibleProduct(
                    "Recipe-driven dispatch requires either a Phase 0 identity recipe \
                     (no slot extensions), a TwoTierAlphaBeta / Segmented \
                     valuation_premium, or CashFlowMethod. Got an unsupported \
                     variant."
                        .into(),
                ));
            }
        }
    };

    // ── Phase 3: adequacy ratio ──────────────────────────────────────
    // workbook-reserve-validation (REQ-240): the r-ratio denominator is
    // captured onto the breakdown for the validation workbook's tie-out.
    let mut guaranteed_maturity_fund: Option<f64> = None;
    let adequacy_ratio = match &inputs.recipe.adequacy_ratio {
        AdequacyRatioSpec::Unity => 1.0,
        // ul-model-reg-gmf: Model Reg r-ratio — GMF(v) read from the
        // GMP-funded at-issue track AT the valuation month (design §3.5),
        // per-contract (the path's eom_account_value is pool-level,
        // AV_per_contract × survivorship inforce).
        AdequacyRatioSpec::RRatioGmfTrack { gmf_path } => {
            let gmf = if valuation_month_index == 0 {
                // At-issue: compare the policy's opening fund against the
                // track's opening deposit — the first modal GMP payment.
                gmp_solve.as_ref().map(|g| g.gmp_modal).ok_or_else(|| {
                    ActuarialError::FlexibleProduct(
                        "RRatioGmfTrack requires a gmp_solve-funded path but no GMP \
                         was solved — validate_gmf_track_bindings should have caught \
                         this at library load"
                            .into(),
                    )
                })?
            } else if let Some(pre) = inputs.precomputed_solve
                && let Some(track) = &pre.gmf_track
            {
                // T-320 cache hit: the per-contract GMF track was captured
                // with the firing-invariant solve — no path build needed.
                *track.get(valuation_month_index - 1).ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "cached GMF track has {} months but the valuation month \
                         is {} — the track must run to maturity",
                        track.len(),
                        valuation_month_index
                    ))
                })?
            } else {
                let track = projections.get(gmf_path).ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "Recipe's adequacy_ratio.gmf_path = '{gmf_path}' but no such \
                         projection path was built; check projections slot."
                    ))
                })?;
                let period = track.path.get(valuation_month_index - 1).ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "GMF track '{gmf_path}' has {} months but the valuation \
                             month is {} — the track must run to maturity",
                        track.path.len(),
                        valuation_month_index
                    ))
                })?;
                if period.eom_inforce <= 0.0 {
                    return Err(ActuarialError::FlexibleProduct(format!(
                        "GMF track '{gmf_path}' inforce is non-positive at month {} — \
                         the statutory track decrements by guaranteed mortality only \
                         and must stay strictly positive",
                        valuation_month_index
                    )));
                }
                period.eom_account_value / period.eom_inforce
            };
            guaranteed_maturity_fund = Some(gmf);
            // REQ-312: a non-positive GMF on the GMP-funded track means the
            // construct is broken (the track endows by construction). Hard
            // error — the retired r_ratio_flex_ul `GMF ≤ 0 → r = 1` arm is
            // exactly what masked the aux-COI defect.
            if gmf <= 0.0 {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "GMF(v) = {gmf} on GMP-funded track '{gmf_path}' at valuation \
                     month {valuation_month_index} — non-positive guaranteed \
                     maturity fund; the GMF construct is broken (check the basis's \
                     COI table attachment and the GMP solve)"
                )));
            }
            compute_r_ratio(inputs.state.account_value, gmf)
        }
        // Phase 8: UnitarySegmentedSelector selects max(unitary, segmented)
        // directly (adequacy_ratio = 1.0). Computed below once prospective
        // reserve is resolved.
        AdequacyRatioSpec::UnitarySegmentedSelector => 1.0,
    };

    // Unitary reserve (computed once when either `UnitarySegmentedSelector`
    // or `FloorKind::Unitary` requires it at non-issue valuation dates).
    let needs_unitary_floor = inputs
        .recipe
        .floors
        .stack
        .iter()
        .any(|f| matches!(f, crate::reserve_recipe::FloorKind::Unitary));
    let uses_selector = matches!(
        inputs.recipe.adequacy_ratio,
        AdequacyRatioSpec::UnitarySegmentedSelector
    );
    let computed_unitary_reserve: Option<f64> = if needs_unitary_floor || uses_selector {
        if valuation_month_index == 0 {
            Some(0.0) // Phase 2 at-issue invariant
        } else {
            let comm = commutation.as_deref().ok_or_else(|| {
                ActuarialError::FlexibleProduct(format!(
                    "Unitary reserve (UnitarySegmentedSelector / FloorKind::Unitary) at \
                     valuation month {valuation_month_index} requires an at-issue commutation \
                     path (TwoTierAlphaBeta or Segmented valuation_premium)"
                ))
            })?;
            let e = match &inputs.recipe.expense_allowance {
                ExpenseAllowanceSpec::None => 0.0,
                ExpenseAllowanceSpec::UlCrvm1980 => ul_crvm_1980_expense_allowance(comm),
            };
            Some(crate::segmentation::compute_unitary_reserve_at_month(
                comm,
                e,
                valuation_month_index,
            )?)
        }
    } else {
        None
    };

    // Phase 8: apply the unitary-vs-segmented selector (`max(unitary, segmented)`).
    // At issue (`v == 0`), both unitary and segmented are 0.0 by construction
    // (selector reports Tied, preserving at-issue `prospective_reserve = Alpha + E`).
    // At non-issue (`v > 0`), both unitary and segmented reserves are evaluated at `v`
    // and the winning reserve becomes `prospective_reserve` (with `adequacy_ratio = 1.0`,
    // keeping `crvm_reserve == prospective_reserve * adequacy_ratio` exact).
    let selector_choice = if uses_selector {
        use crate::segmentation::{
            compute_segmented_reserve_at_month, select_unitary_or_segmented,
        };
        let unitary = computed_unitary_reserve.ok_or_else(|| {
            ActuarialError::FlexibleProduct(
                "AdequacyRatioSpec::UnitarySegmentedSelector requires a computed unitary reserve"
                    .into(),
            )
        })?;
        let (Some(comm), Some(solves)) = (commutation.as_deref(), segment_solves.as_deref()) else {
            return Err(ActuarialError::FlexibleProduct(format!(
                "AdequacyRatioSpec::UnitarySegmentedSelector at valuation month \
                 {valuation_month_index} requires a Segmented valuation_premium solve"
            )));
        };
        let segmented = compute_segmented_reserve_at_month(comm, solves, valuation_month_index);
        let (selected, choice) = select_unitary_or_segmented(unitary, segmented);
        if valuation_month_index > 0 {
            prospective_reserve = selected;
        }
        Some(choice)
    } else {
        None
    };
    let crvm_reserve = apply_adequacy_ratio(prospective_reserve, adequacy_ratio);

    // ── Phase 4: alt-min deficiency overlay ──────────────────────────
    // `disable_deficiency` short-circuits this match to the Disabled
    // arm — set to true only by the recursive alt-min call below to
    // prevent infinite recursion without cloning the recipe just to
    // mutate `recipe.deficiency`.
    let (deficiency_addition, alt_min_audit, segment_deficiency_audit) = if disable_deficiency {
        (0.0, None, None)
    } else {
        match &inputs.recipe.deficiency {
            DeficiencySpec::Disabled => (0.0, None, None),
            DeficiencySpec::AltMinBasis {
                assumption_set,
                gate_premium,
            } => {
                let alt_min_assumptions = inputs.alt_min_assumptions.ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "Recipe declares alt-min deficiency overlay (assumption_set = '{}') \
                         but no alt_min_assumptions were supplied to the dispatcher.",
                        assumption_set
                    ))
                })?;
                // Recursive: compute the alt-min reserve under the SAME
                // recipe (no clone) but with the alt-min assumptions and
                // the deficiency-disabled flag (otherwise infinite
                // recursion). Pre-fix this cloned the entire ReserveRecipe
                // just to flip `recipe.deficiency = Disabled`; the flag
                // achieves the same effect with zero allocation.
                // reserve-carry-path PR-2b: the overlay's per-month CRVM path
                // feeds the parent's deficiency at month k, so the overlay
                // emits exactly when the parent does.
                let alt_min_inputs = DispatcherInputs {
                    emit_carry_path: inputs.emit_carry_path,
                    carry_fund: inputs.carry_fund,
                    recipe: inputs.recipe,
                    engine: inputs.engine,
                    product: inputs.product,
                    assumptions: alt_min_assumptions,
                    alt_min_assumptions: None,
                    prescribed_assumptions: None,
                    scenario_registry: None,
                    state: inputs.state,
                    gross_annual_premium: inputs.gross_annual_premium,
                    actual_premium_mode: inputs.actual_premium_mode,
                    horizon_months: inputs.horizon_months,
                    // The alt-basis solve cached beside the primary one;
                    // without it the overlay re-solves GMP_alt and its
                    // Alpha/Beta at every firing.
                    precomputed_solve: inputs.precomputed_solve.and_then(|p| p.alt_min.as_deref()),
                    policy_gmp: None,
                    // The policy's own face: the overlay values the same
                    // policy on the alt-min basis, not the product's face.
                    face_amount_override: inputs.face_amount_override,
                    named_assumptions: inputs.named_assumptions,
                    bound_scenario: None,
                    group_exclusion: None,
                    valuation_date: inputs.valuation_date,
                };
                let alt_min_breakdown =
                    compute_single_scenario_breakdown_inner(&alt_min_inputs, true, false, None)?;
                // Beta from the BASIC-basis Alpha/Beta solve drives the
                // "is deficient?" gate, not the alt-min Beta.
                //
                // UNITS (deficient-premium golden fix, 2026-07-15): Beta is
                // a MONTHLY valuation premium — the whole commutation is in
                // month units (annuity_wl = (1 − Ax)/d_m with the MONTHLY
                // discount rate), so the gate must compare the LEVEL MONTHLY
                // equivalents. The pre-fix code compared the ANNUAL gross
                // against the monthly Beta, which biased the gate ×12
                // against firing — deficiency was unreachable for any
                // self-sustaining policy (an annual gross below one month's
                // Beta cannot even cover the policy fee).
                let basic_beta = alpha_beta.map(|ab| ab.beta).unwrap_or(f64::INFINITY);
                // ul-model-reg-gmf (DEC-303): the gate premium is
                // recipe-selected. `ActualGross` is the pre-feature gate;
                // `Gmp` is the Model Reg form — the GMP (solved above under
                // the BASIC basis) vs the basic Beta, both as level monthly
                // equivalents. Deficiency then depends on the product's
                // guaranteed pricing, not on what the policyholder pays.
                let gate_gross_monthly = match gate_premium {
                    GatePremiumSpec::ActualGross => inputs.gross_annual_premium / 12.0,
                    GatePremiumSpec::Gmp => {
                        let g = gmp_solve.as_ref().ok_or_else(|| {
                            ActuarialError::FlexibleProduct(
                                "deficiency gate_premium = gmp but no GMP was solved \
                                 — validate_gmf_track_bindings should have caught \
                                 this at library load"
                                    .into(),
                            )
                        })?;
                        g.gmp_annualized / 12.0
                    }
                };
                let addition = compute_deficiency_addition(&DeficiencyContext {
                    basic_reserve: crvm_reserve,
                    alt_min_reserve: alt_min_breakdown.crvm_reserve,
                    gross_premium: gate_gross_monthly,
                    valuation_premium_beta: basic_beta,
                });
                carry_alt_min = Some((
                    basic_beta,
                    gate_gross_monthly,
                    alt_min_breakdown.carry_crvm.clone(),
                ));
                // xxx-axxx (REQ-420): under the Gmp gate the alt-min
                // chain's intermediates travel on the breakdown at full
                // f64 — the fired-gate workbook leg cannot re-derive
                // GMP_alt at sheet precision. Under ActualGross the
                // fields stay None (pre-feature row set unchanged).
                let audit =
                    matches!(gate_premium, GatePremiumSpec::Gmp).then_some(alt_min_breakdown);
                (addition, audit, None)
            }
            // xxx-axxx (T-460, REQ-440/441): the Regulation XXX
            // per-segment deficiency. NOT recursive — the arm derives a
            // deficiency-basis at-issue solve directly (the per-segment
            // betas + commutation are the whole construct; nothing else
            // of an alt-basis recipe evaluation is consumed), then hands
            // off to the pure PV-of-shortfall function.
            DeficiencySpec::SegmentedAltMin {
                assumption_set,
                gate_premium,
            } => {
                let alt_min_assumptions = inputs.alt_min_assumptions.ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "Recipe declares segmented deficiency (assumption_set = '{}') \
                         but no alt_min_assumptions were supplied to the dispatcher.",
                        assumption_set
                    ))
                })?;
                // Library load enforces a Segmented premium (REQ-442);
                // this guards programmatically-built recipes.
                let Some(path_name) = at_issue_path_name else {
                    return Err(ActuarialError::FlexibleProduct(
                        "deficiency = segmented_alt_min requires a Segmented valuation \
                         premium with a solve_against path (REQ-442)"
                            .into(),
                    ));
                };
                // The XXX construct's solve path is legacy-funded; a
                // gmp_solve-funded solve path would need an alt-basis
                // GMP-funded track here — no recipe shape does this, so
                // refuse rather than silently build the wrong path.
                if let ProjectionsSpec::Named { paths } = &inputs.recipe.projections
                    && paths.iter().any(|p| {
                        p.name == *path_name && p.funding == Some(PathFundingSpec::GmpSolve)
                    })
                {
                    return Err(ActuarialError::FlexibleProduct(
                        "deficiency = segmented_alt_min on a gmp_solve-funded solve path \
                         is not supported (the deficiency-basis track would need its own \
                         alt GMP solve)"
                            .into(),
                    ));
                }
                // REQ-441: the deficiency-basis at-issue construct — same
                // shape as build_projection_map's AtIssue arm (hybrid
                // legacy seed, uncapped to maturity), under the
                // deficiency-basis assumptions (aux-COI already attached
                // by the caller — the deficient-premium-golden lesson).
                // Cached beside the primary solve when injected.
                let alt_solve = match inputs.precomputed_solve.and_then(|p| p.alt_min.as_deref()) {
                    Some(cached) => cached.clone(),
                    None => {
                        let at_issue_horizon = (inputs.product.maturity_age * 12)
                            .saturating_sub(inputs.product.issue_age * 12);
                        let alt_path = inputs.engine.project_at_issue_path(
                            inputs.product,
                            alt_min_assumptions,
                            inputs.gross_annual_premium,
                            at_issue_horizon,
                            inputs.face_amount_override,
                        )?;
                        derive_at_issue_solve(
                            &alt_path,
                            alt_min_assumptions,
                            inputs.product.issue_age,
                            inputs.state.issue_year,
                            &inputs.recipe.valuation_premium,
                            &inputs.recipe.expense_allowance,
                        )?
                    }
                };
                let (Some(def_comm), Some(def_solves)) =
                    (alt_solve.commutation, alt_solve.segment_solves)
                else {
                    return Err(ActuarialError::FlexibleProduct(
                        "segmented deficiency: the deficiency-basis solve produced no \
                         segment solves — the Segmented premium slot should have \
                         guaranteed them"
                            .into(),
                    ));
                };
                // Same gate-premium resolution as the AltMinBasis arm
                // (level monthly equivalents; the Gmp arm reads the solve
                // done above under the BASIC basis).
                let gate_gross_monthly = match gate_premium {
                    GatePremiumSpec::ActualGross => inputs.gross_annual_premium / 12.0,
                    GatePremiumSpec::Gmp => {
                        let g = gmp_solve.as_ref().ok_or_else(|| {
                            ActuarialError::FlexibleProduct(
                                "deficiency gate_premium = gmp but no GMP was solved \
                                 — validate_gmf_track_bindings should have caught \
                                 this at library load"
                                    .into(),
                            )
                        })?;
                        g.gmp_annualized / 12.0
                    }
                };
                let result = compute_segmented_deficiency_addition(
                    &def_comm,
                    &def_solves,
                    gate_gross_monthly,
                    valuation_month_index,
                );
                let audit: Vec<crate::breakdown::SegmentDeficiencyBreakdown> = result
                    .per_segment
                    .iter()
                    .map(|d| crate::breakdown::SegmentDeficiencyBreakdown {
                        start_policy_month: d.start_idx as u32 + 1,
                        end_policy_month: d.end_idx as u32 + 1,
                        deficiency_beta: d.deficiency_beta,
                        gate_premium_monthly: gate_gross_monthly,
                        deficient: d.deficient,
                        pv_shortfall: d.pv_shortfall,
                    })
                    .collect();
                carry_segmented = Some((def_comm, def_solves, gate_gross_monthly));
                (result.addition, None, Some(audit))
            }
        }
    };
    let subtotal = crvm_reserve + deficiency_addition;

    // ── Phase 3: floor stack ─────────────────────────────────────────
    // The CSV floor is the statutory cash surrender value, AV − surrender
    // charge, looked up from the product's surrender schedule at the current
    // policy year (the same lookup the projection's CalculateSurrenderValue
    // step uses). The policy loan is NOT netted: for statutory reserving it
    // is a separately admitted asset that offsets at all times, so the
    // reserve liability is held gross of the loan (see floors::csv_floor).
    let policy_year = (valuation_month_index / 12) as u32 + 1;
    let surrender_charge = inputs
        .product
        .surrender_schedule
        .get_charge(policy_year, inputs.state.account_value);
    // Phase 8: Unitary floor reuses `computed_unitary_reserve` evaluated above
    // (0.0 at issue; real whole-policy CRVM unitary reserve at `v > 0`).
    let shadow_path_name = inputs.recipe.floors.stack.iter().find_map(|f| match f {
        crate::reserve_recipe::FloorKind::ShadowAccountFunded { shadow_path } => {
            Some(shadow_path.as_str())
        }
        _ => None,
    });
    let unitary_reserve_value = if needs_unitary_floor {
        computed_unitary_reserve
    } else {
        None
    };

    let shadow_fund_value = if let Some(name) = shadow_path_name {
        let proj = projections.get(name).ok_or_else(|| {
            ActuarialError::FlexibleProduct(format!(
                "Recipe's floor `ShadowAccountFunded(shadow_path = '{}')` but no \
                 such projection path was built; check projections slot.",
                name
            ))
        })?;
        // Read the per-contract EOM account value at the valuation date
        // (`proj.path` carries pool-level `eom_account_value = AV * eom_inforce`).
        // For `AtIssue` / `AtEvent { policy_month: 1 }`: index 0 at issue (v == 0),
        // and index `v - policy_month` at non-issue (completed month v, matching
        // `RRatioGmfTrack`). A negative shadow fund provides nothing.
        let period_idx = match proj.anchor {
            crate::reserve_recipe::ProjectionAnchor::AtIssue => {
                valuation_month_index.saturating_sub(1)
            }
            crate::reserve_recipe::ProjectionAnchor::AtEvent { policy_month } => {
                if valuation_month_index == 0 {
                    0
                } else {
                    let start = policy_month as usize;
                    if valuation_month_index < start {
                        return Err(ActuarialError::FlexibleProduct(format!(
                            "ShadowAccountFunded path '{name}' is anchored at policy month \
                             {policy_month}, which is after valuation month {valuation_month_index}"
                        )));
                    }
                    valuation_month_index - start
                }
            }
            crate::reserve_recipe::ProjectionAnchor::AtValuation => 0,
        };
        let period = proj.path.get(period_idx).ok_or_else(|| {
            ActuarialError::FlexibleProduct(format!(
                "ShadowAccountFunded path '{name}' has {} months but valuation month \
                 {valuation_month_index} requires index {period_idx}",
                proj.path.len()
            ))
        })?;
        let per_contract = if period.eom_inforce > 0.0 {
            (period.eom_account_value / period.eom_inforce).max(0.0)
        } else {
            0.0
        };
        Some(per_contract)
    } else {
        None
    };

    // Phase 11: NPR floor — when in stack, compute NPR via the npr
    // primitive against caller-supplied prescribed_assumptions.
    let needs_npr = inputs.recipe.floors.stack.iter().any(|f| {
        matches!(
            f,
            crate::reserve_recipe::FloorKind::NetPremiumReserve { .. }
        )
    });
    let mut carry_npr: Option<crate::npr::NprSolve> = None;
    let npr_value = if needs_npr {
        let prescribed = inputs.prescribed_assumptions.ok_or_else(|| {
            ActuarialError::FlexibleProduct(
                "Recipe declares NetPremiumReserve floor but no \
                 prescribed_assumptions were supplied to the dispatcher. \
                 Resolve the basis named in NprConfig.prescribed_basis and \
                 supply via DispatcherInputs.prescribed_assumptions."
                    .into(),
            )
        })?;
        let npr_solve = match inputs.precomputed_solve.and_then(|p| p.npr.as_ref()) {
            Some(cached) => cached.clone(),
            None => derive_npr_for_inputs(inputs, prescribed)?,
        };
        let npr = npr_solve.at_month(valuation_month_index);
        carry_npr = Some(npr_solve);
        Some(npr)
    } else {
        None
    };

    let floor_ctx = FloorContext {
        account_value: inputs.state.account_value,
        surrender_charge,
        specified_amount: inputs
            .face_amount_override
            .unwrap_or(inputs.product.face_amount),
        // Phase 9: derived from state.policy_month for non-issue dispatch.
        valuation_month_index,
        commutation: commutation.as_deref(),
        unitary_reserve: unitary_reserve_value,
        shadow_fund_value,
        npr_value,
    };
    let floored = apply_floor_stack(subtotal, &inputs.recipe.floors, &floor_ctx);

    // ── Phase 5: offset stack ────────────────────────────────────────
    let offset_ctx = OffsetContext {
        gross_annual_premium: inputs.gross_annual_premium,
        // premium-mode knob: `annual` resolves to mode 1, collapsing the
        // `LevelModal` DPA factor to 1.0.
        premium_mode: inputs
            .recipe
            .premium_mode
            .resolve_mode(inputs.actual_premium_mode),
        // Phase 9: derived from state.policy_month for non-issue dispatch.
        month_in_year,
    };
    let offsets = apply_offset_stack(&inputs.recipe.offsets, &offset_ctx);

    let nsl = floored.reserve + offsets.total;

    // ── reserve-carry-path PR-2b (FR-2): the same composition at v + k ──
    // Everything the firing built is reused: the commutation and Alpha/Beta
    // solve, the projection paths, the alt-min overlay's own path, the
    // prescribed path. A slot the re-evaluation cannot reproduce carries the
    // fired value flat (FR-7).
    let (carry_path, carry_crvm) = if inputs.emit_carry_path {
        use crate::inner_loop::{CARRY_PATH_MONTHS, CarryKind, CarryPath};
        use crate::reserve_recipe::ProjectionAnchor;
        // The policy's fund at v + k feeds the r-ratio and the cash-value
        // floor, and on a young UL it is most of the reserve's growth. An
        // at-valuation projection in the map supplies it month by month; a
        // recipe with none (the model-regulation recipe projects only an
        // at-issue GMF track) gets a twelve-month reprojection on the same
        // basis here — one short walk per firing. A fresh firing would read
        // the actual fund either way; that is the spec's accepted
        // second-order difference, carried by the next true-up.
        enum PeriodsRef<'a> {
            Borrowed(&'a [crate::output::MonthlyPeriod]),
            Owned(Vec<crate::output::MonthlyPeriod>),
        }
        impl PeriodsRef<'_> {
            fn as_slice(&self) -> &[crate::output::MonthlyPeriod] {
                match self {
                    Self::Borrowed(s) => s,
                    Self::Owned(v) => v.as_slice(),
                }
            }
        }
        let at_valuation_periods: Option<PeriodsRef<'_>> = {
            let in_map: Option<&[crate::output::MonthlyPeriod]> =
                inputs.carry_fund.map(|f| f.periods).or_else(|| {
                    projections
                        .names()
                        .into_iter()
                        .filter_map(|n| projections.get(n))
                        .find(|p| matches!(p.anchor, ProjectionAnchor::AtValuation))
                        .map(|p| p.path.as_slice())
                });
            let needs_fund = matches!(
                inputs.recipe.adequacy_ratio,
                AdequacyRatioSpec::RRatioGmfTrack { .. }
            ) || inputs
                .recipe
                .floors
                .stack
                .iter()
                .any(|f| matches!(f, crate::reserve_recipe::FloorKind::CashSurrenderValue));
            match in_map {
                Some(path) => Some(PeriodsRef::Borrowed(path)),
                None if needs_fund => {
                    let reprojected = inputs.engine.project_reprojected_path(
                        inputs.state,
                        inputs.product,
                        inputs.assumptions,
                        outer_premium_per_payment,
                        12 / reserve_mode,
                        CARRY_PATH_MONTHS as u32,
                        inputs.face_amount_override,
                    )?;
                    Some(PeriodsRef::Owned(reprojected))
                }
                None => None,
            }
        };
        let flat = matches!(
            inputs.recipe.adequacy_ratio,
            AdequacyRatioSpec::UnitarySegmentedSelector
        ) || needs_unitary_floor
            || shadow_path_name.is_some()
            || (alpha_beta.is_none() && carry_cash_flow.is_none());
        if flat {
            (
                Some(CarryPath::flat(nsl)),
                Some(vec![crvm_reserve; CARRY_PATH_MONTHS]),
            )
        } else {
            let mut r = [0.0; CARRY_PATH_MONTHS];
            let mut crvm_path = Vec::with_capacity(CARRY_PATH_MONTHS);
            let mut len = 0u8;
            let at_val_slice = at_valuation_periods.as_ref().map(PeriodsRef::as_slice);
            // Precompute carry-path prospective reserves for cash-flow recipes in a single
            // pass (O(T) backward Horner for Flat; precomputed factors for Curve/ForwardSeries)
            // instead of 12 full-horizon re-walks.
            let carry_cf_prospective: Option<[Option<f64>; CARRY_PATH_MONTHS]> =
                if alpha_beta.is_none() {
                    carry_cash_flow
                        .as_ref()
                        .and_then(|(path_name, ds, before)| {
                            projections.get(path_name).map(|path| {
                                precompute_carry_cash_flow_prospective(&path.path, *before, ds)
                            })
                        })
                } else {
                    None
                };
            for k in 1..=CARRY_PATH_MONTHS {
                let vk = valuation_month_index + k;
                let fund_k = match at_val_slice {
                    Some(path) => match path.get(k - 1) {
                        Some(per) if per.eom_inforce > 0.0 => {
                            Some(per.eom_account_value / per.eom_inforce)
                        }
                        // The valuation projection has ended: the policy's
                        // projected terminal is inside the window.
                        _ => None,
                    },
                    None => Some(inputs.state.account_value),
                };
                let Some(fund_k) = fund_k else {
                    break;
                };
                let prospective_k = match (alpha_beta, &commutation) {
                    (Some(ab), Some(comm)) => {
                        if vk >= comm.n {
                            break;
                        }
                        crate::valuation_premium::prospective_reserve_at_month(comm, &ab, vk)
                    }
                    _ => match carry_cf_prospective.and_then(|arr| arr[k - 1]) {
                        Some(v) => v,
                        None => break,
                    },
                };
                let adequacy_k = match &inputs.recipe.adequacy_ratio {
                    AdequacyRatioSpec::Unity | AdequacyRatioSpec::UnitarySegmentedSelector => 1.0,
                    AdequacyRatioSpec::RRatioGmfTrack { gmf_path } => {
                        let gmf_k = if let Some(pre) = inputs.precomputed_solve
                            && let Some(track) = &pre.gmf_track
                        {
                            track.get(vk - 1).copied()
                        } else {
                            projections
                                .get(gmf_path)
                                .and_then(|t| t.path.get(vk - 1))
                                .filter(|per| per.eom_inforce > 0.0)
                                .map(|per| per.eom_account_value / per.eom_inforce)
                        };
                        let Some(gmf_k) = gmf_k.filter(|g| *g > 0.0) else {
                            break;
                        };
                        compute_r_ratio(fund_k, gmf_k)
                    }
                };
                let crvm_k = apply_adequacy_ratio(prospective_k, adequacy_k);
                let deficiency_k = if disable_deficiency {
                    0.0
                } else {
                    match &inputs.recipe.deficiency {
                        DeficiencySpec::Disabled => 0.0,
                        DeficiencySpec::AltMinBasis { .. } => {
                            let Some((basic_beta, gate, alt)) = carry_alt_min.as_ref() else {
                                break;
                            };
                            let Some(alt_k) = alt.as_ref().and_then(|a| a.get(k - 1)).copied()
                            else {
                                break;
                            };
                            compute_deficiency_addition(&DeficiencyContext {
                                basic_reserve: crvm_k,
                                alt_min_reserve: alt_k,
                                gross_premium: *gate,
                                valuation_premium_beta: *basic_beta,
                            })
                        }
                        DeficiencySpec::SegmentedAltMin { .. } => {
                            let Some((comm, solves, gate)) = carry_segmented.as_ref() else {
                                break;
                            };
                            compute_segmented_deficiency_addition(comm, solves, *gate, vk).addition
                        }
                    }
                };
                let subtotal_k = crvm_k + deficiency_k;
                let fund_for_floor = fund_k;
                let policy_year_k = (vk / 12) as u32 + 1;
                let npr_k = carry_npr.as_ref().map(|npr_solve| npr_solve.at_month(vk));
                let ctx_k = FloorContext {
                    account_value: fund_for_floor,
                    surrender_charge: inputs
                        .product
                        .surrender_schedule
                        .get_charge(policy_year_k, fund_for_floor),
                    specified_amount: inputs
                        .face_amount_override
                        .unwrap_or(inputs.product.face_amount),
                    valuation_month_index: vk,
                    commutation: commutation.as_deref(),
                    unitary_reserve: None,
                    shadow_fund_value: None,
                    npr_value: npr_k,
                };
                let floored_k = apply_floor_stack(subtotal_k, &inputs.recipe.floors, &ctx_k);
                let offsets_k = apply_offset_stack(
                    &inputs.recipe.offsets,
                    &OffsetContext {
                        gross_annual_premium: inputs.gross_annual_premium,
                        premium_mode: inputs
                            .recipe
                            .premium_mode
                            .resolve_mode(inputs.actual_premium_mode),
                        month_in_year: (vk % 12) as u32,
                    },
                );
                r[k - 1] = floored_k.reserve + offsets_k.total;
                crvm_path.push(crvm_k);
                len = k as u8;
            }
            (
                Some(CarryPath {
                    r,
                    len,
                    kind: CarryKind::Path,
                }),
                Some(crvm_path),
            )
        }
    } else {
        (None, None)
    };

    // Phase 8: convert per-segment Alpha/Beta solves into the audit-shape
    // SegmentBreakdown vector for the breakdown's `segments` field.
    let segments_audit = segment_solves.as_ref().map(|solves| {
        solves
            .iter()
            .map(|s| crate::breakdown::SegmentBreakdown {
                start_policy_month: (s.segment.start_idx as u32) + 1,
                end_policy_month: (s.segment.end_idx as u32) + 1,
                alpha: s.alpha_beta.alpha,
                beta: s.alpha_beta.beta,
                expense_allowance: s.alpha_beta.expense_allowance,
                segment_reserve_at_start: s.segment_reserve_at_start,
            })
            .collect::<Vec<_>>()
    });

    Ok(ReserveBreakdown {
        prospective_reserve,
        pv_benefits: pv_benefits_opt,
        adequacy_ratio,
        crvm_reserve,
        // workbook-reserve-validation (REQ-240): the Alpha/Beta solve
        // intermediates and the r-ratio denominator, for the validation
        // workbook's tie-outs. None when the recipe has no such stage.
        alpha: alpha_beta.map(|ab| ab.alpha),
        beta: alpha_beta.map(|ab| ab.beta),
        expense_allowance: alpha_beta.map(|ab| ab.expense_allowance),
        pv_maturity_benefit: alpha_beta
            .and(commutation.as_ref())
            .map(|c| c.pv_maturity_benefit_at_issue()),
        guaranteed_maturity_fund,
        // ul-model-reg-gmf (REQ-351): the solved GMP at raw f64 — modal
        // and annualized travel together so no consumer re-derives units.
        guaranteed_maturity_premium_modal: gmp_solve.as_ref().map(|g| g.gmp_modal),
        guaranteed_maturity_premium_annualized: gmp_solve.as_ref().map(|g| g.gmp_annualized),
        // xxx-axxx (REQ-420/421): the alt-min chain, populated only under
        // the Gmp gate. `deficiency_addition = max(0, alt_min_crvm_reserve
        // − crvm_reserve)` stays re-derivable from these fields.
        alt_min_gmp_modal: alt_min_audit
            .as_ref()
            .and_then(|b| b.guaranteed_maturity_premium_modal),
        alt_min_gmp_annualized: alt_min_audit
            .as_ref()
            .and_then(|b| b.guaranteed_maturity_premium_annualized),
        alt_min_guaranteed_maturity_fund: alt_min_audit
            .as_ref()
            .and_then(|b| b.guaranteed_maturity_fund),
        alt_min_adequacy_ratio: alt_min_audit.as_ref().map(|b| b.adequacy_ratio),
        alt_min_prospective_reserve: alt_min_audit.as_ref().map(|b| b.prospective_reserve),
        alt_min_crvm_reserve: alt_min_audit.as_ref().map(|b| b.crvm_reserve),
        deficiency_addition,
        subtotal,
        floored_reserve: floored.reserve,
        binding_floor_index: floored.binding_floor_index,
        binding_floor_name: floored.binding_floor_name,
        floor_values: floored.floor_values,
        offset_values: offsets.values,
        offset_total: offsets.total,
        nsl,
        segments: segments_audit,
        selector_choice,
        // xxx-axxx (REQ-443): per-segment detail from the SegmentedAltMin
        // arm; None for every other deficiency variant.
        segment_deficiency: segment_deficiency_audit,
        // Phase 9: Single aggregation collapses to a no-op (the
        // dispatcher returns one breakdown per call). Non-Single
        // aggregations populate these via apply_aggregation in the
        // refactored aggregation loop (Task 57).
        scenario_breakdowns: None,
        aggregation_metadata: None,
        // Phase 13: inner per-scenario evaluation doesn't carry
        // sr_status — that lives on the outer aggregation result.
        sr_status: None,
        sert_metadata: None,
        // Phase 14: per-component composition is the outer dispatcher's
        // concern; inner evaluations leave these None.
        reported_reserve_components: None,
        reported_reserve: None,
        // R6: surfaced from the cash-flow-method walk above (None otherwise).
        liability_duration,
        pv_expenses_by_name,
        // recipe-path-gpvad: from the same walk, when requested; the
        // scenario tag is set by the fan-out that owns this breakdown.
        net_cash_flows,
        scenario_name: None,
        block_gpvad: None,
        carry_path,
        carry_crvm,
        expense_inflation: None,
    })
}

/// **Phase 13** — Stochastic Exclusion Test gate. Returns `Some(breakdown)`
/// when SR is short-circuited (the carrier holds DR / NPR per the SET
/// outcome) or `None` when the dispatcher should fall through to the
/// full SR fan-out.
///
/// The gate executes in this order:
///
/// 1. `StochasticExclusionSpec::Always { method, attestation_ref }` →
///    evaluate the recipe under the designated deterministic scenario
///    (single inner evaluation, no fan-out, no aggregation), populate
///    `sr_status = SkippedAlways`, return.
/// 2. `StochasticExclusionSpec::Test(Ratio { threshold, baseline_set,
///    deterministic_scenario })` → evaluate the recipe under the
///    deterministic scenario to get DR; evaluate under all baseline_set
///    scenarios to get the per-scenario reserves; compute the ratio; if
///    Pass, return DR with `sr_status = SkippedTestPassed`; if Fail,
///    return None (caller falls through to the existing fan-out which
///    will set `sr_status = Computed`).
/// 3. `StochasticExclusionSpec::Never` → return None.
///
/// The deterministic scenario must be in the registry. Both the
/// scenario_registry and prescribed_assumptions (if NPR floor is in the
/// stack) must be supplied; missing either errors clearly.
enum ExclusionGateResult {
    /// SR is skipped; return this deterministic breakdown immediately.
    ShortCircuit(Box<ReserveBreakdown>),
    /// Proceed to SR fan-out, optionally carrying `sert_metadata` and reusable
    /// per-scenario breakdowns (when standalone SERT already evaluated the
    /// exact SR scenario set under identical assumptions and discount rule).
    ProceedToSr {
        sert_metadata: Option<crate::breakdown::SertAuditMetadata>,
        reusable_breakdowns: Option<Vec<ReserveBreakdown>>,
    },
}

fn check_exclusion_gate(inputs: &DispatcherInputs<'_>) -> ActuarialResult<ExclusionGateResult> {
    use crate::breakdown::{SertAuditMetadata, SrStatus};
    use crate::exclusion::{ExclusionTestOutcome, compute_vm20_sert_ratio, evaluate_ratio_test};
    use crate::reserve_recipe::{
        ExclusionTest, MissingSertPolicy, SrDiscountRule, StochasticExclusionSpec,
    };
    use actuarial_math::scenario::prescribed_vm20::SertSetSource;

    match &inputs.recipe.stochastic_exclusion {
        StochasticExclusionSpec::Never => Ok(ExclusionGateResult::ProceedToSr {
            sert_metadata: None,
            reusable_breakdowns: None,
        }),
        StochasticExclusionSpec::Always {
            method,
            attestation_ref,
        } => {
            let det_scenario = pick_deterministic_scenario_for_skip(inputs)?;
            let mut breakdown = with_scenario_bound_inputs(
                inputs,
                det_scenario,
                compute_single_scenario_breakdown,
            )?;
            breakdown.sr_status = Some(SrStatus::SkippedAlways {
                method: *method,
                attestation_ref: attestation_ref.clone(),
            });
            Ok(ExclusionGateResult::ShortCircuit(Box::new(breakdown)))
        }
        StochasticExclusionSpec::Test {
            test:
                ExclusionTest::Ratio {
                    threshold,
                    baseline_set,
                    deterministic_scenario,
                    baseline_scenario,
                    sert_assumption_set,
                    on_missing_published_set,
                },
        } => {
            let registry = inputs.scenario_registry.ok_or_else(|| {
                ActuarialError::FlexibleProduct(
                    "Recipe declares stochastic_exclusion = Test(Ratio) but no \
                     scenario_registry was supplied to the dispatcher."
                        .into(),
                )
            })?;
            let det = registry.get(deterministic_scenario).ok_or_else(|| {
                ActuarialError::FlexibleProduct(format!(
                    "Recipe's deterministic_scenario = '{}' is not in the \
                     registry. Register it via ScenarioRegistry.register or \
                     register_generated_set.",
                    deterministic_scenario
                ))
            })?;

            // Fast path when the ALM orchestrator supplied a cached group-level
            // SERT decision for `(basis, block, Vm20ReservingCategory)`.
            if let Some(group_decision) = inputs.group_exclusion {
                return match group_decision {
                    GroupExclusionDecision::Pass(meta) => {
                        let mut det_breakdown = with_scenario_bound_inputs(
                            inputs,
                            det,
                            compute_single_scenario_breakdown,
                        )?;
                        det_breakdown.sr_status = Some(SrStatus::SkippedTestPassed {
                            threshold: meta.threshold,
                            ratio: meta.ratio,
                            worst_scenario_reserve: meta.worst_other_adr,
                            dr: det_breakdown.nsl,
                        });
                        det_breakdown.sert_metadata = Some(meta.clone());
                        Ok(ExclusionGateResult::ShortCircuit(Box::new(det_breakdown)))
                    }
                    GroupExclusionDecision::Fail(meta) => Ok(ExclusionGateResult::ProceedToSr {
                        sert_metadata: Some(meta.clone()),
                        reusable_breakdowns: None,
                    }),
                };
            }

            let sert_source = registry.sert_source(baseline_set).cloned();
            let sert_as_of_date = match &sert_source {
                Some(SertSetSource::Published { as_of_date }) => Some(as_of_date.clone()),
                _ => None,
            };
            if *on_missing_published_set == MissingSertPolicy::Error
                && !matches!(sert_source, Some(SertSetSource::Published { .. }))
            {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "Exclusion test baseline_set = '{}' requires a published SERT scenario set \
                     (on_missing_published_set = 'error'), got {:?}.",
                    baseline_set, sert_source
                )));
            }

            let sert_base: &FlexibleAssumptions<'_> = if let Some(set_name) = sert_assumption_set {
                let map_ref = inputs.named_assumptions.ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "Exclusion test declares sert_assumption_set = '{}', but no \
                             named_assumptions map was supplied to DispatcherInputs.",
                        set_name
                    ))
                })?;
                map_ref.get(set_name).ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "Exclusion test declares sert_assumption_set = '{}', which was \
                             not found in DispatcherInputs.named_assumptions.",
                        set_name
                    ))
                })?
            } else {
                inputs.assumptions
            };

            let matching = registry.matching_set_names(baseline_set);
            if matching.is_empty() {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "Exclusion test's baseline_set = '{}' matches 0 scenarios \
                     in the registry.",
                    baseline_set
                )));
            }

            let can_reuse_for_sr = inputs.recipe.requires_scenario_set_fanout()
                == Some(baseline_set.as_str())
                && sert_assumption_set.is_none()
                && inputs.recipe.sr_discount == SrDiscountRule::RecipeValuationPremium;

            if let Some(baseline_scen_name) = baseline_scenario.as_deref() {
                let baseline_scen = registry.get(baseline_scen_name).ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "Exclusion test's baseline_scenario = '{}' is not in the \
                         scenario_registry.",
                        baseline_scen_name
                    ))
                })?;

                let mut matching_breakdowns = Vec::with_capacity(matching.len());
                let mut base_adr_opt: Option<(f64, f64)> = None;
                let mut other_adrs = Vec::with_capacity(matching.len());

                for &name in &matching {
                    let scen = registry.get(name).ok_or_else(|| {
                        ActuarialError::FlexibleProduct(format!(
                            "Scenario '{}' was in matching_set_names('{}') but lookup failed",
                            name, baseline_set
                        ))
                    })?;
                    let mut bd = with_custom_scenario_bound_inputs(
                        inputs,
                        sert_base,
                        scen,
                        compute_single_scenario_breakdown,
                    )?;
                    if name == baseline_scen_name {
                        base_adr_opt =
                            Some((bd.prospective_reserve, bd.pv_benefits.unwrap_or(0.0)));
                    } else {
                        other_adrs.push(bd.prospective_reserve);
                    }
                    bd.scenario_name = Some(name.to_string());
                    matching_breakdowns.push(bd);
                }

                let (baseline_adr, baseline_pv_benefits) = match base_adr_opt {
                    Some(pair) => pair,
                    None => {
                        let bd = with_custom_scenario_bound_inputs(
                            inputs,
                            sert_base,
                            baseline_scen,
                            compute_single_scenario_breakdown,
                        )?;
                        (bd.prospective_reserve, bd.pv_benefits.unwrap_or(0.0))
                    }
                };

                let (sert_res, outcome) = compute_vm20_sert_ratio(
                    baseline_adr,
                    &other_adrs,
                    baseline_pv_benefits,
                    *threshold,
                )?;
                let meta = SertAuditMetadata {
                    baseline_adr: sert_res.baseline_adr,
                    worst_other_adr: sert_res.worst_other_adr,
                    pv_benefits_denom: sert_res.pv_benefits_denom,
                    ratio: sert_res.ratio,
                    threshold: *threshold,
                    test_valuation_date: inputs.valuation_date.map(str::to_owned),
                    sert_as_of_date,
                    sert_source,
                };

                match outcome {
                    ExclusionTestOutcome::Pass => {
                        let mut det_breakdown = with_scenario_bound_inputs(
                            inputs,
                            det,
                            compute_single_scenario_breakdown,
                        )?;
                        det_breakdown.sr_status = Some(SrStatus::SkippedTestPassed {
                            threshold: *threshold,
                            ratio: meta.ratio,
                            worst_scenario_reserve: meta.worst_other_adr,
                            dr: det_breakdown.nsl,
                        });
                        det_breakdown.sert_metadata = Some(meta);
                        Ok(ExclusionGateResult::ShortCircuit(Box::new(det_breakdown)))
                    }
                    ExclusionTestOutcome::Fail => Ok(ExclusionGateResult::ProceedToSr {
                        sert_metadata: Some(meta),
                        reusable_breakdowns: can_reuse_for_sr.then_some(matching_breakdowns),
                    }),
                }
            } else {
                // Legacy (worst_nsl - dr) / dr Ratio test when baseline_scenario is None.
                let det_breakdown =
                    with_scenario_bound_inputs(inputs, det, compute_single_scenario_breakdown)?;
                let dr = det_breakdown.nsl;

                let mut baseline_reserves = Vec::with_capacity(matching.len());
                let mut matching_breakdowns = Vec::with_capacity(matching.len());
                for &name in &matching {
                    let scen = registry.get(name).ok_or_else(|| {
                        ActuarialError::FlexibleProduct(format!(
                            "Scenario '{}' was in matching_set_names('{}') but lookup failed",
                            name, baseline_set
                        ))
                    })?;
                    let mut bd = with_custom_scenario_bound_inputs(
                        inputs,
                        sert_base,
                        scen,
                        compute_single_scenario_breakdown,
                    )?;
                    baseline_reserves.push(bd.nsl);
                    bd.scenario_name = Some(name.to_string());
                    matching_breakdowns.push(bd);
                }

                let (ratio_result, outcome) =
                    evaluate_ratio_test(&baseline_reserves, dr, *threshold)?;

                match outcome {
                    ExclusionTestOutcome::Pass => {
                        let mut breakdown = det_breakdown;
                        breakdown.sr_status = Some(SrStatus::SkippedTestPassed {
                            threshold: *threshold,
                            ratio: ratio_result.ratio,
                            worst_scenario_reserve: ratio_result.worst_scenario_reserve,
                            dr: ratio_result.dr,
                        });
                        Ok(ExclusionGateResult::ShortCircuit(Box::new(breakdown)))
                    }
                    ExclusionTestOutcome::Fail => Ok(ExclusionGateResult::ProceedToSr {
                        sert_metadata: None,
                        reusable_breakdowns: can_reuse_for_sr.then_some(matching_breakdowns),
                    }),
                }
            }
        }
    }
}

fn pick_deterministic_scenario_for_skip<'a>(
    inputs: &DispatcherInputs<'a>,
) -> ActuarialResult<&'a actuarial_math::scenario::GeneratedScenario> {
    let set_name = inputs
        .recipe
        .requires_scenario_set_fanout()
        .ok_or_else(|| {
            ActuarialError::FlexibleProduct(
                "stochastic_exclusion = Always requires the recipe to declare a \
             scenario_set on a projection path (so the dispatcher knows \
             which deterministic scenario to evaluate). Production VM-20 \
             skip-recipes typically declare both the SR scenario_set and \
             Always-skip, with the registry's first matching scenario \
             treated as deterministic."
                    .into(),
            )
        })?;
    let registry = inputs.scenario_registry.ok_or_else(|| {
        ActuarialError::FlexibleProduct(
            "stochastic_exclusion = Always requires scenario_registry to be \
             supplied (the dispatcher needs the deterministic scenario \
             from the recipe's scenario_set)."
                .into(),
        )
    })?;
    let first_match = registry
        .matching_set_names(set_name)
        .into_iter()
        .next()
        .ok_or_else(|| {
            ActuarialError::FlexibleProduct(format!(
                "Always-skip requires a scenario from set '{}' but the \
                 registry has none matching that set.",
                set_name
            ))
        })?;
    registry.get(first_match).ok_or_else(|| {
        ActuarialError::FlexibleProduct(
            "Registry name lookup failed — registry consistency bug".into(),
        )
    })
}

fn with_scenario_bound_inputs<R>(
    inputs: &DispatcherInputs<'_>,
    scenario: &actuarial_math::scenario::GeneratedScenario,
    f: impl FnOnce(&DispatcherInputs<'_>) -> ActuarialResult<R>,
) -> ActuarialResult<R> {
    with_custom_scenario_bound_inputs(inputs, inputs.assumptions, scenario, f)
}

fn with_custom_scenario_bound_inputs<R>(
    inputs: &DispatcherInputs<'_>,
    base_assumptions: &FlexibleAssumptions<'_>,
    scenario: &actuarial_math::scenario::GeneratedScenario,
    f: impl FnOnce(&DispatcherInputs<'_>) -> ActuarialResult<R>,
) -> ActuarialResult<R> {
    let proxied = bind_scenario_to_assumptions(
        base_assumptions,
        scenario,
        Some(inputs.recipe),
        inputs.product,
        inputs.state.policy_month.max(1),
        inputs.horizon_months,
    )?;
    let npr_only = npr_only_solve(inputs.precomputed_solve);
    let scenario_inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: inputs.recipe,
        engine: inputs.engine,
        product: inputs.product,
        assumptions: &proxied,
        alt_min_assumptions: inputs.alt_min_assumptions,
        prescribed_assumptions: inputs.prescribed_assumptions,
        scenario_registry: inputs.scenario_registry,
        state: inputs.state,
        gross_annual_premium: inputs.gross_annual_premium,
        actual_premium_mode: inputs.actual_premium_mode,
        horizon_months: inputs.horizon_months,
        precomputed_solve: npr_only.as_ref(),
        policy_gmp: inputs.policy_gmp,
        face_amount_override: inputs.face_amount_override,
        named_assumptions: inputs.named_assumptions,
        bound_scenario: Some(scenario),
        group_exclusion: None,
        valuation_date: inputs.valuation_date,
    };
    f(&scenario_inputs)
}

/// **Phase 14** — Apply the recipe's `reported_reserve_rule` to the
/// primary computed breakdown.
///
/// `SingleComputed` (default): return the primary breakdown unchanged
/// — preserves Phase 0–13 behavior exactly.
///
/// `MaxOf { components }`: compute each component reserve and report
/// the maximum, with all per-component values stamped on the breakdown
/// for audit. Components are derived as follows:
///
/// - `Npr`: extract from `primary.floor_values` at the index of the
///   recipe's `NetPremiumReserve` floor. Errors if no such floor in
///   the stack.
/// - `Sr`: the primary breakdown's `nsl` when SR ran fully
///   (`sr_status = Computed`). Errors if SR was skipped or never
///   attempted (the recipe doesn't have an SR-shape).
/// - `Dr`: re-dispatch the recipe with `stochastic_exclusion = Always`
///   to short-circuit the SR fan-out. Returns the SET-skipped
///   breakdown's `nsl`, which is structurally identical to the
///   recipe's deterministic-equivalent reserve. Reuses the SET gate's
///   existing scenario-bound inputs path.
fn apply_reported_reserve_rule(
    inputs: &DispatcherInputs<'_>,
    primary: ReserveBreakdown,
) -> ActuarialResult<ReserveBreakdown> {
    use crate::reserve_recipe::{ReportedReserveRule, ReserveComponent};

    let components = match &inputs.recipe.reported_reserve_rule {
        ReportedReserveRule::SingleComputed => return Ok(primary),
        ReportedReserveRule::MaxOf { components } => components,
    };

    if components.is_empty() {
        return Err(ActuarialError::FlexibleProduct(
            "reported_reserve_rule.MaxOf requires at least one component; \
             the components list is empty."
                .into(),
        ));
    }

    let mut values: std::collections::BTreeMap<ReserveComponent, f64> =
        std::collections::BTreeMap::new();

    let mut max = f64::NEG_INFINITY;
    for &component in components {
        let v = match component {
            ReserveComponent::Npr => evaluate_npr_component(inputs, &primary)?,
            ReserveComponent::Sr => evaluate_sr_component(&primary)?,
            ReserveComponent::Dr => evaluate_dr_component(inputs)?,
        };
        if !v.is_finite() {
            return Err(ActuarialError::FlexibleProduct(format!(
                "reported_reserve_rule.MaxOf component {component:?} produced non-finite reserve ({v})"
            )));
        }
        if v > max {
            max = v;
        }
        values.insert(component, v);
    }

    let mut result = primary;
    result.reported_reserve_components = Some(values);
    result.reported_reserve = Some(max);
    Ok(result)
}

/// **Phase 14** — Extract the NPR floor value from the primary
/// breakdown. Looks up the index of the `NetPremiumReserve` floor in
/// the recipe's stack and returns `primary.floor_values[i]`.
fn evaluate_npr_component(
    inputs: &DispatcherInputs<'_>,
    primary: &ReserveBreakdown,
) -> ActuarialResult<f64> {
    use crate::reserve_recipe::FloorKind;
    let idx = inputs
        .recipe
        .floors
        .stack
        .iter()
        .position(|f| matches!(f, FloorKind::NetPremiumReserve { .. }))
        .ok_or_else(|| {
            ActuarialError::FlexibleProduct(
                "reported_reserve_rule.MaxOf references Npr but the recipe's \
                 floor stack does not contain a NetPremiumReserve floor. Add \
                 a NetPremiumReserve floor to the recipe's floors slot."
                    .into(),
            )
        })?;
    primary.floor_values.get(idx).copied().ok_or_else(|| {
        ActuarialError::FlexibleProduct(format!(
            "Internal: NPR floor at index {} but primary.floor_values has {} \
             entries — recipe/breakdown floor stack drift.",
            idx,
            primary.floor_values.len()
        ))
    })
}

/// **Phase 14** — Read the SR component value from the primary
/// breakdown's NSL when SR actually ran. Errors when the recipe didn't
/// dispatch SR (no `sr_status`) or skipped via SET (`Skipped*`).
fn evaluate_sr_component(primary: &ReserveBreakdown) -> ActuarialResult<f64> {
    use crate::breakdown::SrStatus;
    match &primary.sr_status {
        Some(SrStatus::Computed) => Ok(primary.nsl),
        Some(SrStatus::SkippedAlways { .. }) | Some(SrStatus::SkippedTestPassed { .. }) => {
            Err(ActuarialError::FlexibleProduct(
                "reported_reserve_rule.MaxOf references Sr but the recipe's \
                 SET gate skipped the SR fan-out (sr_status = Skipped). \
                 Either remove Sr from the components list or change the \
                 recipe's stochastic_exclusion to Never."
                    .into(),
            ))
        }
        None => Err(ActuarialError::FlexibleProduct(
            "reported_reserve_rule.MaxOf references Sr but the recipe did \
             not attempt SR (no aggregation = Cte / scenario_set declared). \
             Add scenario_set + Cte aggregation to the recipe, or remove Sr \
             from the components list."
                .into(),
        )),
    }
}

/// **Phase 14 (Phase 9.10+ leak-free)** — Compute the DR component by
/// re-dispatching the recipe with `stochastic_exclusion = Always`
/// (Demonstration / internal DR pass), which short-circuits the SR
/// fan-out and produces a deterministic-equivalent reserve via the
/// SET gate's existing scenario-bound path.
///
/// The modified recipe lives on the stack in this function for the
/// duration of the inner `compute_reserve_breakdown` call — pre-fix
/// this used `Box::leak` to satisfy the `'a` lifetime on
/// `DispatcherInputs.recipe`. The leak-free version owns the modified
/// recipe locally and threads `&dr_recipe` through. The forced
/// `reported_reserve_rule = SingleComputed` on the inner recipe
/// prevents infinite recursion.
fn evaluate_dr_component(inputs: &DispatcherInputs<'_>) -> ActuarialResult<f64> {
    use crate::reserve_recipe::{
        ExclusionMethod, ExclusionTest, ReportedReserveRule, SrDiscountRule,
        StochasticExclusionSpec,
    };

    let mut dr_recipe = inputs.recipe.clone();
    // Critical: prevent recursive Phase 14 evaluation in the inner call, and
    // ensure DR always discounts at the recipe's NAER / valuation premium rule
    // rather than `Vm20Treasury105` SR discounting.
    dr_recipe.reported_reserve_rule = ReportedReserveRule::SingleComputed;
    dr_recipe.sr_discount = SrDiscountRule::RecipeValuationPremium;

    let always_skip = StochasticExclusionSpec::Always {
        method: ExclusionMethod::Demonstration,
        attestation_ref: "phase14_internal_dr_pass".into(),
    };

    let bound_assumptions;
    let det_scenario_match = match (
        &inputs.recipe.stochastic_exclusion,
        inputs.scenario_registry,
    ) {
        (
            StochasticExclusionSpec::Test {
                test:
                    ExclusionTest::Ratio {
                        deterministic_scenario,
                        ..
                    },
            },
            Some(registry),
        ) => registry
            .get(deterministic_scenario)
            .map(|scenario| (deterministic_scenario.as_str(), scenario)),
        _ => None,
    };
    let (dr_assumptions, dr_bound_scenario) =
        if let Some((deterministic_scenario, scenario)) = det_scenario_match {
            bind_dr_to_single_scenario(&mut dr_recipe.projections, deterministic_scenario);
            dr_recipe.stochastic_exclusion = StochasticExclusionSpec::Never;
            bound_assumptions = bind_scenario_to_assumptions(
                inputs.assumptions,
                scenario,
                Some(&dr_recipe),
                inputs.product,
                inputs.state.policy_month.max(1),
                inputs.horizon_months,
            )?;
            (&bound_assumptions, Some(scenario))
        } else {
            dr_recipe.stochastic_exclusion = always_skip;
            (inputs.assumptions, inputs.bound_scenario)
        };

    let npr_only = npr_only_solve(inputs.precomputed_solve);
    let dr_inputs = DispatcherInputs {
        emit_carry_path: false,
        carry_fund: None,
        recipe: &dr_recipe,
        engine: inputs.engine,
        product: inputs.product,
        assumptions: dr_assumptions,
        alt_min_assumptions: inputs.alt_min_assumptions,
        prescribed_assumptions: inputs.prescribed_assumptions,
        scenario_registry: inputs.scenario_registry,
        state: inputs.state,
        gross_annual_premium: inputs.gross_annual_premium,
        actual_premium_mode: inputs.actual_premium_mode,
        horizon_months: inputs.horizon_months,
        precomputed_solve: npr_only.as_ref(),
        policy_gmp: inputs.policy_gmp,
        face_amount_override: inputs.face_amount_override,
        named_assumptions: inputs.named_assumptions,
        bound_scenario: dr_bound_scenario,
        group_exclusion: None,
        valuation_date: inputs.valuation_date,
    };
    let breakdown = compute_reserve_breakdown(&dr_inputs)?;
    Ok(breakdown.nsl)
}

/// Rewrite a DR recipe's projection paths to bind a single named scenario:
/// each `Named` path drops its `scenario_set` fan-out and binds `scenario` via
/// `scenario_id` instead (PR-3b). `Reprojected` has no path to rewrite — the
/// caller's scenario-proxy binding covers it.
fn bind_dr_to_single_scenario(
    projections: &mut crate::reserve_recipe::ProjectionsSpec,
    scenario: &str,
) {
    use crate::reserve_recipe::ProjectionsSpec;
    if let ProjectionsSpec::Named { paths } = projections {
        for path in paths.iter_mut() {
            path.scenario_set = None;
            path.scenario_id = Some(scenario.to_string());
        }
    }
}

/// **Phase 10** — Pick the projection path the CashFlowMethod
/// dispatcher uses for cash-flow accumulation. For a `Reprojected` slot
/// (degenerate single-path) the implicit name is `"reprojected"`; for a
/// `Named` slot, prefer a path explicitly named `"reprojected"`,
/// falling back to the first path in the list.
fn pick_cash_flow_path(spec: &crate::reserve_recipe::ProjectionsSpec) -> String {
    use crate::reserve_recipe::ProjectionsSpec;
    match spec {
        ProjectionsSpec::Reprojected => "reprojected".to_string(),
        ProjectionsSpec::Named { paths } => paths
            .iter()
            .find(|p| p.name == "reprojected")
            .map(|p| p.name.clone())
            .or_else(|| paths.first().map(|p| p.name.clone()))
            .unwrap_or_else(|| "reprojected".to_string()),
    }
}

/// **Phase 10** — Compute the prospective reserve for the
/// CashFlowMethod variant by walking the projection path and
/// accumulating PV(future death claims) − PV(future modeled gross
/// premium), discounted at the supplied annual rate.
///
/// The projection path's `MonthlyPeriod` already carries the modeled
/// `death_claims` (DB × q × inforce) and `premium` (gross modeled
/// premium for the month). Phase 10 discounts both at the basis-level
/// `discount_rate`; Phase 11+ will swap in NAER discounting per VM-20
/// §7 once the recipe carries `NaerConfig` and the dispatcher binds
/// scenarios into projections.
///
/// `entries_before_valuation` is the number of PATH ENTRIES that
/// precede the valuation date — `valuation_month_index` for an
/// AtIssue-anchored path, 0 for an AtValuation-anchored path (whose
/// first entry is already the first future month). Entries before the
/// valuation month are excluded (historical, already realized); flows
/// from the valuation month onward are accumulated and discounted to
/// the valuation date (the first future month's flow at discount
/// factor 1 — the walk's EOM-flow convention).
#[cfg(test)]
fn compute_cash_flow_prospective(
    path: &[crate::output::MonthlyPeriod],
    entries_before_valuation: usize,
    discount_source: &DiscountSource,
    duration_out: Option<&mut Option<f64>>,
    net_cash_flows_out: Option<&mut Vec<f64>>,
    expense_attribution_out: Option<&mut std::collections::BTreeMap<String, f64>>,
) -> f64 {
    compute_cash_flow_prospective_with_benefits(
        path,
        entries_before_valuation,
        discount_source,
        duration_out,
        net_cash_flows_out,
        expense_attribution_out,
        None,
    )
}

/// Precompute `compute_cash_flow_prospective(path, before + k, ds, ...)` for
/// `k = 1..=CARRY_PATH_MONTHS` without repeating 12 full-horizon walks.
///
/// For `DiscountSource::Flat(r)` a single backward Horner sweep computes all 12
/// months in O(T) with zero `powi` calls. For `Curve` and `ForwardSeries`, the
/// offset-indexed discount factors and per-month net cash flows are extracted
/// once so curve interpolation is never repeated across the 12 shifts.
fn precompute_carry_cash_flow_prospective(
    path: &[crate::output::MonthlyPeriod],
    before: usize,
    discount_source: &DiscountSource,
) -> [Option<f64>; crate::inner_loop::CARRY_PATH_MONTHS] {
    use crate::inner_loop::CARRY_PATH_MONTHS;

    let mut out = [None; CARRY_PATH_MONTHS];
    let start = before + 1;
    if start >= path.len() {
        return out;
    }
    let max_k = CARRY_PATH_MONTHS.min(path.len() - start);

    match discount_source {
        DiscountSource::Flat(r) => {
            let monthly = 1.0 / actuarial_math::common::det_math::pow(1.0 + r, 1.0 / 12.0);
            let mut pv_ben = 0.0;
            let mut pv_exp = 0.0;
            let mut pv_prem = 0.0;
            for i in (start..path.len()).rev() {
                let p = &path[i];
                let ben = p.death_claims + p.surrender_benefits + p.maturity_benefit;
                let exp = p.maintenance_expense + p.acquisition_expense;
                pv_ben = ben + monthly * pv_ben;
                pv_exp = exp + monthly * pv_exp;
                pv_prem = p.premium + monthly * pv_prem;
                let k = i - before;
                if k <= max_k {
                    out[k - 1] = Some(pv_ben + pv_exp - pv_prem);
                }
            }
        }
        DiscountSource::Curve(_) | DiscountSource::ForwardSeries { .. } => {
            let tail_len = path.len() - start;
            let mut net_cfs = Vec::with_capacity(tail_len);
            for p in &path[start..] {
                let ben = p.death_claims + p.surrender_benefits + p.maturity_benefit;
                let exp = p.maintenance_expense + p.acquisition_expense;
                net_cfs.push(ben + exp - p.premium);
            }
            let factors: Vec<f64> = (0..tail_len)
                .map(|off| discount_source.discount_factor_at_offset(off))
                .collect();
            for (idx, slot) in out.iter_mut().take(max_k).enumerate() {
                let pv: f64 = net_cfs[idx..]
                    .iter()
                    .zip(factors.iter())
                    .map(|(&cf, &v)| cf * v)
                    .sum();
                *slot = Some(pv);
            }
        }
    }
    out
}

fn compute_cash_flow_prospective_with_benefits(
    path: &[crate::output::MonthlyPeriod],
    entries_before_valuation: usize,
    discount_source: &DiscountSource,
    duration_out: Option<&mut Option<f64>>,
    net_cash_flows_out: Option<&mut Vec<f64>>,
    expense_attribution_out: Option<&mut std::collections::BTreeMap<String, f64>>,
    pv_benefits_out: Option<&mut f64>,
) -> f64 {
    let mut net_cash_flows_out = net_cash_flows_out;
    let mut expense_attribution_out = expense_attribution_out;
    let mut pv_benefits = 0.0;
    let mut pv_premiums = 0.0;
    let mut pv_expenses = 0.0;
    // Time-weighted PV of net liability cash flows, accumulated only when a
    // duration slot is supplied (gated; no cost on the default path).
    let mut time_weighted = 0.0;
    let accumulate_duration = duration_out.is_some();
    // Hoist the flat monthly factor out of the loop and advance iteratively
    // (`flat_v *= monthly`) instead of calling `powi(offset)` on every month.
    let flat_monthly = match discount_source {
        DiscountSource::Flat(r) => {
            Some(1.0 / actuarial_math::common::det_math::pow(1.0 + r, 1.0 / 12.0))
        }
        DiscountSource::Curve(_) | DiscountSource::ForwardSeries { .. } => None,
    };
    let mut flat_v = 1.0_f64;
    for (i, period) in path.iter().enumerate().skip(entries_before_valuation) {
        // Months from valuation date.
        let offset = i - entries_before_valuation;
        let v = match flat_monthly {
            Some(monthly) => {
                let cur = flat_v;
                flat_v *= monthly;
                cur
            }
            None => discount_source.discount_factor_at_offset(offset),
        };
        // Every dollar paid out: death claims, surrender benefits and the
        // maturity endowment (booked on the path's final period when the
        // projection reaches `maturity_age`). The cash-flow method values the
        // full liability stream — only the formulaic net-premium methods
        // exclude surrenders (and they do not come through here).
        let benefits = period.death_claims + period.surrender_benefits + period.maturity_benefit;
        let benefit_pv = benefits * v;
        let premium_pv = period.premium * v;
        pv_benefits += benefit_pv;
        pv_premiums += premium_pv;
        if accumulate_duration {
            // Net liability CF this month = benefits − premiums (+ expenses
            // below), time-weighted by years from the valuation date.
            time_weighted += (offset as f64 / 12.0) * (benefit_pv - premium_pv);
        }

        // VM-20 §9.E projected company expense, read off the period rather
        // than recomputed here (`spec/reserve-expenses` D-3). The cycle booked
        // it on beginning-of-month drivers from the bundle's own rows, with
        // the bundle's own inflation; this walk only discounts it.
        //
        // Both halves, per DEC-201: §9.E.1.m requires acquisition expense
        // associated with in-force business, and a valuation-anchored path
        // fires no `AtIssue` row anyway, so the sum is the honest statement of
        // what the projection produced. Formula reserves are unaffected
        // because they never read these fields — the commutation and the
        // solve take mortality, discount, premium and benefits only.
        //
        // Zero on a bundle with no `[expenses]` section, because the cycle
        // books nothing there, which is what keeps such a basis unmoved.
        let month_expenses = period.maintenance_expense + period.acquisition_expense;
        if month_expenses != 0.0 {
            let exp_pv = month_expenses * v;
            pv_expenses += exp_pv;
            if accumulate_duration {
                time_weighted += (offset as f64 / 12.0) * exp_pv;
            }
            // The decomposition, on the same walk and the same `v`, so the
            // entries sum to `pv_expenses` rather than approximating it.
            // A path with no named detail contributes nothing and the map
            // stays empty — which is how a row-authored bundle reads today.
            if let Some(out) = expense_attribution_out.as_deref_mut() {
                for (name, amount) in &period.expenses_by_category {
                    if let Some(slot) = out.get_mut(name.as_ref()) {
                        *slot += amount * v;
                    } else {
                        out.insert(name.as_ref().to_owned(), amount * v);
                    }
                }
            }
        }
        if let Some(out) = net_cash_flows_out.as_deref_mut() {
            out.push(period.premium - benefits - month_expenses);
        }
    }
    let prospective = pv_benefits + pv_expenses - pv_premiums;
    if let Some(slot) = pv_benefits_out {
        *slot = pv_benefits;
    }
    if let Some(slot) = duration_out {
        // Macaulay duration = Σ t·CF·vᵗ / Σ CF·vᵗ (years). Guarded on a
        // MATERIALLY positive PV, scaled to the gross flow magnitude: on
        // well-priced business PVFB ≈ PVFP, so `prospective` can be positive
        // purely by f64 rounding noise (≲1e-9 relative), and dividing
        // `time_weighted` by that noise yields a garbage duration that would
        // feed the R6 duration-targeting tilt. 1e-6 × pv_benefits leaves three
        // orders of margin above the noise floor while still computing a
        // duration for any economically real reserve (≥ $0.10 per $100K of
        // PV). A net-asset (profitable) projection likewise has no
        // well-defined liability duration ⇒ `None` ⇒ no duration tilt.
        // See spec/numerical-hardening/ REQ-201.
        const DURATION_MATERIALITY_REL: f64 = 1e-6;
        *slot = (prospective > DURATION_MATERIALITY_REL * pv_benefits)
            .then_some(time_weighted / prospective);
    }
    prospective
}

/// Identity recipe evaluation: run the reprojected inner-loop cash-flow walk
/// with the recipe's `reserve_formula` and wrap the result in an identity
/// breakdown (preserving `carry_path`, `net_cash_flows`, `liability_duration`,
/// and `face_amount_override`).
fn identity_breakdown(inputs: &DispatcherInputs<'_>) -> ActuarialResult<ReserveBreakdown> {
    use crate::inner_loop::InnerLoopAccumulator;
    use crate::product_config::{CompanyExpense, PremiumTreatment};
    use crate::reserve_recipe::ValuationPremiumSpec;

    // Translate the identity valuation_premium variant into the
    // PremiumTreatment + premium_per_payment pair.
    // premium-mode knob: identity path pays on the recipe-resolved schedule.
    let reserve_mode = inputs
        .recipe
        .premium_mode
        .resolve_mode(inputs.actual_premium_mode);
    let (outer_premium_per_payment, outer_payment_interval) =
        actuarial_math::policy_month::conventions::modal_schedule(
            inputs.gross_annual_premium,
            reserve_mode,
        );

    let (premium_per_payment, _treatment) = match &inputs.recipe.valuation_premium {
        ValuationPremiumSpec::Continue => (None, PremiumTreatment::Continue),
        ValuationPremiumSpec::PaidUp => (Some(0.0), PremiumTreatment::PaidUp),
        ValuationPremiumSpec::Override { amount } => (Some(*amount), PremiumTreatment::Override),
        ValuationPremiumSpec::TwoTierAlphaBeta { .. }
        | ValuationPremiumSpec::Segmented { .. }
        | ValuationPremiumSpec::CashFlowMethod { .. } => {
            unreachable!("identity_breakdown called with non-identity valuation_premium")
        }
    };

    let floor_at_zero = inputs
        .recipe
        .floors
        .stack
        .iter()
        .any(|f| matches!(f, crate::reserve_recipe::FloorKind::Zero));
    let formula = inputs.recipe.reserve_formula;

    // Borrow `inputs.assumptions` directly and pass a statically dispatched
    // closure — avoids cloning `FlexibleAssumptions`, allocating a dummy
    // `basis_name`, and boxing an `Arc` closure on every identity firing.
    let (result, _) = inputs.engine.inner_loop_run_with_fn(
        inputs.state,
        inputs.product,
        inputs.assumptions,
        None,
        premium_per_payment,
        floor_at_zero,
        &|acc: &InnerLoopAccumulator| formula.evaluate(acc, CompanyExpense::Include),
        outer_premium_per_payment,
        outer_payment_interval,
        inputs.face_amount_override,
        None,
        inputs.assumptions.audit,
        inputs.carry_fund,
        inputs.emit_carry_path,
    )?;

    let prospective = formula.evaluate(&result.accumulator, CompanyExpense::Include);
    let floored = if floor_at_zero {
        result.reserve.max(0.0)
    } else {
        result.reserve
    };

    let mut bd = ReserveBreakdown::identity(prospective, floored);
    bd.pv_benefits = Some(result.accumulator.pv_benefits);
    bd.liability_duration = result.liability_duration;
    bd.net_cash_flows = result.net_cash_flows;
    bd.carry_path = result.carry_path;
    Ok(bd)
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
