//! Inner loop reserve computation types.

use serde::{Deserialize, Serialize};
use std::sync::Arc;

use super::engine_assumptions::FlexibleAssumptions;
use super::output::MonthlyPeriod;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlexibleProductConfig {
    /// Maximum projection months
    pub max_projection_months: u32,
    /// Minimum account value before lapse
    pub min_account_value: f64,
    /// Whether to track detailed cash flows
    pub track_cash_flows: bool,
}

impl Default for FlexibleProductConfig {
    fn default() -> Self {
        Self {
            max_projection_months: 1200, // 100 years
            min_account_value: 0.01,
            track_cash_flows: true,
        }
    }
}

// ============================================================================
// Inner Loop Types
// ============================================================================

/// How often inner loop valuations run during an outer loop projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InnerLoopFrequency {
    /// Run inner loop every month.
    Monthly,
    /// Run inner loop at each policy anniversary (every 12 months).
    Annual,
    /// Run inner loop every N months.
    EveryN(u32),
    /// Run inner loop only at specific months (e.g., quarterly valuation dates).
    /// Useful for stochastic inner loops where generating scenarios at every
    /// month is too expensive (10K AG-43 scenarios × 360 months = 3.6M runs).
    Schedule(Vec<u32>),
    /// Every ALM month through `monthly_until`, then on each policy's own
    /// anniversary (`spec/reserve-carry-path` FR-1). The anniversary is on the
    /// policy's grid, not the ALM month, so an in-force block's firings
    /// spread across the calendar. Callers that only know the ALM month
    /// (`should_fire`) get the window then ALM-annual as the fallback.
    WindowThenAnniversary { monthly_until: u32 },
}

impl InnerLoopFrequency {
    /// Whether the inner loop should fire at this ALM month.
    ///
    /// Every variant except [`WindowThenAnniversary`](Self::WindowThenAnniversary)
    /// is fully decided here; that one needs the policy month too, see
    /// [`should_fire_for`](Self::should_fire_for). The parameter is the ALM
    /// month everywhere the orchestrator calls this (it was named
    /// `policy_month` when new business was the only case and the two agreed).
    pub fn should_fire(&self, alm_month: u32) -> bool {
        match self {
            InnerLoopFrequency::Monthly => true,
            InnerLoopFrequency::Annual => alm_month.is_multiple_of(12),
            InnerLoopFrequency::EveryN(n) => *n > 0 && alm_month.is_multiple_of(*n),
            InnerLoopFrequency::Schedule(months) => months.contains(&alm_month),
            InnerLoopFrequency::WindowThenAnniversary { monthly_until } => {
                alm_month <= *monthly_until || alm_month.is_multiple_of(12)
            }
        }
    }

    /// Whether the inner loop should fire for one policy at this ALM month.
    ///
    /// `policy_month` is the policy's 1-based current month on its own grid
    /// (`PolicyState::policy_month`), so its completed duration is
    /// `policy_month - 1`; an anniversary is a completed duration that is a
    /// multiple of twelve. Month 0 (the inception) always fires. Every variant
    /// other than `WindowThenAnniversary` ignores `policy_month`, so existing
    /// runs are unchanged.
    pub fn should_fire_for(&self, alm_month: u32, policy_month: u32) -> bool {
        match self {
            InnerLoopFrequency::WindowThenAnniversary { monthly_until } => {
                alm_month == 0
                    || alm_month <= *monthly_until
                    || policy_month.saturating_sub(1).is_multiple_of(12)
            }
            other => other.should_fire(alm_month),
        }
    }

    /// Create a quarterly schedule for the given projection horizon.
    pub fn quarterly(projection_months: u32) -> Self {
        InnerLoopFrequency::Schedule((0..=projection_months).filter(|m| m % 3 == 0).collect())
    }

    /// Create an annual schedule for the given projection horizon.
    pub fn annual_schedule(projection_months: u32) -> Self {
        InnerLoopFrequency::Schedule((0..=projection_months).filter(|m| m % 12 == 0).collect())
    }
}

/// Lightweight accumulator for inner loop projections.
///
/// Collects present-value sums without allocating per-period storage.
/// All PV calculations use the discount rate from the inner loop assumptions.
#[derive(Debug, Clone, Default)]
pub struct InnerLoopAccumulator {
    /// PV of death claims (mortality × death benefit, discounted)
    pub pv_benefits: f64,
    /// PV of premiums received (discounted)
    pub pv_premiums: f64,
    /// PV of COI + expense charges (discounted)
    pub pv_charges: f64,
    /// PV of the company expense the path booked (maintenance + acquisition,
    /// discounted). Zero when the basis carries no expense rows or excludes
    /// them; a benefit formula adds it when the basis includes it (#231).
    pub pv_expenses: f64,
    /// Account value at the end of the inner loop
    pub final_account_value: f64,
    /// Surrender value at the end of the inner loop
    pub final_surrender_value: f64,
    /// Number of months actually projected
    pub months_projected: u32,
}

/// Result from a single inner loop valuation.
#[derive(Debug, Clone)]
pub struct InnerLoopResult {
    /// The valuation basis name (e.g., "statutory", "tax")
    pub basis_name: String,
    /// The reserve scalar computed by the reserve function
    pub reserve: f64,
    /// The underlying accumulator for inspection
    pub accumulator: InnerLoopAccumulator,
    /// Full monthly periods from the inner loop projection (audit policies only).
    /// Empty for non-audit policies to avoid allocation overhead.
    pub audit_periods: Vec<MonthlyPeriod>,
    /// **Slice 5b** — Recipe-driven reserve breakdown for comparison-value
    /// persistence in `policy_reserve_breakdown`. Populated only when the
    /// inner loop took the recipe-dispatch path (non-identity recipe); `None`
    /// for the legacy PV-accumulating path. Captured for audit policies only
    /// to avoid per-policy allocation overhead on production runs.
    pub breakdown: Option<crate::breakdown::ReserveBreakdown>,
    /// **reinvest-dynamic-strategy R6 (REQ-520)** — per-policy Macaulay
    /// liability duration (years) from the cash-flow-method dispatch.
    /// Populated only for the best-estimate basis when the run carries
    /// `dynamic.duration_targeting`; `None` for every other basis and the
    /// legacy/identity paths. PV-weighted into the block liability duration
    /// at the ALM firing seam.
    pub liability_duration: Option<f64>,
    /// **recipe-path-gpvad PR-1 (REQ-101/105)** — the projection's monthly
    /// net cash flow from the valuation month, signed, inflow-positive
    /// (`premium − benefits − projected expenses`), month `0` the first
    /// projected month. `Some` only when the basis assumptions set
    /// `emit_net_cash_flows`, on both routings (recipe dispatch and PV
    /// closure). The block-level GPVAD reserve folds these (PR-2).
    pub net_cash_flows: Option<Vec<f64>>,
    /// **reserve-carry-path PR-2 (FR-2)** — the next twelve months of
    /// per-unit reserve on this basis, from a backward pass over this
    /// firing's own projection. `Some` only when the basis assumptions set
    /// `emit_carry_path`; `None` on the recipe-dispatch routing until PR-2b
    /// covers its slots (the orchestrator then carries flat, FR-7).
    pub carry_path: Option<CarryPath>,
}

// ============================================================================
// Carry path (spec/reserve-carry-path FR-2)
// ============================================================================

/// Months of per-unit reserve a firing hands the march to carry through the
/// months until the next firing.
pub const CARRY_PATH_MONTHS: usize = 12;

/// How a carry path was produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CarryKind {
    /// The backward pass over the firing's own projection (FR-2).
    Path,
    /// The fired per-unit value carried unchanged: the recipe has a slot the
    /// backward pass cannot re-evaluate from the projected stream (FR-7).
    Flat,
}

/// Per-unit reserve on the valuation basis at each of the next
/// `CARRY_PATH_MONTHS` months after a firing, per policy in force at that
/// month. The march multiplies `at(k)` by the policy's actual in force.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CarryPath {
    /// `r[k - 1]` is the per-unit reserve `k` months after the firing.
    pub r: [f64; CARRY_PATH_MONTHS],
    /// Valid entries; shorter than `CARRY_PATH_MONTHS` when the valuation
    /// projection reaches the policy's terminal inside the window.
    pub len: u8,
    pub kind: CarryKind,
}

impl CarryPath {
    /// A path that carries the fired per-unit value unchanged.
    pub fn flat(r_fired: f64) -> Self {
        Self {
            r: [r_fired; CARRY_PATH_MONTHS],
            len: CARRY_PATH_MONTHS as u8,
            kind: CarryKind::Flat,
        }
    }

    /// Per-unit reserve `k` months after the firing, `1 ≤ k ≤ len`.
    pub fn at(&self, k: u32) -> Option<f64> {
        (k >= 1 && k as usize <= self.len as usize).then(|| self.r[k as usize - 1])
    }

    /// The last value the path holds, if any.
    pub fn last(&self) -> Option<f64> {
        (self.len > 0).then(|| self.r[self.len as usize - 1])
    }
}

/// The per-month stream a firing's projection captures so the path can be
/// built after the loop. Index `m` is the projection's month offset: the
/// cycle from `t_f + m` to `t_f + m + 1`, flows in force-weighted with the
/// projection's own (valuation-basis) decrements, in force starting at 1.
#[derive(Debug, Default, Clone)]
pub struct CarryStream {
    /// Death + surrender + maturity paid in the month.
    pub benefits: Vec<f64>,
    /// Premium paid in the month.
    pub premiums: Vec<f64>,
    /// COI + expense charges in the month.
    pub charges: Vec<f64>,
    /// Company expense booked in the month (maintenance + acquisition).
    pub expenses: Vec<f64>,
    /// Projected in force at the END of the month (after decrements).
    pub inforce_end: Vec<f64>,
}

impl CarryStream {
    pub fn with_capacity(n: usize) -> Self {
        Self {
            benefits: Vec::with_capacity(n),
            premiums: Vec::with_capacity(n),
            charges: Vec::with_capacity(n),
            expenses: Vec::with_capacity(n),
            inforce_end: Vec::with_capacity(n),
        }
    }

    pub fn push(
        &mut self,
        benefits: f64,
        premium: f64,
        charges: f64,
        expenses: f64,
        inforce_end: f64,
    ) {
        self.benefits.push(benefits);
        self.premiums.push(premium);
        self.charges.push(charges);
        self.expenses.push(expenses);
        self.inforce_end.push(inforce_end);
    }

    /// The backward pass (FR-2). For each `k` in `1..=CARRY_PATH_MONTHS`
    /// the reserve a fresh firing at `t_f + k` would strike on the same
    /// basis: the stream's flows from offset `k` onward, discounted by
    /// `df(m - k)` — `df(n)` is the basis's discount factor for a flow `n`
    /// months after a valuation point, `df(0) = 1` — divided by the
    /// projected in force at the START of offset `k`, so the value is per
    /// policy in force at `t_f + k`. `terminal` is the projection's final
    /// `(account_value, surrender_value)`, the same for every `k`. The path
    /// stops before any `k` at which the projection has ended or the
    /// projected in force is zero.
    pub fn per_unit_path(
        &self,
        df: impl Fn(u32) -> f64,
        terminal: (f64, f64),
        reserve_fn: impl Fn(&InnerLoopAccumulator) -> f64,
        floor_at_zero: bool,
    ) -> CarryPath {
        let n = self.benefits.len();
        let mut r = [0.0; CARRY_PATH_MONTHS];
        let mut len = 0u8;
        if n <= 1 {
            return CarryPath {
                r,
                len,
                kind: CarryKind::Path,
            };
        }
        // Precompute `df(0..n-1)` once so the 12-month carry window does not
        // evaluate `df` (e.g. `powi` or `SpotCurve::discount_factor`) 12× per
        // future month (0-ULP identical to per-offset `df((m - k) as u32)`).
        let dfs: Vec<f64> = (0..n.saturating_sub(1)).map(|d| df(d as u32)).collect();
        for k in 1..=CARRY_PATH_MONTHS {
            if k >= n {
                break;
            }
            let inforce_start = self.inforce_end[k - 1];
            if inforce_start <= 1e-12 {
                break;
            }
            let mut acc = InnerLoopAccumulator {
                final_account_value: terminal.0,
                final_surrender_value: terminal.1,
                months_projected: (n - k) as u32,
                ..Default::default()
            };
            for m in k..n {
                let v = dfs[m - k];
                acc.pv_benefits += self.benefits[m] * v;
                acc.pv_premiums += self.premiums[m] * v;
                acc.pv_charges += self.charges[m] * v;
                acc.pv_expenses += self.expenses[m] * v;
            }
            acc.pv_benefits /= inforce_start;
            acc.pv_premiums /= inforce_start;
            acc.pv_charges /= inforce_start;
            acc.pv_expenses /= inforce_start;
            let raw = reserve_fn(&acc);
            r[k - 1] = if floor_at_zero { raw.max(0.0) } else { raw };
            len = k as u8;
        }
        CarryPath {
            r,
            len,
            kind: CarryKind::Path,
        }
    }
}

/// The policy's fund for the carry window, walked by the caller on the
/// current (outer-loop) basis: the months from the valuation date and the
/// state the walk ends in (`spec/reserve-carry-path`, current-basis fund).
pub struct CarryFund<'a> {
    /// One period per walked month, flows in-force-weighted from 1 at the
    /// valuation date, as `project_reprojected_path` produces them.
    pub periods: &'a [MonthlyPeriod],
    /// The policy state after the last walked month — the expected state at
    /// the next anchor.
    pub state_at_end: &'a super::state::PolicyState,
}

impl CarryFund<'_> {
    /// The roll-to-anchor path for a PV basis (legacy routing). The reserve
    /// `k` months after the firing is the basis formula on the expected
    /// flows from `k` to the anchor, plus the anchor's own valuation
    /// accumulator (struck from the expected state, per unit in force
    /// there) discounted back and weighted by the survivors, all per policy
    /// in force at `k`. At the anchor month itself the path is exactly the
    /// anchor firing. `df(n)` is the basis's discount factor `n` months out.
    pub fn per_unit_path_to_anchor(
        &self,
        anchor: &InnerLoopAccumulator,
        df: impl Fn(u32) -> f64,
        reserve_fn: impl Fn(&InnerLoopAccumulator) -> f64,
        floor_at_zero: bool,
    ) -> CarryPath {
        let n = self.periods.len();
        let survivors = self.periods.last().map_or(0.0, |p| p.eom_inforce);
        let mut r = [0.0; CARRY_PATH_MONTHS];
        let mut len = 0u8;
        for k in 1..=CARRY_PATH_MONTHS.min(n) {
            let inforce_start = self.periods[k - 1].eom_inforce;
            if inforce_start <= 1e-12 {
                break;
            }
            let mut acc = InnerLoopAccumulator {
                final_account_value: anchor.final_account_value,
                final_surrender_value: anchor.final_surrender_value,
                months_projected: anchor.months_projected + (n - k) as u32,
                ..Default::default()
            };
            for (offset, per) in self.periods[k..n].iter().enumerate() {
                let v = df(offset as u32);
                acc.pv_benefits +=
                    (per.death_claims + per.surrender_benefits + per.maturity_benefit) * v;
                acc.pv_premiums += per.premium * v;
                // Charges as revenue: collected, not assessed (uncollectable).
                acc.pv_charges += (per.coi_charge - per.coi_charge_shortfall + per.expense_charges
                    - per.expense_charges_shortfall
                    + per.uncollectable_charges_collected)
                    * v;
                acc.pv_expenses += (per.maintenance_expense + per.acquisition_expense) * v;
            }
            let at_anchor = df((n - k) as u32) * survivors;
            acc.pv_benefits += anchor.pv_benefits * at_anchor;
            acc.pv_premiums += anchor.pv_premiums * at_anchor;
            acc.pv_charges += anchor.pv_charges * at_anchor;
            acc.pv_expenses += anchor.pv_expenses * at_anchor;
            acc.pv_benefits /= inforce_start;
            acc.pv_premiums /= inforce_start;
            acc.pv_charges /= inforce_start;
            acc.pv_expenses /= inforce_start;
            let raw = reserve_fn(&acc);
            r[k - 1] = if floor_at_zero { raw.max(0.0) } else { raw };
            len = k as u8;
        }
        CarryPath {
            r,
            len,
            kind: CarryKind::Path,
        }
    }
}

/// Adjust a reserve from a month boundary to an arbitrary valuation date
/// using simple interest.
///
/// The inner loop computes reserves at whole policy-month boundaries. When
/// the valuation date falls between boundaries, snap to the nearest month
/// and adjust:
///
/// - **Snapped forward** (`fractional_months > 0`): the reserve is at a point
///   *after* the valuation date. Discount back: `reserve / (1 + r × t)`.
/// - **Snapped backward** (`fractional_months < 0`): the reserve is at a point
///   *before* the valuation date. Accumulate forward: `reserve × (1 + r × |t|)`.
///
/// `monthly_rate` is the simple interest rate per month (typically the inner
/// loop's discount rate converted to monthly). `fractional_months` is the
/// signed distance from the snap point to the valuation date — positive means
/// the snap point is ahead of (after) the valuation date.
///
/// The orchestration layer computes `fractional_months` from issue date and
/// valuation date calendar arithmetic. The engine provides this function
/// but has no knowledge of calendar dates.
pub fn adjust_reserve_to_valuation_date(
    reserve: f64,
    monthly_rate: f64,
    fractional_months: f64,
) -> f64 {
    if fractional_months > 0.0 {
        // Snapped forward: discount back to valuation date
        reserve / (1.0 + monthly_rate * fractional_months)
    } else if fractional_months < 0.0 {
        // Snapped backward: accumulate forward to valuation date
        reserve * (1.0 + monthly_rate * fractional_months.abs())
    } else {
        reserve
    }
}

/// Defines a single inner loop valuation basis.
///
/// Pairs a name with the assumptions to use and a function that computes
/// a reserve scalar from the accumulator. This lets each valuation basis
/// define its own formula (CRVM, best estimate, no-lapse guarantee, etc.)
/// without the engine knowing the details.
pub struct InnerLoopValuation<'a> {
    /// Basis name (e.g., "statutory", "tax", "best_estimate")
    pub basis_name: String,
    /// Assumptions for this inner loop (different mortality, lapse, rates, etc.)
    pub assumptions: FlexibleAssumptions<'a>,
    /// How to compute the reserve scalar from the accumulator. Shared
    /// (`Arc`) so a per-firing clone of the valuation — audit flagging, a
    /// per-step discount curve, a credited-rate series — runs the inner loop
    /// with the real formula; the carry path is built from it inside the
    /// loop, and a placeholder here carried a zero path
    /// (`spec/reserve-carry-path` follow-up, 2026-09-16).
    pub reserve_fn: Arc<dyn Fn(&InnerLoopAccumulator) -> f64 + Send + Sync>,
    /// Override premium per payment. `Some(0.0)` = no future premiums (paid-up).
    /// `None` = use the outer loop's premium schedule.
    pub premium_per_payment: Option<f64>,
    /// Whether to floor the reserve at zero.
    ///
    /// `true` (default): `reserve = max(reserve_fn(acc), 0.0)`.
    /// Statutory reserves typically cannot be negative on the balance sheet.
    ///
    /// `false`: the raw value from `reserve_fn` is kept, including negative.
    /// Useful for GAAP, fair value, or analysis where negative reserves
    /// (expected future profitability) are meaningful.
    pub floor_at_zero: bool,
    /// **Phase 9.5** — Optional recipe-driven reserve dispatch.
    ///
    /// When `Some(recipe)` and the recipe is *not* a Phase 0 identity
    /// (`is_phase0_identity() == false`), the engine routes per-month
    /// reserve evaluation through `compute_reserve_breakdown` instead
    /// of the legacy `project_inner_loop` path, surfacing the recipe's
    /// reported reserve (NSL or `reported_reserve` when MaxOf is in
    /// play) as the per-basis result.
    ///
    /// When `None` or the recipe is identity-shaped, the engine takes
    /// the legacy `project_inner_loop` fast path — preserves bit-
    /// identity for every Phase 0–8 product run.
    ///
    /// Recipes that need `prescribed_assumptions` (NPR floor) or a
    /// `scenario_registry` (SR fan-out) will error clearly at dispatch
    /// time until those are threaded through the engine in a follow-up
    /// phase. The Phase 9.5 first slice supports identity-bypass for
    /// all legacy recipes plus deterministic non-identity recipes
    /// (UL-CRVM Alpha/Beta, AG38 §7) that don't need the extra context.
    pub recipe: Option<crate::reserve_recipe::ReserveRecipe>,
    /// **Phase 9.6** — Optional prescribed-basis assumptions threaded
    /// through to the dispatcher's `DispatcherInputs.prescribed_assumptions`.
    ///
    /// Required when the recipe's floor stack contains a
    /// `NetPremiumReserve { config }` floor (VM-20 NPR — needs the
    /// prescribed mortality + interest basis to solve the prospective
    /// calculation), or when the valuation_premium spec is shaped for
    /// VM-20 §3 NPR. Defaults to `None` for legacy and pre-VM-20
    /// recipes that don't need a separate prescribed basis.
    pub prescribed_assumptions: Option<FlexibleAssumptions<'a>>,
    /// **Phase 9.6** — Optional alternate-minimum-basis assumptions
    /// threaded through to `DispatcherInputs.alt_min_assumptions`.
    ///
    /// Required when the recipe's deficiency slot uses
    /// `DeficiencySpec::AltMinBasis { assumption_set }` (UL-CRVM with
    /// 1980 CSO alt-min mortality overlay). Defaults to `None` for
    /// recipes that don't carry a deficiency overlay.
    pub alt_min_assumptions: Option<FlexibleAssumptions<'a>>,
    /// **Phase 9.6** — Optional scenario registry threaded through to
    /// `DispatcherInputs.scenario_registry`.
    ///
    /// Required when the recipe declares `scenario_set` fan-out
    /// (VM-20 SR) or a SET `Test(Ratio)` gate that needs a baseline
    /// set. Borrowed reference (registry is typically built once at
    /// program startup and shared across blocks). Defaults to `None`
    /// for deterministic recipes that don't need scenario binding.
    pub scenario_registry: Option<&'a crate::scenario_registry::ScenarioRegistry>,
}

impl<'a> std::fmt::Debug for InnerLoopValuation<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InnerLoopValuation")
            .field("basis_name", &self.basis_name)
            .field("premium_per_payment", &self.premium_per_payment)
            .field("floor_at_zero", &self.floor_at_zero)
            .finish()
    }
}

impl<'a> InnerLoopValuation<'a> {
    /// **Phase 9.6** builder — attach prescribed-basis assumptions for
    /// the dispatcher's NPR floor (and other VM-20 §3 NPR-shaped
    /// computations). Returns `self` for chaining.
    pub fn with_prescribed_assumptions(mut self, prescribed: FlexibleAssumptions<'a>) -> Self {
        self.prescribed_assumptions = Some(prescribed);
        self
    }

    /// **Phase 9.6** builder — attach alt-min-basis assumptions for
    /// the dispatcher's deficiency overlay (Phase 4 `AltMinBasis`).
    /// Returns `self` for chaining.
    pub fn with_alt_min_assumptions(mut self, alt_min: FlexibleAssumptions<'a>) -> Self {
        self.alt_min_assumptions = Some(alt_min);
        self
    }

    /// **Phase 9.6** builder — attach a scenario registry for the
    /// dispatcher's SR fan-out (Phase 12) and SET Ratio Test
    /// (Phase 13). Returns `self` for chaining.
    pub fn with_scenario_registry(
        mut self,
        registry: &'a crate::scenario_registry::ScenarioRegistry,
    ) -> Self {
        self.scenario_registry = Some(registry);
        self
    }
}

/// Configuration for stochastic inner loop scenario generation.
///
/// When present on an `InnerLoopConfig`, the ALM orchestrator generates
/// N scenarios at each scheduled inner loop point using the outer loop's
/// current economic state (CIR factor values) as starting conditions.
/// The reserve is computed as the CTE or average across those scenarios.
#[derive(Debug, Clone)]
pub struct StochasticInnerConfig {
    /// Number of inner-loop scenarios to generate at each valuation date.
    /// AG-43: typically 10,000. C3 Phase 2: typically 200.
    pub num_scenarios: u32,
    /// RNG seed (combined with outer-loop month for determinism).
    pub seed: u64,
    /// CTE level for reserve aggregation (e.g., 0.70 for CTE(70)).
    /// The reserve is the average of the worst (1 - cte_level) fraction of scenarios.
    /// Set to 0.0 to use the simple average across all scenarios.
    pub cte_level: f64,
    /// Base scenario config used as template. The `initial_factors` field
    /// will be overwritten with the outer loop's factor state at each
    /// valuation date.
    pub scenario_template: actuarial_math::scenario::ScenarioConfig,
}

/// Configuration for inner loop valuations during an outer loop projection.
pub struct InnerLoopConfig<'a> {
    /// The valuation bases to run at each inner loop point
    pub valuations: Vec<InnerLoopValuation<'a>>,
    /// How often to run inner loops
    pub frequency: InnerLoopFrequency,
    /// Optional stochastic scenario generation for inner loops.
    /// When `None`, inner loops use the deterministic assumptions from `valuations`.
    /// When `Some`, inner loops generate scenarios from the outer loop's
    /// current economic state and aggregate reserves via CTE.
    pub stochastic: Option<StochasticInnerConfig>,
}

impl<'a> std::fmt::Debug for InnerLoopConfig<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InnerLoopConfig")
            .field("valuations", &self.valuations)
            .field("frequency", &self.frequency)
            .field("stochastic", &self.stochastic)
            .finish()
    }
}
