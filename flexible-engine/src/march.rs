//! The march: one UL policy run month by month through the UL cycle, from a
//! starting state until a termination rule or the horizon ends it
//! (`spec/ul-march`).
//!
//! Each month runs in one order: termination, premium, the cycle context
//! (with the lapse-prevention top-up when the path takes it), the cycle
//! steps, the projected company expense (when the path books it), maturity,
//! then the caller's collector. A path chooses its premium plan, its
//! termination rule, its face, its expense booking, whether premium
//! suspension and lapse prevention apply, and what it collects; it cannot
//! change that order.

use actuarial_math::error::ActuarialResult;
use actuarial_math::interest::SpotCurve;
use actuarial_math::trace::CalculationRecord;
use actuarial_math::trace::record::CyclePhase;

use crate::engine::{BeginningOfMonth, FlexibleProductEngine, solve_nlg_annual_premium};
use crate::engine_assumptions::FlexibleAssumptions;
use crate::inner_loop::{CarryStream, InnerLoopAccumulator, InnerLoopConfig};
use crate::lapse_prevention;
use crate::output::{FlexibleProjection, MonthlyPeriod};
use crate::premium_suspension;
use crate::product::UniversalLifeProduct;
use crate::state::PolicyState;

/// What the policy pays each month.
#[derive(Debug, Clone, Copy)]
pub(crate) enum PremiumPlan {
    /// `per_payment` in each month whose month-in-year is a multiple of
    /// `interval`. The planned premium, a recipe's schedule and the GMP are
    /// all this plan.
    Modal { per_payment: f64, interval: u32 },
    /// The `NlgMinimum` premium strategy: `annual` paid `mode` times a year,
    /// re-solved at each policy anniversary for the enhanced guarantee's
    /// schedule and never lowered.
    NlgMinimum {
        annual: f64,
        mode: u32,
        accumulation_rate_monthly: f64,
    },
    /// Each month, the least premium that keeps the policy in force
    /// (`lapse_prevention::keep_in_force_premium`). It is solved on a
    /// zero-premium context; the month's context is then built with it, so
    /// the premium load applies.
    KeepInForce,
}

/// What ends the march before the horizon.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Termination {
    /// A month that opens out of force, or with a negative account value and
    /// no guarantee protecting it.
    Standard,
    /// As `Standard`, except a month may open negative when the previous
    /// month opened protected: its keep-in-force premium cures it (actuary,
    /// 2026-09-29).
    KeepInForce,
    /// Nothing but the horizon or the mortality table: a statutory at-issue
    /// solve assumes persistence to maturity.
    None,
    /// As `Standard`, with an overloan also ending it when `overloan` is set,
    /// and the reason reported: the outer march's rule.
    Reported { overloan: bool },
}

/// Whether and how a path books projected company expense
/// (`book_projected_expense`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ExpenseBooking {
    None,
    /// Inflation counts months from the path's first month: a reserve
    /// reprojection inflates from the valuation date.
    FromPathStart,
    /// Inflation reads the ALM month, and commissions are booked too: the
    /// outer march. A whole-policy projection therefore books uninflated
    /// (actuary, 2026-10-13).
    AtAlmMonth,
}

/// One path's choices.
#[derive(Debug, Clone, Copy)]
pub(crate) struct March {
    /// Months to run at most; the march also stops at `maturity_age`.
    pub horizon_months: u32,
    pub premium: PremiumPlan,
    pub termination: Termination,
    /// Replaces `product.face_amount` in the cycle context when set.
    pub face_amount_override: Option<f64>,
    pub expense: ExpenseBooking,
    /// Scale the premium by the share still paying
    /// (`premium_suspension::paying_fraction`).
    pub suspends_premium: bool,
    /// Add the lapse-prevention top-up to the premium
    /// (`lapse_prevention::compute_lapse_prevention_top_up`).
    pub prevents_lapse: bool,
}

/// Why the march ended.
#[derive(Debug)]
pub(crate) enum Ended {
    /// The horizon, or no more months to run.
    Horizon,
    Matured,
    /// A termination rule; the reason when the rule reports one.
    Terminated(Option<&'static str>),
    /// The month's cycle context could not be built; logged.
    Failed(actuarial_math::error::ActuarialError),
}

impl Ended {
    /// The outer march's `FlexibleProjection::termination_reason`.
    pub(crate) fn reason(self) -> Option<String> {
        match self {
            Ended::Horizon | Ended::Terminated(None) => None,
            Ended::Matured => Some("Matured".to_string()),
            Ended::Terminated(Some(reason)) => Some(reason.to_string()),
            Ended::Failed(e) => Some(format!("Error: {e}")),
        }
    }

    /// Convert `Ended::Failed(e)` into `Err(e)` so valuation and solve paths
    /// never silently operate on a truncated path after a context build error.
    pub(crate) fn into_result(self) -> ActuarialResult<Self> {
        match self {
            Ended::Failed(e) => Err(e),
            other => Ok(other),
        }
    }
}

/// What a path keeps from each month.
///
/// `month` reads the period; `keep` then takes it, and only when `keeps` says
/// so. `MonthlyPeriod` is large (pinned at 664 bytes on 64-bit targets in
/// `output.rs`): moving it into a call that only sometimes stores it cost the
/// inner loop a copy every month, measured at +16% on `inner_loop_pv_bench`.
pub(crate) trait Collect {
    /// The month's offset from the start, its period, the state after it,
    /// and whether it reached maturity (the last month). The period is
    /// mutable so a collector can attach what it computes (the outer march's
    /// inner-loop reserves).
    fn month(
        &mut self,
        offset: u32,
        period: &mut MonthlyPeriod,
        state: &PolicyState,
        matured: bool,
    ) -> ActuarialResult<()>;

    /// Whether this collector stores periods. When it does not, the period is
    /// dropped where it was built.
    fn keeps(&self) -> bool {
        false
    }

    /// Take the month's period, after `month`; called only when `keeps`.
    fn keep(&mut self, _period: MonthlyPeriod) {}

    /// Whether the march can stop immediately after this month's period.
    #[inline]
    fn should_stop(&self) -> bool {
        false
    }
}

/// A path that keeps the periods.
impl<F: FnMut(MonthlyPeriod)> Collect for F {
    #[inline]
    fn month(
        &mut self,
        _offset: u32,
        _period: &mut MonthlyPeriod,
        _state: &PolicyState,
        _matured: bool,
    ) -> ActuarialResult<()> {
        Ok(())
    }

    #[inline]
    fn keeps(&self) -> bool {
        true
    }

    #[inline]
    fn keep(&mut self, period: MonthlyPeriod) {
        self(period)
    }
}

impl FlexibleProductEngine {
    /// Run `state` forward under `march`, handing each month to `collect`.
    /// `state` is left at the end of the last month run.
    ///
    /// A march that would run past the end of the mortality table is refused
    /// before the first month; the run's load refuses any product maturing
    /// past it. A cycle-context build that fails part way ends the march
    /// with a logged error; a failed expense booking or collector is an
    /// error (actuary, 2026-10-13).
    #[inline(always)]
    pub(crate) fn march<C: Collect>(
        &self,
        state: &mut PolicyState,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        march: &March,
        collect: &mut C,
    ) -> ActuarialResult<Ended> {
        let limiting_age_months: u32 = product.maturity_age * 12;
        let remaining = limiting_age_months.saturating_sub(state.attained_age_months);
        let months = march.horizon_months.min(remaining);
        if months > 0 {
            let last_year = (state.policy_month + months - 1).div_ceil(12);
            product.check_mortality_reaches(assumptions.mortality, last_year)?;
        }
        let path_start_month = state.policy_month;
        let mut prior_month_protected = true;
        let mut nlg_minimum_annual = match march.premium {
            PremiumPlan::NlgMinimum { annual, .. } => annual,
            _ => 0.0,
        };
        // Clone category schemas once per policy so per-month CategoryMap clones
        // touch a policy-local refcount instead of bouncing shared cache lines
        // across rayon workers.
        let local_exp_schema = if collect.keeps() && march.expense != ExpenseBooking::None {
            assumptions
                .expenses
                .and_then(|e| e.category_schema())
                .map(|s| s.local_clone())
        } else {
            None
        };
        let local_comm_schema = if collect.keeps()
            && march.expense == ExpenseBooking::AtAlmMonth
            && !assumptions.commissions.is_empty()
        {
            match assumptions.commission_schema.as_ref() {
                Some(s) if s.config_len() == assumptions.commissions.len() => Some(s.local_clone()),
                _ => Some(crate::category_map::CategorySchema::from_names(
                    assumptions.commissions.iter().map(|c| &c.name),
                )),
            }
        } else {
            None
        };

        for offset in 0..months {
            match march.termination {
                Termination::Standard => {
                    if (state.account_value < 0.0 && !state.lapse_protected())
                        || !state.is_inforce()
                    {
                        return Ok(Ended::Terminated(None));
                    }
                }
                Termination::KeepInForce => {
                    let protected = state.lapse_protected();
                    if (state.account_value < 0.0 && !protected && !prior_month_protected)
                        || !state.is_inforce()
                    {
                        return Ok(Ended::Terminated(None));
                    }
                    prior_month_protected = protected;
                }
                Termination::None => {}
                Termination::Reported { overloan } => {
                    if state.account_value < 0.0 && !state.lapse_protected() {
                        return Ok(Ended::Terminated(Some("Lapsed: negative account value")));
                    }
                    if overloan && state.loan_state.as_ref().is_some_and(|l| l.overloan) {
                        // Termination fires at most once per policy.
                        std::hint::cold_path();
                        return Ok(Ended::Terminated(Some("Lapsed: overloan")));
                    }
                    if !state.is_inforce() {
                        std::hint::cold_path();
                        return Ok(Ended::Terminated(Some("Decrements")));
                    }
                }
            }

            let policy_month = state.policy_month;
            let month_in_year = (policy_month - 1) % 12;
            let policy_year = policy_month.div_ceil(12);
            let suspension_factor = if march.suspends_premium {
                premium_suspension::paying_fraction(
                    assumptions.premium_suspension.as_ref(),
                    policy_year,
                )
            } else {
                1.0
            };

            let (premium_this_month, mut context) = match march.premium {
                PremiumPlan::KeepInForce => {
                    // Build the cycle context ONCE at zero premium, solve the
                    // keep-in-force premium on it, and reprice only the
                    // premium-dependent charge fields in place instead of
                    // running a second full `build_cycle_context_impl`.
                    let mut ctx = match self.build_cycle_context_impl(
                        state,
                        product,
                        assumptions,
                        0.0,
                        march.face_amount_override,
                    ) {
                        Ok(ctx) => ctx,
                        Err(e) => return Ok(self.march_failed(product, policy_month, e)),
                    };
                    let solved = lapse_prevention::keep_in_force_premium(
                        state,
                        product,
                        assumptions,
                        &ctx,
                        month_in_year,
                        policy_year,
                    );
                    let prem = solved * suspension_factor;
                    if prem != 0.0 {
                        ctx.reprice_for_premium(product, state, prem);
                    }
                    (prem, ctx)
                }
                _ => {
                    let base_prem = match march.premium {
                        PremiumPlan::Modal {
                            per_payment,
                            interval,
                        } => {
                            if month_in_year.is_multiple_of(interval) {
                                per_payment
                            } else {
                                0.0
                            }
                        }
                        PremiumPlan::NlgMinimum {
                            mode,
                            accumulation_rate_monthly,
                            ..
                        } => {
                            let nlg_prem_active = product.nlg.as_ref().is_none_or(|n| {
                                n.enabled
                                    && n.guarantee_months.is_none_or(|m| policy_month <= m)
                                    && match n.nlg_type {
                                        crate::nlg::NlgType::PremiumFunding => true,
                                        crate::nlg::NlgType::ShadowAccount => false,
                                        crate::nlg::NlgType::Hybrid { early_years } => {
                                            policy_year <= early_years
                                        }
                                    }
                            });
                            if month_in_year == 0
                                && nlg_prem_active
                                && let Some(annual) = solve_nlg_annual_premium(
                                    assumptions.nlg_schedule,
                                    product.issue_age,
                                    policy_year,
                                    state.nlg_accumulated_value,
                                    accumulation_rate_monthly,
                                )?
                                && annual > nlg_minimum_annual
                            {
                                nlg_minimum_annual = annual;
                            }
                            if month_in_year.is_multiple_of(12 / mode) {
                                nlg_minimum_annual / mode as f64
                            } else {
                                0.0
                            }
                        }
                        PremiumPlan::KeepInForce => unreachable!(),
                    };
                    let prem = base_prem * suspension_factor;
                    let ctx = match self.build_cycle_context_with_options(
                        state,
                        product,
                        assumptions,
                        prem,
                        march.face_amount_override,
                        march.prevents_lapse,
                    ) {
                        Ok(ctx) => ctx,
                        Err(e) => return Ok(self.march_failed(product, policy_month, e)),
                    };
                    (prem, ctx)
                }
            };
            if march.suspends_premium {
                context.premium_suspension_factor = suspension_factor;
            }
            let keep_categories = collect.keeps();
            context.record_period_detail = keep_categories || context.audit;

            // Lapse prevention: the top-up solved on this context, then only
            // the premium-dependent charge fields are repriced in place so
            // premium load is applied without rebuilding the full context.
            let (top_up, raw_gap) = if march.prevents_lapse {
                lapse_prevention::compute_lapse_prevention_top_up(
                    state,
                    product,
                    assumptions,
                    premium_this_month,
                    &context,
                    month_in_year,
                    policy_year,
                )
            } else {
                (0.0, 0.0)
            };
            if top_up > 0.0 {
                context.reprice_for_premium(product, state, premium_this_month + top_up);
            }

            // spec/reserve-expenses D-2: capture before the steps, book after
            // them. The net amount at risk is a step output, and the policy
            // month and account value are advanced by the steps.
            let bom = BeginningOfMonth {
                policy_month,
                account_value: state.account_value,
                inforce: state.inforce,
                calendar_month: match march.expense {
                    ExpenseBooking::AtAlmMonth => assumptions.alm_month.saturating_add(1),
                    _ => policy_month - path_start_month + 1,
                },
            };
            let mut period = MonthlyPeriod::new(
                state.policy_month,
                state.account_value * state.inforce,
                state.inforce,
            );

            if self.trace.is_some() {
                self.trace_record_beginning_of_period(&context, state);
            }

            for &step in &product.cycle_steps {
                self.execute_step(step, state, &mut context, &mut period, product)?;
            }

            // Maturity: the cycle that reaches `maturity_age` endows the
            // survivors' account value, gross, with the loan it settles beside it.
            // Booked BEFORE `book_projected_expense_with` so
            // `[columns.per_maturity]` sees `period.maturity_benefit > 0.0` and
            // surviving `state.inforce`.
            let matured = state.attained_age_months >= limiting_age_months;
            if matured {
                crate::loans::mature(state, &mut period);
            }

            if march.expense != ExpenseBooking::None {
                self.book_projected_expense_with(
                    &mut period,
                    assumptions,
                    product,
                    state,
                    &context,
                    bom,
                    keep_categories,
                    local_exp_schema.as_ref(),
                )?;
            }
            if march.expense == ExpenseBooking::AtAlmMonth {
                self.book_commissions_with(
                    &mut period,
                    assumptions,
                    product,
                    state,
                    bom,
                    keep_categories,
                    local_comm_schema.as_ref(),
                )?;
            }

            if march.prevents_lapse {
                self.record_lapse_prevention(
                    &mut period,
                    product,
                    assumptions,
                    policy_month,
                    top_up,
                    raw_gap,
                );
            }

            collect.month(offset, &mut period, state, matured)?;
            if collect.keeps() {
                collect.keep(period);
            }
            if collect.should_stop() {
                return Ok(Ended::Horizon);
            }
            if matured {
                return Ok(Ended::Matured);
            }
        }
        Ok(Ended::Horizon)
    }

    /// Log a failed context build and end the march (actuary, 2026-10-13).
    #[cold]
    #[inline(never)]
    fn march_failed(
        &self,
        product: &UniversalLifeProduct,
        policy_month: u32,
        e: actuarial_math::error::ActuarialError,
    ) -> Ended {
        tracing::error!(
            product_id = %product.product_id,
            policy_month,
            "march ended early: {e}"
        );
        Ended::Failed(e)
    }

    /// The top-up and gap onto the period, the cap-binding warning, and the
    /// `lapse_prevention_top_up` trace leaf. Out of line: only the outer
    /// march takes lapse prevention.
    #[inline(never)]
    fn record_lapse_prevention(
        &self,
        period: &mut MonthlyPeriod,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        month: u32,
        top_up: f64,
        raw_gap: f64,
    ) {
        period.lapse_prevention_top_up = top_up;
        period.lapse_prevention_gap = raw_gap;
        // Cap-binding diagnostic (impl-prsolve-012, REQ-046): when raw_gap >
        // top_up the configured cap constrained the top-up. A structured
        // warning makes it visible in logs; DiagnosticCollector consumers
        // read MonthlyPeriod.lapse_prevention_gap.
        if raw_gap > top_up + f64::EPSILON {
            tracing::warn!(
                product_id = %product.product_id,
                month,
                gap = raw_gap,
                cap = top_up,
                shortfall = raw_gap - top_up,
                "lapse_prevention_cap_binding: cap constrained top-up \
                 (gap={:.2} cap={:.2} shortfall={:.2})",
                raw_gap, top_up, raw_gap - top_up,
            );
        }
        // Trace leaf (T-4.3): the top-up is a pre-cycle premium adjustment
        // (design.md §3.13), tagged as an assumption-layer input.
        if self.should_trace(&assumptions.policy_id) {
            self.record_trace(CalculationRecord::leaf(
                &assumptions.policy_id,
                month,
                "lapse_prevention_top_up",
                top_up,
                CyclePhase::Assumption,
                assumptions.projection_basis,
            ));
        }
    }
}

/// The inner loop's collector: present values on the basis's discount, plus
/// the net cash flows, carry stream and audit periods when asked for.
pub(crate) struct PvCollector<'c> {
    pub acc: InnerLoopAccumulator,
    pub net_cash_flows: Option<Vec<f64>>,
    pub carry_stream: Option<CarryStream>,
    pub audit_periods: Option<Vec<MonthlyPeriod>>,
    /// Discounts on this curve when set (the spot factor at the month's
    /// offset); otherwise on a running flat factor, `v_0 = 1`, divided by
    /// `one_plus_r` each month.
    curve: Option<&'c SpotCurve>,
    one_plus_r: f64,
    flat_pv_factor: f64,
}

impl<'c> PvCollector<'c> {
    pub(crate) fn new(curve: Option<&'c SpotCurve>, one_plus_r: f64) -> Self {
        Self {
            acc: InnerLoopAccumulator::default(),
            net_cash_flows: None,
            carry_stream: None,
            audit_periods: None,
            curve,
            one_plus_r,
            flat_pv_factor: 1.0,
        }
    }
}

impl Collect for PvCollector<'_> {
    #[inline]
    fn month(
        &mut self,
        offset: u32,
        period: &mut MonthlyPeriod,
        state: &PolicyState,
        matured: bool,
    ) -> ActuarialResult<()> {
        let pv_factor = match self.curve {
            Some(c) => c.discount_factor(offset),
            None => self.flat_pv_factor,
        };
        let benefits = period.death_claims + period.surrender_benefits + period.maturity_benefit;
        self.acc.pv_benefits += benefits * pv_factor;
        self.acc.pv_premiums += period.premium * pv_factor;
        self.acc.pv_charges += (period.coi_charge + period.expense_charges) * pv_factor;
        let expenses = period.maintenance_expense + period.acquisition_expense;
        self.acc.pv_expenses += expenses * pv_factor;
        self.acc.months_projected = offset + 1;
        if let Some(ncf) = self.net_cash_flows.as_mut() {
            ncf.push(period.premium - benefits);
        }
        if let Some(cs) = self.carry_stream.as_mut() {
            cs.push(
                benefits,
                period.premium,
                period.coi_charge + period.expense_charges,
                expenses,
                state.inforce,
            );
        }
        if !matured && self.curve.is_none() {
            self.flat_pv_factor /= self.one_plus_r;
        }
        Ok(())
    }

    #[inline]
    fn keeps(&self) -> bool {
        self.audit_periods.is_some()
    }

    #[inline]
    fn keep(&mut self, period: MonthlyPeriod) {
        if let Some(audit) = self.audit_periods.as_mut() {
            audit.push(period);
        }
    }
}

/// The outer march's collector: every period into the projection, with the
/// inner-loop reserves attached in the months they fire.
pub(crate) struct ProjectionCollector<'p, 'r, 'a> {
    pub projection: &'p mut FlexibleProjection,
    pub reserves: Option<OuterReserves<'r, 'a>>,
}

/// Where the outer march's inner-loop reserves come from. Each is per whole
/// policy (inforce 1.0), scaled by the month's inforce so it is consistent
/// with every other field in the period.
pub(crate) struct OuterReserves<'r, 'a> {
    pub engine: &'r FlexibleProductEngine,
    pub product: &'r UniversalLifeProduct,
    pub inner: &'r InnerLoopConfig<'a>,
    pub premium_per_payment: f64,
    pub payment_interval: u32,
    /// The policy's face, when it overrides the product's.
    pub face_amount: Option<f64>,
    /// Precomputed firing-invariant `AtIssueSolve`s parallel to
    /// `inner.valuations`.
    pub precomputed_solves: &'r [Option<std::sync::Arc<crate::dispatch::AtIssueSolve>>],
}

impl Collect for ProjectionCollector<'_, '_, '_> {
    #[inline]
    fn month(
        &mut self,
        offset: u32,
        period: &mut MonthlyPeriod,
        state: &PolicyState,
        _matured: bool,
    ) -> ActuarialResult<()> {
        let Some(r) = &self.reserves else {
            return Ok(());
        };
        if !r.inner.frequency.should_fire(offset + 1) {
            return Ok(());
        }
        for (idx, valuation) in r.inner.valuations.iter().enumerate() {
            let precomputed_solve = r.precomputed_solves.get(idx).and_then(|s| s.as_deref());
            // Recipe-aware: identity and legacy recipes take the inner
            // loop's fast path; others route through the dispatcher.
            let result = r.engine.project_inner_loop_recipe_aware_with_solve(
                state,
                r.product,
                valuation,
                r.premium_per_payment,
                r.payment_interval,
                r.face_amount,
                precomputed_solve,
            )?;
            period
                .reserves
                .insert(result.basis_name.clone(), result.reserve * state.inforce);
        }
        Ok(())
    }

    #[inline]
    fn keeps(&self) -> bool {
        true
    }

    #[inline]
    fn keep(&mut self, period: MonthlyPeriod) {
        self.projection.periods.push(period);
    }
}

/// The solve's collector: the last month's surrender value and death
/// benefit, which are all the bisection reads.
#[derive(Default)]
pub(crate) struct SolveCollector {
    pub surrender_value: f64,
    pub death_benefit: f64,
}

impl Collect for SolveCollector {
    #[inline]
    fn month(
        &mut self,
        _offset: u32,
        period: &mut MonthlyPeriod,
        _state: &PolicyState,
        _matured: bool,
    ) -> ActuarialResult<()> {
        self.surrender_value = period.surrender_value;
        self.death_benefit = period.death_benefit;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use actuarial_math::common::rate_table::RateTableBuilder;
    use actuarial_math::interest::{DiscountSource, SpotCurve};
    use actuarial_math::trace::TraceCollector;

    use crate::assumption_bundle::{ExpensesConfig, InflationMode};
    use crate::assumptions::components::ExpenseComponentConfig;
    use crate::assumptions::resolved::ResolvedExpenses;
    use crate::charges::ExpenseCharges;
    use crate::commission_category::{CommissionCategory, CommissionDurationRow};
    use crate::engine::AtIssueFunding;
    use crate::expenses::cycle_tests_support::mortality;
    use crate::inner_loop::{CarryFund, InnerLoopConfig, InnerLoopFrequency, InnerLoopValuation};
    use crate::lapse_prevention::LapsePreventionConfig;
    use crate::nlg::NlgType;
    use crate::premium_suspension::PremiumSuspensionConfig;
    use crate::product_config::{LoanInterestConvention, NlgTestFrequency};
    use crate::reserve_recipe::ReserveRecipe;
    use crate::{
        BasicNlgState, BasicNoLapseGuaranteeSpec, CycleStep, FlexibleAssumptions,
        FlexibleProductEngine, GuaranteedPremium, NoLapseGuaranteeSpec, PolicyLoanSpec,
        PolicyOverrides, PolicyState, PremiumStrategy, UniversalLifeProduct,
    };

    const FACE: f64 = 100_000.0;

    /// FNV-1a over the `Debug` rendering. `f64`'s `Debug` is the shortest
    /// string that round-trips, so two renderings are equal exactly when the
    /// bits are.
    fn fingerprint(parts: &[String]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for p in parts {
            for b in p.bytes().chain(std::iter::once(0xff)) {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
        h
    }

    /// Rewrites every float literal in a `Debug` rendering at 12 significant
    /// digits. The outer loops' expense inflation runs through `powf`, whose
    /// last bit differs between macOS's and glibc's libm, so the raw bits are
    /// not portable between hosts (actuary, 2026-10-14). Integers are left
    /// alone; a literal is a float when it carries a `.` or an exponent.
    fn at_12_digits(s: &str) -> String {
        let b = s.as_bytes();
        let mut out = String::with_capacity(s.len());
        let mut i = 0;
        while i < b.len() {
            let starts_number = b[i].is_ascii_digit()
                && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'));
            if !starts_number {
                out.push(b[i] as char);
                i += 1;
                continue;
            }
            let start = i;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                i += 1;
            }
            if i < b.len() && b[i] == b'e' {
                let mut j = i + 1;
                if j < b.len() && b[j] == b'-' {
                    j += 1;
                }
                if j < b.len() && b[j].is_ascii_digit() {
                    i = j;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            let lit = &s[start..i];
            match lit.parse::<f64>() {
                Ok(v) if lit.contains(['.', 'e']) => out.push_str(&format!("{v:.11e}")),
                _ => out.push_str(lit),
            }
        }
        out
    }

    #[test]
    fn floats_render_at_12_digits_and_integers_do_not() {
        assert_eq!(
            at_12_digits("Ok(P { m: 7, av: 1234.5678901234567, q: 1e-7, r2: -0.5 })"),
            "Ok(P { m: 7, av: 1.23456789012e3, q: 1.00000000000e-7, r2: -5.00000000000e-1 })"
        );
        assert_eq!(
            at_12_digits("x 1.0000000000001"),
            at_12_digits("x 1.0000000000002")
        );
    }

    fn plain_product() -> UniversalLifeProduct {
        UniversalLifeProduct::new("MARCH_PIN", 40, FACE, 1_200.0)
            .with_corridor_factor(1.0)
            .with_expense_charges(
                ExpenseCharges::new()
                    .with_per_policy(100.0)
                    .with_premium_load(0.05),
            )
            .with_maturity_age(65)
    }

    fn basic_spec() -> BasicNoLapseGuaranteeSpec {
        BasicNoLapseGuaranteeSpec {
            period_months: 60,
            rate_table_name: None,
        }
    }

    fn enhanced_product() -> UniversalLifeProduct {
        let mut product = plain_product();
        product.nlg = Some(NoLapseGuaranteeSpec {
            enabled: true,
            nlg_type: NlgType::PremiumFunding,
            catch_up_allowed: false,
            test_frequency: NlgTestFrequency::Monthly,
            accumulate_with_interest: false,
            accumulation_rate_monthly: 0.0,
            schedule_table_name: "required".into(),
            shadow_accounts: Vec::new(),
            cg_buckets: None,
            guarantee_months: None,
        });
        let mut steps = CycleStep::standard_ul_cycle();
        steps.insert(3, CycleStep::EvaluateNoLapseGuarantee);
        product.cycle_steps = steps;
        product
    }

    fn state_at(policy_month: u32, account_value: f64) -> PolicyState {
        let mut s = PolicyState::new_ul(account_value, FACE, 40);
        s.policy_month = policy_month;
        s.attained_age_months = 40 * 12 + policy_month - 1;
        s
    }

    fn expenses() -> ResolvedExpenses {
        use crate::expense_category::{DurationRow, ExpenseCategory};

        ResolvedExpenses::from(&ExpenseComponentConfig {
            name: "pin".into(),
            body: ExpensesConfig {
                component: None,
                categories: vec![ExpenseCategory {
                    name: "maintenance".into(),
                    deferrable: false,
                    durations: vec![DurationRow {
                        from: 1,
                        at_issue: 250.0,
                        per_policy: 60.0,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            },
        })
    }

    /// Every valuation-path loop over a grid of policies, premium plans and
    /// bases, with every collected value rendered. Taken on the old loops;
    /// the march must reproduce it bit for bit (`spec/ul-march` T-301).
    /// A march that would run past the end of the mortality table is
    /// refused before the first month; one that stops short of it runs
    /// (actuary, 2026-10-13; every loop is in `outer_march_loops_are_pinned`'s
    /// `past_table` case). The test table runs 50 policy years, so issue age
    /// 40 reaches 90 and no further.
    #[test]
    fn a_march_past_the_mortality_table_is_refused() {
        let engine = FlexibleProductEngine::new();
        let m = mortality();
        let full = FlexibleAssumptions::new(&m, 0.04);
        let at_end = plain_product().with_maturity_age(90);
        assert!(at_end.check_mortality_covers_maturity(&m).is_ok());
        assert!(engine.project_ul(&at_end, &full, 1_000.0).is_ok());

        let past = plain_product().with_maturity_age(91);
        assert!(past.check_mortality_covers_maturity(&m).is_err());
        let err = engine.project_ul(&past, &full, 1_000.0).unwrap_err();
        assert!(err.to_string().contains("runs to policy year 51"), "{err}");
        let short = FlexibleAssumptions::new(&m, 0.04).with_max_months(600);
        assert!(engine.project_ul(&past, &short, 1_000.0).is_ok());
    }

    /// The valuation pin's renderings, stepped on `stepper` (`spec/ul-driver`
    /// D-11: the pin and the equivalence test share this grid).
    pub(crate) fn valuation_renderings() -> Vec<String> {
        let engine = FlexibleProductEngine::new();
        let m = mortality();
        let schedule = RateTableBuilder::new("required")
            .add_dimension("Issue_Age", 40, 40)
            .add_dimension("Policy_Year", 1, 25)
            .build_with_fill(1_200.0)
            .unwrap();
        let resolved = expenses();
        let curve = SpotCurve::new(vec![(12, 0.030), (60, 0.035), (120, 0.040), (360, 0.045)]);

        let basic_product = {
            let mut p = plain_product();
            p.basic_nlg = Some(basic_spec());
            p
        };
        let enhanced = enhanced_product();
        let policies: Vec<(&str, UniversalLifeProduct, PolicyState)> = vec![
            ("plain", plain_product(), state_at(13, 6_000.0)),
            ("lapses", plain_product(), state_at(13, 50.0)),
            ("matures", plain_product(), state_at(290, 20_000.0)),
            ("basic", basic_product.clone(), {
                let mut s = state_at(12, -2_000.0);
                s.basic_nlg = BasicNlgState::for_policy(
                    Some(&basic_spec()),
                    40,
                    FACE,
                    Some(75.0),
                    None,
                    0.0,
                    12,
                )
                .unwrap();
                s
            }),
            ("enhanced", enhanced.clone(), {
                let mut s = state_at(6, -3_000.0);
                s.nlg_accumulated_value = 1_000.0;
                s.engage_enhanced_nlg(enhanced.nlg.as_ref());
                s
            }),
        ];
        let bases: Vec<(&str, FlexibleAssumptions)> = vec![
            (
                "flat",
                FlexibleAssumptions::new(&m, 0.04)
                    .with_nlg_schedule(&schedule)
                    .with_expenses(&resolved)
                    .with_carry_path()
                    .with_audit(true),
            ),
            (
                "curve",
                FlexibleAssumptions::new(&m, 0.04)
                    .with_nlg_schedule(&schedule)
                    .with_discount_source(DiscountSource::Curve(curve.clone())),
            ),
        ];
        let annual: ReserveRecipe = toml::from_str(r#"premium_mode = "annual""#).unwrap();
        assert!(annual.is_identity_inner());

        let mut out = Vec::new();
        for (pname, product, state) in &policies {
            for (bname, a) in &bases {
                for recipe in [None, Some(annual.clone())] {
                    let valuation = InnerLoopValuation {
                        basis_name: format!("{pname}/{bname}"),
                        assumptions: a.clone(),
                        reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                        premium_per_payment: None,
                        floor_at_zero: false,
                        recipe,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    };
                    for stop in [None, Some(7)] {
                        let r = engine
                            .project_inner_loop_to(state, product, &valuation, 100.0, 1, stop)
                            .unwrap();
                        out.push(format!("IL {pname} {bname} {stop:?} {r:?}"));
                    }
                    let (periods, end) = engine
                        .project_reprojected_path_to(state, product, a, 100.0, 1, 12, Some(FACE))
                        .unwrap();
                    let fund = CarryFund {
                        periods: &periods,
                        state_at_end: &end,
                    };
                    for (face, fund, want) in [
                        (FACE, None, true),
                        (1.5 * FACE, None, false),
                        (FACE, Some(&fund), true),
                    ] {
                        let r = engine
                            .project_inner_loop_with_face_amount_recipe_aware_with_fund(
                                state, product, &valuation, 100.0, 1, face, None, fund, want,
                            )
                            .unwrap();
                        out.push(format!("FA {pname} {bname} {face} {want} {r:?}"));
                    }
                }
                for plan in [
                    None,
                    Some(GuaranteedPremium::KeepInForce),
                    Some(GuaranteedPremium::Gmp {
                        modal_premium: 80.0,
                        premium_mode: 4,
                    }),
                ] {
                    for (horizon, face) in [(400, Some(FACE)), (24, None)] {
                        let r = engine
                            .project_reprojected_path_to_with(
                                state, product, a, 100.0, 3, horizon, face, plan,
                            )
                            .unwrap();
                        out.push(format!("RP {pname} {bname} {plan:?} {horizon} {r:?}"));
                    }
                }
            }
        }
        for (bname, a) in &bases {
            for product in [plain_product(), basic_product.clone(), enhanced.clone()] {
                for funding in [
                    AtIssueFunding::HybridLegacy {
                        initial_premium: 1_200.0,
                    },
                    AtIssueFunding::LevelModal {
                        modal_premium: 90.0,
                        premium_mode: 12,
                    },
                ] {
                    for (horizon, face) in [(400, Some(FACE)), (24, None)] {
                        let r = engine
                            .project_at_issue_path_with_funding(&product, a, funding, horizon, face)
                            .unwrap();
                        out.push(format!("AI {bname} {funding:?} {horizon} {r:?}"));
                    }
                }
            }
        }

        out
    }

    #[test]
    fn valuation_loops_are_pinned() {
        // PR 1 (#451): strip the new default `realized_decrement` field so
        // master's unchanged pin proves zero movement under ExpectedFractional.
        let out: Vec<String> = valuation_renderings()
            .into_iter()
            .map(|s| s.replace(" realized_decrement: ExpectedFractional,", ""))
            .collect();
        let got = fingerprint(&out);
        println!(
            "valuation_loops_are_pinned: {} renderings, {got:#018x}",
            out.len()
        );
        // Re-pinned 2026-11-02 when `MonthlyPeriod` gained `premium_from_fund`
        // and `guaranteed_cash_value` (spec/iswl T-205), and 2026-11-03 when it
        // gained `premium_to_fund` and `uncollected_fund_charges` (spec/iswl
        // T-301): each time the rendering grew two zero fields. With them
        // stripped the hash was the previous constant exactly, so no value moved.
        // Again 2026-11-06 for par WL's five items and its `par_wl` detail
        // (spec/par-wl T-207): with the six stripped, both pins were the
        // previous constants exactly.
        // Again 2026-11-06 for the whole-life loan's six items and its
        // `policy_loan` detail (spec/policy-loans T-207): with the seven
        // stripped, both pins were the previous constants exactly.
        // Again 2026-11-07 when UL's `loan_new_borrowing` and `loan_repayment`
        // were removed (spec/ul-loans Q-1): with the two stripped from the old
        // rendering, the hash was this new constant exactly. No value moved.
        // Again 2026-11-08 when `PolicyState` gained the driver's `rate_memo`
        // (spec/ul-driver D-5), always at its default on these paths: with it
        // stripped the hash was the previous constant exactly. No value moved.
        // Again 2026-11-08 when `RateMemo` came to render as its name alone
        // (spec/ul-driver D-11: a cache, so the family's use of it cannot move
        // a rendering): with the memo field stripped the hash was 0x0550_9a5e_
        // 0c41_4626, the constant before the memo existed. No value moved.
        // Again 2026-11-10 when `PolicyState.va` was removed (spec/va-driver
        // T-303: the VA's state moved to `ContractState::Va`): master's
        // renderings with ` va: None,` stripped hash to this constant
        // exactly. No value moved.
        // Again 2026-11-20 when the row-model expense fork was retired (#322 B4)
        // and the `expenses()` fixture moved to `ExpenseCategory`, populating
        // `period.expenses_by_category` in the debug rendering.
        // Again 2026-11-20 when identity recipes were routed through
        // `compute_reserve_breakdown` (#322 B3), populating `breakdown` on
        // `InnerLoopResult` for recipe-bearing identity valuations.
        // Again 2026-11-28 (#405) when `SpotCurve::discount_factor` switched from
        // `(1.0 + ((-ln_df / t).exp() - 1.0)).powf(-t)` to `ln_df.exp()`, removing
        // 4 redundant transcendentals and the `- 1.0` / `+ 1.0` round-trip (~1 ULP
        // shift on the `DiscountSource::Curve` leg; `DiscountSource::Flat` is
        // 0-ULP unchanged and `outer_march_loops_are_pinned` is unchanged).
        // Again 2026-12-02 (spec/va-rider-extensions Phase 2) when `MonthlyPeriod`
        // gained `gmab_fee`, `gmmb_fee`, `gmab_topup`, and `av_released_at_maturity`:
        // with those four zero fields stripped, both pins hash to the previous
        // constants exactly. No value moved.
        // Again 2026-12-02 (spec/va-rider-extensions Phase 3) when `MonthlyPeriod`
        // gained `gmib_fee` and `gmib_payment`: with those two zero fields
        // stripped, both pins hash to the Phase 2 constants exactly. No value moved.
        // Again 2026-12-13 (spec/valuation-versioning PR 1, #639 VAL-02) when
        // `ReserveBreakdown` gained `binding_floor_name: Option<String>`: with
        // ` binding_floor_name: None,` stripped from the Debug rendering, the
        // hash is the previous constant `0x204c_85b4_7193_302c` bit-for-bit.
        let stripped: Vec<String> = out
            .iter()
            .map(|s| s.replace(" binding_floor_name: None,", ""))
            .collect();
        assert_eq!(
            fingerprint(&stripped),
            0x204c_85b4_7193_302c,
            "stripping `binding_floor_name: None` must reproduce the pre-PR-1 pin bit-for-bit"
        );
        assert_eq!(got, 0x29a5_f6f1_7910_f63c, "the valuation loops moved");
    }

    /// Every outer-march loop over a grid of products, premium strategies,
    /// lapse prevention, premium suspension and horizons, with every
    /// projection rendered. Taken on the old loops; the march must reproduce
    /// it bit for bit (`spec/ul-march` T-401).
    /// The outer pin's renderings, raw, stepped on `stepper` (D-11).
    pub(crate) fn outer_renderings() -> Vec<String> {
        let engine = FlexibleProductEngine::new();
        let m = mortality();
        let schedule = RateTableBuilder::new("required")
            .add_dimension("Issue_Age", 40, 40)
            .add_dimension("Policy_Year", 1, 25)
            .build_with_fill(1_200.0)
            .unwrap();
        let mmp = RateTableBuilder::new("mmp")
            .add_dimension("Issue_Age", 40, 40)
            .build_with_fill(0.75)
            .unwrap();
        let resolved = expenses();
        // An inflating row, so the expense clock is visible: the outer loops
        // book on `alm_month + 1`, not on months since the path began.
        let inflated = {
            let mut r = expenses();
            for cat in &mut r.categories {
                cat.columns.at_issue.inflate = true;
                cat.columns.per_policy.inflate = true;
            }
            r.inflation.mode = InflationMode::Flat;
            r.inflation.rate = Some(0.03);
            r
        };
        let commissions = vec![CommissionCategory {
            name: "first_year".into(),
            account: None,
            deferrable: true,
            durations: vec![
                CommissionDurationRow {
                    from: 1,
                    pct_premium_up_to_target: 0.5,
                    pct_premium_over_target: 0.02,
                    ..Default::default()
                },
                CommissionDurationRow {
                    from: 2,
                    pct_paid_premium: 0.02,
                    ..Default::default()
                },
            ],
            adjustments: vec![],
        }];

        let with = |f: &dyn Fn(&mut UniversalLifeProduct)| {
            let mut p = plain_product();
            f(&mut p);
            p
        };
        let products: Vec<(&str, UniversalLifeProduct)> = vec![
            ("plain", plain_product()),
            ("funded", with(&|p| p.target_premium = 3_000.0)),
            ("starved", with(&|p| p.target_premium = 150.0)),
            ("quarterly", with(&|p| p.premium_mode = 4)),
            (
                "basic",
                with(&|p| {
                    p.target_premium = 1_000.0;
                    p.basic_nlg = Some(basic_spec());
                }),
            ),
            ("enhanced", {
                let mut p = enhanced_product();
                p.target_premium = 1_300.0;
                p
            }),
            (
                "loan",
                with(&|p| {
                    p.target_premium = 500.0;
                    p.cycle_steps.insert(8, CycleStep::MaintainPolicyLoan);
                    p.loan_spec = Some(PolicyLoanSpec {
                        loan_interest_rate_monthly: 0.008,
                        loan_credited_rate_monthly: 0.001,
                        interest_convention: LoanInterestConvention::Advance,
                        preferred_loan_after_year: 10,
                        preferred_interest_rate_monthly: 0.004,
                        preferred_credited_rate_monthly: 0.003,
                    });
                }),
            ),
            ("unfunded", with(&|p| p.target_premium = 0.0)),
            // Runs past the test mortality table's 50 policy years: the
            // context build fails mid-projection, and the error must surface.
            (
                "past_table",
                with(&|p| {
                    p.target_premium = 3_000.0;
                    p.maturity_age = 100;
                }),
            ),
        ];

        let base = || {
            FlexibleAssumptions::new(&m, 0.04)
                .with_nlg_schedule(&schedule)
                .with_basic_nlg_mmp_table(&mmp)
                .with_expenses(&resolved)
                .with_commissions(&commissions)
                .with_loan_utilization_rate(0.6)
        };
        let suspension = PremiumSuspensionConfig {
            rates: vec![0.0, 0.1, 0.2, 0.05],
        };
        let bases: Vec<(&str, FlexibleAssumptions)> = vec![
            ("level", base()),
            ("short", base().with_max_months(30)),
            (
                "suspended",
                base().with_premium_suspension(suspension.clone()),
            ),
            (
                "prevented",
                base().with_lapse_prevention(LapsePreventionConfig {
                    max_annual_top_up: None,
                }),
            ),
            (
                "capped",
                base()
                    .with_premium_suspension(suspension.clone())
                    .with_lapse_prevention(LapsePreventionConfig {
                        max_annual_top_up: Some(300.0),
                    }),
            ),
            (
                "nlg_minimum",
                base().with_premium_strategy(PremiumStrategy::NlgMinimum),
            ),
            (
                "solve",
                base().with_premium_strategy(PremiumStrategy::SolveToMaturity),
            ),
            ("inflated", {
                let mut a = base().with_expenses(&inflated);
                a.alm_month = 7;
                a
            }),
        ];
        let valuation_assumptions = FlexibleAssumptions::new(&m, 0.04).with_nlg_schedule(&schedule);
        let inner = InnerLoopConfig {
            valuations: vec![InnerLoopValuation {
                basis_name: "stat".into(),
                assumptions: valuation_assumptions,
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            frequency: InnerLoopFrequency::Annual,
            stochastic: None,
        };

        let mut out = Vec::new();
        for (pname, product) in &products {
            let overrides = [
                PolicyOverrides {
                    face_amount: FACE,
                    annual_premium: product.target_premium,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                PolicyOverrides {
                    face_amount: 1.5 * FACE,
                    annual_premium: product.target_premium * 0.8,
                    premium_mode: Some(2),
                    minimum_monthly_premium: Some(90.0),
                },
            ];
            for (bname, a) in &bases {
                let r = engine.project_ul(product, a, 1_000.0);
                out.push(format!("UL {pname} {bname} {r:?}"));
                let r = engine.project_ul_with_reserves(product, a, 1_000.0, &inner);
                out.push(format!("ULR {pname} {bname} {r:?}"));
                for (i, o) in overrides.iter().enumerate() {
                    let r = engine.project_ul_with_overrides(product, o, a, 1_000.0);
                    out.push(format!("ULO {pname} {bname} {i} {r:?}"));
                    let r = engine
                        .project_ul_with_reserves_and_overrides(product, o, a, 1_000.0, &inner);
                    out.push(format!("ULRO {pname} {bname} {i} {r:?}"));
                    let r = engine.project_ul_for_solve(product, o, a);
                    out.push(format!("SOLVE {pname} {bname} {i} {r:?}"));
                }
            }
        }

        // The trace: beginning-of-period records and the outer-only
        // `lapse_prevention_top_up` leaf. `project_ul_for_solve` emits none.
        let mut traced_basis = base().with_lapse_prevention(LapsePreventionConfig {
            max_annual_top_up: Some(300.0),
        });
        traced_basis.policy_id = "P".into();
        let o = PolicyOverrides {
            face_amount: FACE,
            annual_premium: 150.0,
            premium_mode: None,
            minimum_monthly_premium: None,
        };
        let starved = &products[2].1;
        for kind in ["UL", "ULR", "ULO", "ULRO"] {
            let collector = TraceCollector::new(HashSet::from(["P".to_string()]));
            let traced = FlexibleProductEngine::new().with_trace_collector(collector.clone());
            let a = &traced_basis;
            let r = match kind {
                "UL" => traced.project_ul(starved, a, 1_000.0),
                "ULR" => traced.project_ul_with_reserves(starved, a, 1_000.0, &inner),
                "ULO" => traced.project_ul_with_overrides(starved, &o, a, 1_000.0),
                _ => traced.project_ul_with_reserves_and_overrides(starved, &o, a, 1_000.0, &inner),
            };
            out.push(format!(
                "TRACE {kind} {r:?} {:?}",
                collector.snapshot().get("P")
            ));
        }

        out
    }

    #[test]
    fn outer_march_loops_are_pinned() {
        // PR 1 (#451): strip the new default `realized_decrement` field so
        // master's unchanged pin proves zero movement under ExpectedFractional.
        let out = outer_renderings();
        let out: Vec<String> = out
            .iter()
            .map(|p| at_12_digits(p).replace(" realized_decrement: ExpectedFractional,", ""))
            .collect();
        let got = fingerprint(&out);
        println!(
            "outer_march_loops_are_pinned: {} renderings, {got:#018x}",
            out.len()
        );
        // One constant for the gate and the assert, so the parts print exactly
        // when the pin moves (`spec/ul-driver` REQ-105: the gate had kept an
        // old constant, so they printed on every passing run).
        const PINNED: u64 = 0x0f94_e252_9559_31e8;
        if got != PINNED || std::env::var_os("PIN_PARTS").is_some() {
            // One line per rendering, so a move can be diffed against
            // another host's output to see which renderings changed.
            // `PIN_PARTS=1` prints them on a passing host too.
            for p in &out {
                let label: Vec<&str> = p.split(' ').take(4).collect();
                println!(
                    "pin-part {} {:#018x}",
                    label.join(" "),
                    fingerprint(std::slice::from_ref(p))
                );
            }
        }
        // Re-pinned 2026-11-02 when `MonthlyPeriod` gained `premium_from_fund`
        // and `guaranteed_cash_value` (spec/iswl T-205), and 2026-11-03 when it
        // gained `premium_to_fund` and `uncollected_fund_charges` (spec/iswl
        // T-301): each time the rendering grew two zero fields. With them
        // stripped the hash was the previous constant exactly, so no value moved.
        // Again 2026-11-06 for par WL's five items and its `par_wl` detail
        // (spec/par-wl T-207): with the six stripped, both pins were the
        // previous constants exactly.
        // Again 2026-11-06 for the whole-life loan's six items and its
        // `policy_loan` detail (spec/policy-loans T-207): with the seven
        // stripped, both pins were the previous constants exactly.
        // Again 2026-11-07 for spec/ul-loans PR-1 (actuary's word). Removing
        // `loan_new_borrowing` / `loan_repayment` alone gave 0x4d91_02e9_16a6_625a,
        // the old rendering with the two stripped. The loan fixes then moved 50
        // renderings, all of the `loan` product (in-month overloan, gross
        // benefits with the loan beside them, pool-level fields) and none other.
        // Again 2026-11-07 for spec/ul-loans PR-2's settlement fix (actuary's
        // word): a loan larger than its benefit is released whole, the excess a
        // loss. Against PR-1's constant, 48 renderings moved, all of the `loan`
        // product, and none other.
        // Again 2026-11-20 when the row-model expense fork was retired (#322 B4)
        // and the `expenses()` fixture moved to `ExpenseCategory` (populating
        // `expenses_by_category` and using calendar-anchored inflation).
        // Again 2026-11-26 when `MaintainPolicyLoan` began adding
        // `loan_spread_diff * n` to `period.interest_credited` (so
        // `interest_credited` reflects two-pool loan crediting): 48 renderings
        // moved, all of the `loan` product, and none other.
        // Again 2026-12-02 (spec/va-rider-extensions Phase 2 & 3) when `MonthlyPeriod`
        // gained `gmab_fee`, `gmmb_fee`, `gmib_fee`, `gmab_topup`, `gmib_payment`,
        // and `av_released_at_maturity`: with those zero fields stripped, both pins
        // hash to the previous constants exactly. No value moved.
        // Again 2026-12-07 (#480 Item 3, decision `ul-outer-march-unify-and-batch-assumptions-480`)
        // when `project_ul_with_reserves`, `project_ul_with_overrides`, and
        // `project_ul_with_reserves_and_overrides` were unified onto `project_ul_outer`
        // (matching `project_ul`'s `product.maturity_age * 12`, `overloan: true`,
        // `NlgMinimum`, `SolveToMaturity`, `from_ul_product_with_face`, and `product_id`):
        // 0/72 `UL`, 0/144 `SOLVE`, 0/1 `TRACE UL`, and 0/1 `TRACE ULR` renderings moved;
        // 11/72 `ULR` renderings moved (`starved nlg_minimum`, `loan *` [8], `unfunded nlg_minimum`,
        // `unfunded solve`), plus `ULO`/`ULRO`/`TRACE ULO`/`TRACE ULRO` (which gained
        // `product_id`, `maturity_age`, `overloan`, `NlgMinimum`, and `SolveToMaturity`).
        assert_eq!(got, PINNED, "the outer-march loops moved");
    }

    /// Issue #480 Item 1: every UL expense column (`pct_account_value`, `pct_nar`,
    /// `pct_first_year_premium`, `per_policy`, `fy_extra`, `at_issue`, `per_thousand`,
    /// `pct_paid_premium`, `per_death`, `per_surrender`, `per_maturity`) and every
    /// commission column (`pct_premium_up_to_target`, `pct_premium_over_target`,
    /// `pct_paid_premium`, `pct_target_premium_once`) must scale strictly linearly
    /// with `bom.inforce` — verified on an awkward fractional in-force fixture
    /// (`inforce = 0.5` vs `inforce = 1.0`, positive BOM AV, premium > target).
    #[test]
    fn ul_expenses_and_commissions_scale_linearly_at_fractional_inforce() {
        use crate::expense_category::{ColumnSpecs, DurationRow, ExpenseCategory};

        let engine = FlexibleProductEngine::new();
        let m = mortality();
        let mut product = plain_product();
        product.target_premium = 2_000.0;
        product.maturity_age = 95;

        let make_cat = |name: &str, deferrable: bool, row: DurationRow| ExpenseCategory {
            name: name.into(),
            account: None,
            deferrable,
            columns: ColumnSpecs::default(),
            durations: vec![row],
            adjustments: vec![],
        };
        let resolved = ResolvedExpenses::from(&ExpenseComponentConfig {
            name: "fractional_inforce".into(),
            body: ExpensesConfig {
                component: None,
                categories: vec![
                    make_cat(
                        "per_policy",
                        false,
                        DurationRow {
                            from: 1,
                            per_policy: 120.0,
                            ..Default::default()
                        },
                    ),
                    make_cat(
                        "fy_extra",
                        true,
                        DurationRow {
                            from: 1,
                            fy_extra: 60.0,
                            ..Default::default()
                        },
                    ),
                    make_cat(
                        "at_issue",
                        true,
                        DurationRow {
                            from: 1,
                            at_issue: 250.0,
                            ..Default::default()
                        },
                    ),
                    make_cat(
                        "per_thousand",
                        false,
                        DurationRow {
                            from: 1,
                            per_thousand: 1.2,
                            ..Default::default()
                        },
                    ),
                    make_cat(
                        "pct_av",
                        false,
                        DurationRow {
                            from: 1,
                            pct_account_value: 0.012,
                            ..Default::default()
                        },
                    ),
                    make_cat(
                        "pct_nar",
                        false,
                        DurationRow {
                            from: 1,
                            pct_nar: 0.006,
                            ..Default::default()
                        },
                    ),
                    make_cat(
                        "pct_paid_prem",
                        false,
                        DurationRow {
                            from: 1,
                            pct_paid_premium: 0.03,
                            ..Default::default()
                        },
                    ),
                    make_cat(
                        "pct_fy_prem",
                        true,
                        DurationRow {
                            from: 1,
                            pct_first_year_premium: 0.04,
                            ..Default::default()
                        },
                    ),
                    make_cat(
                        "per_death",
                        false,
                        DurationRow {
                            from: 1,
                            per_death: 500.0,
                            ..Default::default()
                        },
                    ),
                    make_cat(
                        "per_surrender",
                        false,
                        DurationRow {
                            from: 1,
                            per_surrender: 100.0,
                            ..Default::default()
                        },
                    ),
                ],
            },
        });

        let commissions = vec![
            CommissionCategory {
                name: "up_to".into(),
                account: None,
                deferrable: true,
                durations: vec![CommissionDurationRow {
                    from: 1,
                    pct_premium_up_to_target: 0.50,
                    ..Default::default()
                }],
                adjustments: vec![],
            },
            CommissionCategory {
                name: "over".into(),
                account: None,
                deferrable: true,
                durations: vec![CommissionDurationRow {
                    from: 1,
                    pct_premium_over_target: 0.05,
                    ..Default::default()
                }],
                adjustments: vec![],
            },
            CommissionCategory {
                name: "paid".into(),
                account: None,
                deferrable: false,
                durations: vec![CommissionDurationRow {
                    from: 1,
                    pct_paid_premium: 0.02,
                    ..Default::default()
                }],
                adjustments: vec![],
            },
            CommissionCategory {
                name: "once".into(),
                account: None,
                deferrable: true,
                durations: vec![CommissionDurationRow {
                    from: 1,
                    pct_target_premium_once: 0.10,
                    ..Default::default()
                }],
                adjustments: vec![],
            },
        ];

        let lapse_rt = RateTableBuilder::new("flat_lapse")
            .add_dimension("Issue_Age", 0, 100)
            .add_dimension("Policy_Year", 1, 20)
            .build_with_fill(0.06)
            .unwrap();
        let lapse =
            actuarial_math::decrement::lapse::LapseTable::from_rate_table(&lapse_rt, "flat_lapse")
                .unwrap();

        let assumptions = FlexibleAssumptions::new(&m, 0.04)
            .with_lapse(&lapse)
            .with_expenses(&resolved)
            .with_commissions(&commissions);

        let overrides = PolicyOverrides {
            face_amount: FACE,
            annual_premium: product.target_premium,
            premium_mode: None,
            minimum_monthly_premium: None,
        };

        // Month 1 with positive BOM AV and premium (3,000) > target_premium (2,000)
        // so every single expense and commission column is non-zero simultaneously.
        let mut s_full = PolicyState::with_details(10_000.0, FACE, product.issue_age);
        s_full.inforce = 1.0;
        let mut s_half = PolicyState::with_details(10_000.0, FACE, product.issue_age);
        s_half.inforce = 0.5;

        let p_full = engine
            .run_cycle_with_overrides(&mut s_full, &product, &overrides, &assumptions, 3_000.0)
            .unwrap();
        let p_half = engine
            .run_cycle_with_overrides(&mut s_half, &product, &overrides, &assumptions, 3_000.0)
            .unwrap();

        for (name, &full_amt) in &p_full.expenses_by_category {
            let half_amt = p_half.expenses_by_category[name];
            assert!(
                full_amt > 0.0,
                "expense category '{name}' must be active in fixture"
            );
            assert!(
                (half_amt - 0.5 * full_amt).abs() < 1e-12,
                "expense '{name}' must scale linearly with inforce: full={full_amt}, half={half_amt}"
            );
        }
        // Closed-form checks for the previously unscaled expense columns at inforce = 0.5.
        assert!(
            (p_half.expenses_by_category["pct_av"] - 0.012 * (10_000.0 * 0.5) / 12.0).abs() < 1e-12
        );
        assert!(
            (p_half.expenses_by_category["pct_fy_prem"] - 0.04 * (3_000.0 * 0.5)).abs() < 1e-12
        );
        assert!((p_half.acquisition_expense - 0.5 * p_full.acquisition_expense).abs() < 1e-12);
        assert!((p_half.maintenance_expense - 0.5 * p_full.maintenance_expense).abs() < 1e-12);

        for (name, &full_amt) in &p_full.commissions_by_category {
            let half_amt = p_half.commissions_by_category[name];
            assert!(
                full_amt > 0.0,
                "commission category '{name}' must be active in fixture"
            );
            assert!(
                (half_amt - 0.5 * full_amt).abs() < 1e-12,
                "commission '{name}' must scale linearly with inforce: full={full_amt}, half={half_amt}"
            );
        }
        // Closed-form checks for the previously unscaled target_premium commission columns at inforce = 0.5:
        // `ApplyLapse` runs before `ApplyPremium` in `standard_ul_cycle`, so `p_half.premium` is
        // `3_000 * (0.5 * (1 - q_lapse))`, while pool target is `2_000 * 0.5 = 1_000`.
        assert!(
            (p_half.commissions_by_category["up_to"] - 0.50 * 1_000.0).abs() < 1e-12,
            "up_to={} premium={}",
            p_half.commissions_by_category["up_to"],
            p_half.premium
        );
        assert!(
            (p_half.commissions_by_category["over"] - 0.05 * (p_half.premium - 1_000.0)).abs()
                < 1e-12,
            "over={} premium={}",
            p_half.commissions_by_category["over"],
            p_half.premium
        );
        assert!(
            (p_half.commissions_by_category["paid"] - 0.02 * p_half.premium).abs() < 1e-12,
            "paid={} premium={}",
            p_half.commissions_by_category["paid"],
            p_half.premium
        );
        assert!(
            (p_half.commissions_by_category["once"] - 0.10 * 1_000.0).abs() < 1e-12,
            "once={} premium={}",
            p_half.commissions_by_category["once"],
            p_half.premium
        );

        // Renewal month (policy year 2, month 13) with fractional inforce = 0.5:
        // verify renewal `pct_account_value`, `pct_nar`, and `target_premium` commissions scale too.
        let mut s_ren_full = PolicyState::with_details(25_000.0, FACE, product.issue_age);
        s_ren_full.policy_month = 13;
        s_ren_full.attained_age_months = product.issue_age * 12 + 12;
        s_ren_full.inforce = 1.0;
        let mut s_ren_half = s_ren_full.clone();
        s_ren_half.inforce = 0.5;

        let ren_full = engine
            .run_cycle_with_overrides(&mut s_ren_full, &product, &overrides, &assumptions, 3_000.0)
            .unwrap();
        let ren_half = engine
            .run_cycle_with_overrides(&mut s_ren_half, &product, &overrides, &assumptions, 3_000.0)
            .unwrap();
        assert!(
            (ren_half.expenses_by_category["pct_av"]
                - 0.5 * ren_full.expenses_by_category["pct_av"])
                .abs()
                < 1e-12
        );
        assert!(
            (ren_half.expenses_by_category["pct_nar"]
                - 0.5 * ren_full.expenses_by_category["pct_nar"])
                .abs()
                < 1e-12
        );
        assert!(
            (ren_half.commissions_by_category["up_to"]
                - 0.5 * ren_full.commissions_by_category["up_to"])
                .abs()
                < 1e-12
        );
        assert!(
            (ren_half.commissions_by_category["over"]
                - 0.5 * ren_full.commissions_by_category["over"])
                .abs()
                < 1e-12
        );
    }

    /// Issue #480 Item 1: `[columns.per_maturity]` must fire on the maturity month
    /// (and remain 0.0 on all pre-maturity months) across BOTH `march()` (`project_ul`)
    /// and `run_cycle_with_context()` (`run_cycle`), scaled by surviving `eom_inforce`.
    #[test]
    fn ul_per_maturity_expense_books_on_maturity_month_across_march_and_run_cycle() {
        use crate::expense_category::{ColumnSpecs, DurationRow, ExpenseCategory};

        let engine = FlexibleProductEngine::new();
        let m = mortality();
        let mut product = plain_product();
        // Short 2-year horizon to maturity (issue_age = 40, maturity_age = 42 => 24 months).
        product.maturity_age = product.issue_age + 2;
        product.target_premium = 2_000.0;

        let per_mat_rate = 175.0;
        let resolved = ResolvedExpenses::from(&ExpenseComponentConfig {
            name: "maturity_test".into(),
            body: ExpensesConfig {
                component: None,
                categories: vec![ExpenseCategory {
                    name: "maturity_cost".into(),
                    account: None,
                    deferrable: false,
                    columns: ColumnSpecs::default(),
                    durations: vec![DurationRow {
                        from: 1,
                        per_maturity: per_mat_rate,
                        ..Default::default()
                    }],
                    adjustments: vec![],
                }],
            },
        });
        let assumptions = FlexibleAssumptions::new(&m, 0.04).with_expenses(&resolved);

        // 1. Standalone `project_ul` (`march.rs` path)
        let proj = engine.project_ul(&product, &assumptions, 2_000.0).unwrap();
        assert_eq!(proj.periods.len(), 24);
        for pre in &proj.periods[..23] {
            assert_eq!(pre.maturity_benefit, 0.0);
            assert_eq!(pre.expenses_by_category["maturity_cost"], 0.0);
            assert_eq!(pre.maintenance_expense, 0.0);
        }
        let last = proj.periods.last().unwrap();
        assert!(last.maturity_benefit > 0.0, "final month must mature");
        let expected_march = per_mat_rate * last.eom_inforce;
        assert!(expected_march > 0.0);
        assert!(
            (last.expenses_by_category["maturity_cost"] - expected_march).abs() < 1e-12,
            "march maturity expense mismatch: got {}, expected {expected_march}",
            last.expenses_by_category["maturity_cost"]
        );
        assert!((last.maintenance_expense - expected_march).abs() < 1e-12);

        // 2. Direct `run_cycle` (`run_cycle_with_context` path, also used by ALM) at inforce = 0.5
        let mut state = PolicyState::with_details(10_000.0, FACE, product.issue_age);
        state.policy_month = 24;
        state.attained_age_months = product.maturity_age * 12 - 1;
        state.inforce = 0.5;

        let overrides = PolicyOverrides {
            face_amount: FACE,
            annual_premium: product.target_premium,
            premium_mode: None,
            minimum_monthly_premium: None,
        };
        let period = engine
            .run_cycle_with_overrides(&mut state, &product, &overrides, &assumptions, 0.0)
            .unwrap();
        assert!(period.maturity_benefit > 0.0);
        let expected_cycle = per_mat_rate * period.eom_inforce;
        assert!(expected_cycle > 0.0);
        assert!(
            (period.expenses_by_category["maturity_cost"] - expected_cycle).abs() < 1e-12,
            "run_cycle maturity expense mismatch: got {}, expected {expected_cycle}",
            period.expenses_by_category["maturity_cost"]
        );
        assert!((period.maintenance_expense - expected_cycle).abs() < 1e-12);
    }

    /// Issue #480 Item 2: when §7702 GPT caps an incoming premium to `headroom`
    /// and refunds the excess, `PercentOfPremium` loads must be repriced on the
    /// retained `headroom` — never charged on the refunded excess premium.
    #[test]
    fn gpt_refund_reprices_percent_of_premium_loads_to_retained_headroom() {
        use crate::charges::{Charge, ChargeBasis, ChargeFrequency};
        use crate::tax7702::{TaxQualificationSpec, TaxQualificationTest};

        let engine = FlexibleProductEngine::new();
        let m = mortality();

        let mut product = UniversalLifeProduct::new("GPT_REPRICE", 40, FACE, 1_000.0);
        product.charges = vec![
            Charge::new("prem_load", 0.10)
                .with_basis(ChargeBasis::PercentOfPremium)
                .with_frequency(ChargeFrequency::PerPremium),
            Charge::new("admin", 10.0).with_frequency(ChargeFrequency::Monthly),
        ];
        product.tax_qualification = Some(TaxQualificationSpec {
            test: TaxQualificationTest::GPT,
            statutory_interest_rate: 0.04,
            mortality_basis: "2001_CSO".into(),
        });

        // GSP = 50 per $1,000 => $5,000 limit on $100,000 face; GLP = 5 per $1,000 => $500/yr.
        let gsp = RateTableBuilder::new("gsp")
            .add_dimension("Issue_Age", 40, 40)
            .build_with_fill(50.0)
            .unwrap();
        let glp = RateTableBuilder::new("glp")
            .add_dimension("Issue_Age", 40, 40)
            .build_with_fill(5.0)
            .unwrap();
        let assumptions = FlexibleAssumptions::new(&m, 0.04)
            .with_gpt_gsp_table(&gsp)
            .with_gpt_glp_table(&glp);
        let overrides = PolicyOverrides {
            face_amount: FACE,
            annual_premium: 1_000.0,
            premium_mode: None,
            minimum_monthly_premium: None,
        };

        // Case 1: Partial refund (requested $8,000 > $5,000 headroom => retain $5,000, refund $3,000)
        // at fractional inforce = 0.5.
        let mut state = PolicyState::from_ul_product(&product, 0.0);
        state.tax_qualification_state = Some(crate::tax7702::TaxQualificationState::new());
        state.inforce = 0.5;
        let period = engine
            .run_cycle_with_overrides(&mut state, &product, &overrides, &assumptions, 8_000.0)
            .unwrap();
        assert!((period.premium - 5_000.0 * 0.5).abs() < 1e-12);
        assert!((period.premium_refund - 3_000.0 * 0.5).abs() < 1e-12);
        let expected_charges = (0.10 * 5_000.0 + 10.0) * 0.5;
        assert!(
            (period.expense_charges - expected_charges).abs() < 1e-12,
            "GPT cap must reprice PercentOfPremium load to headroom: got {}, expected {expected_charges}",
            period.expense_charges
        );

        // Case 2: Full refund (cumulative premiums already at $5,000 => headroom = 0, refund all $2,000).
        let period2 = engine
            .run_cycle_with_overrides(&mut state, &product, &overrides, &assumptions, 2_000.0)
            .unwrap();
        assert_eq!(period2.premium, 0.0);
        assert!((period2.premium_refund - 2_000.0 * period2.bom_inforce).abs() < 1e-12);
        let expected_charges2 = 10.0 * period2.bom_inforce;
        assert!(
            (period2.expense_charges - expected_charges2).abs() < 1e-12,
            "full GPT refund must charge zero premium load: got {}, expected {expected_charges2}",
            period2.expense_charges
        );
    }

    /// Issue #480 Item 3: all four outer-march entry points (`project_ul`,
    /// `project_ul_with_reserves`, `project_ul_with_overrides`, and
    /// `project_ul_with_reserves_and_overrides`) must produce identical cash flows,
    /// `termination_reason`, `product_id`, and `solved_premium` across IUL buckets,
    /// custom `maturity_age`, `NlgMinimum`, and `SolveToMaturity`.
    #[test]
    fn outer_march_variants_agree_on_iul_buckets_maturity_nlg_and_solve() {
        use crate::fund_bucket::{
            ChargeDeductionStrategy, EligibleValueMethod, IndexSegmentConfig,
        };
        use crate::product::IndexedCrediting;

        let engine = FlexibleProductEngine::new();
        let m = mortality();
        let inner = InnerLoopConfig {
            valuations: vec![],
            frequency: InnerLoopFrequency::Annual,
            stochastic: None,
        };

        // 1. IUL product with buckets + custom short maturity_age (42 => 24 months):
        //    proves override variants preserve IUL buckets and honor `product.maturity_age`.
        let mut iul =
            UniversalLifeProduct::new("IUL_UNIFY", 40, FACE, 2_400.0).with_maturity_age(42);
        iul.indexed_crediting = Some(IndexedCrediting {
            holding_rate_annual: 0.03,
            buy_in_delay_months: 0,
            charge_strategy: ChargeDeductionStrategy::FixedFirst,
            strategies: vec![(
                IndexSegmentConfig {
                    term_months: 12,
                    cap: 0.10,
                    par_rate: 1.0,
                    floor: 0.0,
                    index_id: "SP500".into(),
                    buy_in_delay_months: 0,
                    eligible_value_method: EligibleValueMethod::default(),
                },
                1.0,
            )],
            index_map: std::collections::HashMap::new(),
        });
        let overrides = PolicyOverrides {
            face_amount: FACE,
            annual_premium: iul.target_premium,
            premium_mode: None,
            minimum_monthly_premium: None,
        };
        let a_level = FlexibleAssumptions::new(&m, 0.04);

        let p_ul = engine.project_ul(&iul, &a_level, 2_400.0).unwrap();
        let p_ulr = engine
            .project_ul_with_reserves(&iul, &a_level, 2_400.0, &inner)
            .unwrap();
        let p_ulo = engine
            .project_ul_with_overrides(&iul, &overrides, &a_level, 2_400.0)
            .unwrap();
        let p_ulro = engine
            .project_ul_with_reserves_and_overrides(&iul, &overrides, &a_level, 2_400.0, &inner)
            .unwrap();

        assert_eq!(p_ul.periods.len(), 24, "must mature at age 42 (24 months)");
        for other in [&p_ulr, &p_ulo, &p_ulro] {
            assert_eq!(other.product_id, p_ul.product_id);
            assert_eq!(other.termination_reason, p_ul.termination_reason);
            assert_eq!(other.periods.len(), p_ul.periods.len());
            for (a, b) in p_ul.periods.iter().zip(&other.periods) {
                assert_eq!(a.eom_account_value.to_bits(), b.eom_account_value.to_bits());
                assert_eq!(a.maturity_benefit.to_bits(), b.maturity_benefit.to_bits());
                assert_eq!(a.interest_credited.to_bits(), b.interest_credited.to_bits());
            }
        }

        // 2. SolveToMaturity on unfunded product (target_premium = 0.0):
        //    all four variants must solve and record identical `solved_premium`.
        iul.indexed_crediting = None;
        iul.target_premium = 0.0;
        let zero_overrides = PolicyOverrides {
            face_amount: FACE,
            annual_premium: 0.0,
            premium_mode: None,
            minimum_monthly_premium: None,
        };
        let a_solve = FlexibleAssumptions::new(&m, 0.04)
            .with_premium_strategy(PremiumStrategy::SolveToMaturity);
        let s_ul = engine.project_ul(&iul, &a_solve, 0.0).unwrap();
        let s_ulr = engine
            .project_ul_with_reserves(&iul, &a_solve, 0.0, &inner)
            .unwrap();
        let s_ulo = engine
            .project_ul_with_overrides(&iul, &zero_overrides, &a_solve, 0.0)
            .unwrap();
        let s_ulro = engine
            .project_ul_with_reserves_and_overrides(&iul, &zero_overrides, &a_solve, 0.0, &inner)
            .unwrap();
        assert!(s_ul.solved_premium.is_some_and(|p| p > 0.0));
        for other in [&s_ulr, &s_ulo, &s_ulro] {
            assert_eq!(other.solved_premium, s_ul.solved_premium);
            assert_eq!(other.periods.len(), s_ul.periods.len());
            assert_eq!(
                other.periods.last().unwrap().eom_account_value.to_bits(),
                s_ul.periods.last().unwrap().eom_account_value.to_bits()
            );
        }
    }

    /// Issue #480 Item 3: `SolveToMaturity` projection errors must propagate as `Err(...)`
    /// rather than being swallowed and silently defaulting to `$0` premium.
    #[test]
    fn solve_to_maturity_propagates_projection_errors_instead_of_zero_fallback() {
        let engine = FlexibleProductEngine::new();
        let m = mortality(); // 50 policy years
        // Unfunded product maturing at age 100 (60 policy years > 50-year table) so
        // `solve_to_maturity_premium` fails during trial projection.
        let mut past_table = plain_product();
        past_table.target_premium = 0.0;
        past_table.maturity_age = 100;

        let a_solve = FlexibleAssumptions::new(&m, 0.04)
            .with_premium_strategy(PremiumStrategy::SolveToMaturity);
        let overrides = PolicyOverrides {
            face_amount: FACE,
            annual_premium: 0.0,
            premium_mode: None,
            minimum_monthly_premium: None,
        };

        assert!(
            engine.project_ul(&past_table, &a_solve, 0.0).is_err(),
            "project_ul must propagate SolveToMaturity errors instead of falling back to $0"
        );
        assert!(
            engine
                .project_ul_with_overrides(&past_table, &overrides, &a_solve, 0.0)
                .is_err(),
            "project_ul_with_overrides must propagate SolveToMaturity errors instead of falling back to $0"
        );
    }
}
