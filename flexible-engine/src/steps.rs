//! The UL month's step bodies, one function per `CycleStep` (`spec/ul-driver`
//! D-7). `execute_step` dispatches to them in the product's named cycle. The
//! decrement steps take their counts from the kernel's primitive,
//! `conventions::decrement`, which the policy-month driver's families share
//! (D-15).

use super::charges::{banded_coi_charge, calculate_total_charges, tiered_coi_charge};
use super::context::CycleContext;
use super::fund_bucket;
use super::loans::{self, LoanState};
use super::nlg::NlgType;
use super::output::{LoanPeriodDetail, MonthlyPeriod};
use super::product::UniversalLifeProduct;
use super::product_config;
use super::state::PolicyState;
use super::types::DeathBenefitOption;
use actuarial_math::error::{ActuarialError, ActuarialResult};
use actuarial_math::policy_month::conventions::decrement;

use super::engine::FlexibleProductEngine;

impl FlexibleProductEngine {
    /// `CycleStep::EnforceTaxLimits`.
    #[inline]
    pub(crate) fn step_enforce_tax_limits(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        product: &UniversalLifeProduct,
    ) {
        let requested_premium = context.premium_amount;
        if let (Some(tq), Some(spec)) = (
            state.tax_qualification_state.as_mut(),
            product.tax_qualification.as_ref(),
        ) {
            use crate::tax7702::TaxQualificationTest;
            // `context.death_benefit` isn't set until the later
            // `CalculateDeathBenefit` step, so use the specified
            // amount carried on state (updated by CVAT bumps in
            // prior months when applicable).
            let effective_db = state.death_benefit;
            match spec.test {
                TaxQualificationTest::GPT => {
                    let gsp = context.gpt_gsp_rate * (effective_db / 1000.0);
                    let annual_glp = context.gpt_glp_rate * (effective_db / 1000.0);
                    tq.gsp = gsp;
                    tq.annual_glp = annual_glp;
                    if context.policy_month == 1 {
                        tq.cumulative_glp_limit = annual_glp;
                    } else if (context.policy_month - 1).is_multiple_of(12) {
                        tq.cumulative_glp_limit += annual_glp;
                    }

                    let gpt_limit = gsp.max(tq.cumulative_glp_limit);
                    let headroom = (gpt_limit - state.cumulative_premiums).max(0.0);
                    if requested_premium > headroom {
                        let refund = requested_premium - headroom;
                        // Reprice premium-dependent charges (`PercentOfPremium` loads)
                        // against the retained `headroom` so refunded excess premium
                        // is not charged a premium load in `DeductExpenseCharges`.
                        context.reprice_for_premium(product, state, headroom);
                        period.premium_refund = refund * state.inforce;
                    }
                }
                TaxQualificationTest::CVAT => {
                    let nsp_rate = context.cvat_nsp_rate;
                    if nsp_rate > 0.0 {
                        let projected_cv = (state.account_value + context.premium_amount).max(0.0);
                        let required_db = projected_cv * 1000.0 / nsp_rate;
                        if required_db > state.death_benefit {
                            let increase = required_db - state.death_benefit;
                            state.death_benefit = required_db;
                            period.cvat_db_increase = increase;
                        }
                    }
                }
            }
        }
        // Every `trace_*` emitter below is guarded on `self.trace`
        // rather than relying on its own internal early return. The
        // emitters already no-op when there is no collector
        // (`trace_policy_id` returns `None`), so this is behaviour-
        // preserving; what it removes is the call and argument setup
        // on the untraced path. The inner loop runs with
        // `trace: None` and executes ~20 of these per policy-month,
        // so the saving is measurable there (-7% on
        // `inner_loop_pv_bench`) even though it is lost in the noise
        // on full illustrations. Do not remove these guards.
        if self.trace.is_some() {
            self.trace_enforce_tax_limits(context, state, period, product, requested_premium);
        }
    }

    /// `CycleStep::ApplyPremium`.
    #[inline]
    pub(crate) fn step_apply_premium(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        _product: &UniversalLifeProduct,
    ) {
        // The premium first collects uncollectable charges — one pot,
        // max(−AV, 0) — and only the rest funds this month's charges
        // (actuary, 2026-09-29/30).
        let owed = (-state.account_value).max(0.0);
        let caught_up = context.premium_amount.min(owed);
        if caught_up > 0.0 {
            period.uncollectable_charges_collected = caught_up * state.inforce;
        }
        context.charge_funds += context.premium_amount - caught_up;
        if let Some(ref mut buckets) = state.buckets {
            // A bucketed fund carries what it owes as a deficit beside
            // the buckets (which cannot go negative): the premium
            // repays it before any of it reaches a bucket.
            let into_buckets = context.premium_amount - caught_up;
            state.bucket_deficit -= caught_up;
            // new-money-crediting: when configured, a deposit starts its
            // own vintage cohort at this month's locked new-money rate
            // (rolling to the portfolio holding at expiry) instead of
            // landing in the fixed holding. Otherwise the deposit flows to
            // the fixed holding (+ index buy-in tracking) as today.
            match context.new_money {
                Some(nm) if into_buckets > 0.0 => {
                    buckets.deposit_new_money(
                        into_buckets,
                        nm.rate_annual,
                        context.policy_month,
                        nm.guarantee_months,
                    );
                }
                _ => {
                    buckets.apply_premium(into_buckets);
                    if into_buckets > 0.0 {
                        buckets.record_pending_buy_in(context.policy_month, into_buckets);
                    }
                }
            }
            state.cumulative_premiums += context.premium_amount;
            state.tax_basis += context.premium_amount;
            state.sync_from_buckets();
        } else {
            state.apply_premium(context.premium_amount);
        }
        // Basic guarantee: accumulate this month's premium against
        // its Minimum Monthly Premium while inside the period.
        if let Some(ref mut basic) = state.basic_nlg {
            basic.in_period = context.policy_month <= basic.period_months;
            if basic.in_period {
                basic.required += basic.minimum_monthly_premium;
                basic.credited += context.premium_amount;
            }
        }
        period.premium = context.premium_amount * state.inforce; // pool-level
        // Premium-suspension surfacing (PR-3): 1 − paying_fraction. Neutral
        // 0.0 for loops/policies without suspension (context default 1.0).
        period.premium_suspended_share = 1.0 - context.premium_suspension_factor;
        if self.trace.is_some() {
            self.trace_apply_premium(context, state, period);
        }
    }

    /// `CycleStep::EvaluateNoLapseGuarantee`.
    #[inline]
    pub(crate) fn step_evaluate_no_lapse_guarantee(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        product: &UniversalLifeProduct,
    ) {
        if let Some(ref nlg_spec) = product.nlg
            && nlg_spec.enabled
            && nlg_spec
                .guarantee_months
                .is_some_and(|m| context.policy_month > m)
        {
            // The guarantee period is over: no test, no protection.
            state.nlg_active = false;
            period.nlg_active = false;
        } else if let Some(ref nlg_spec) = product.nlg
            && nlg_spec.enabled
        {
            let policy_year = context.policy_year;
            let use_premium_funding = match &nlg_spec.nlg_type {
                NlgType::PremiumFunding => true,
                NlgType::ShadowAccount => false,
                NlgType::Hybrid { early_years } => policy_year <= *early_years,
            };

            if use_premium_funding {
                // === Premium funding test ===
                let should_test = match nlg_spec.test_frequency {
                    product_config::NlgTestFrequency::Monthly => true,
                    product_config::NlgTestFrequency::PremiumDate => context.premium_amount > 0.0,
                };

                let monthly_rate = if nlg_spec.accumulate_with_interest {
                    nlg_spec.accumulation_rate_monthly
                } else {
                    0.0
                };
                state.nlg_accumulated_value =
                    state.nlg_accumulated_value * (1.0 + monthly_rate) + context.premium_amount;

                if should_test {
                    let threshold = context.nlg_required_threshold;
                    let passes = state.nlg_accumulated_value >= threshold;
                    if passes {
                        if nlg_spec.catch_up_allowed || !state.nlg_ever_failed {
                            state.nlg_active = true;
                        }
                    } else {
                        state.nlg_active = false;
                        state.nlg_ever_failed = true;
                    }
                }
            } else if let Some(ref cg_spec) = nlg_spec.cg_buckets {
                // === CG bucket system test ===
                if let Some(ref mut cg) = state.cg_bucket_state {
                    let premium = context.premium_amount;
                    let target = product.target_premium / product.premium_mode as f64;

                    // Capture BOY state for audit
                    let bom_cg1 = cg.cg1;
                    let bom_cg2 = cg.cg2;
                    let bom_cg3 = cg.cg3;

                    // 1. Compute net premium (after CG premium expense charge)
                    let pct = if premium <= target {
                        cg_spec.premium_expense_pct_to_target
                    } else {
                        let to_target_charge = target * cg_spec.premium_expense_pct_to_target;
                        let over_target_charge =
                            (premium - target) * cg_spec.premium_expense_pct_over_target;
                        (to_target_charge + over_target_charge) / premium
                    };
                    let net_premium = premium * (1.0 - pct);

                    // 2. Route net premium to the right bucket
                    let target = cg.premium_routing_target(policy_year);
                    cg.route_premium(net_premium, policy_year);

                    // 3. Deduct monthly charges via waterfall
                    let admin_fee = cg_spec.monthly_admin_fee;
                    let expense_applied = policy_year <= cg_spec.expense_charge_duration_years;
                    let expense_charge = if expense_applied {
                        cg_spec.monthly_expense_charge
                    } else {
                        0.0
                    };

                    // Track per-bucket waterfall for audit
                    let mut total_from_cg3 = 0.0;
                    let mut total_from_cg2 = 0.0;
                    let mut total_from_cg1 = 0.0;

                    if context.audit {
                        let (f3, f2, f1, _) = cg.deduct_charge_detailed(admin_fee);
                        total_from_cg3 += f3;
                        total_from_cg2 += f2;
                        total_from_cg1 += f1;
                        if expense_applied {
                            let (f3, f2, f1, _) = cg.deduct_charge_detailed(expense_charge);
                            total_from_cg3 += f3;
                            total_from_cg2 += f2;
                            total_from_cg1 += f1;
                        }
                    } else {
                        cg.deduct_charge(admin_fee);
                        if expense_applied {
                            cg.deduct_charge(expense_charge);
                        }
                    }

                    // 3b. Annual policy fee (deducted once per policy year via the
                    // CG waterfall, in the configured month). Silent no-op when
                    // annual_charge is 0 or annual_charge_month is outside 1..=12.
                    let month_in_year = ((state.policy_month.saturating_sub(1)) % 12) + 1;
                    let annual_charge = if cg_spec.annual_charge > 0.0
                        && cg_spec.annual_charge_month >= 1
                        && cg_spec.annual_charge_month <= 12
                        && month_in_year == cg_spec.annual_charge_month
                    {
                        cg_spec.annual_charge
                    } else {
                        0.0
                    };
                    if annual_charge > 0.0 {
                        if context.audit {
                            let (f3, f2, f1, _) = cg.deduct_charge_detailed(annual_charge);
                            total_from_cg3 += f3;
                            total_from_cg2 += f2;
                            total_from_cg1 += f1;
                        } else {
                            cg.deduct_charge(annual_charge);
                        }
                    }

                    // 4. Deduct CG COI (NAAR based on CG values)
                    let cg_db = context
                        .face_amount
                        .max(cg.total() * context.corridor_factor);
                    let cg_naar =
                        (cg_db / cg_spec.db_discount_factor - cg.total().max(0.0)).max(0.0);
                    let cg_coi = (cg_naar / 1000.0) * context.cg_coi_rate;

                    // Determine which COI table was used (set in build_cycle_context)
                    let coi_table_used = if bom_cg3.abs() < 1e-10 { "A" } else { "B" };

                    if context.audit {
                        let (f3, f2, f1, _) = cg.deduct_charge_detailed(cg_coi);
                        total_from_cg3 += f3;
                        total_from_cg2 += f2;
                        total_from_cg1 += f1;
                    } else {
                        cg.deduct_charge(cg_coi);
                    }

                    // 5. Credit interest per bucket (capture amounts for audit)
                    let cg1_interest = (cg.cg1 * cg_spec.cg1_rate_monthly).max(0.0);
                    let cg2_interest = (cg.cg2 * cg_spec.cg2_rate_monthly).max(0.0);
                    let cg3_interest = (cg.cg3 * cg_spec.cg3_rate_monthly).max(0.0);
                    cg.credit_interest(
                        cg_spec.cg1_rate_monthly,
                        cg_spec.cg2_rate_monthly,
                        cg_spec.cg3_rate_monthly,
                    );

                    // 6. Record anniversary state (for premium routing)
                    if state.policy_month > 1 && (state.policy_month - 1).is_multiple_of(12) {
                        cg.record_anniversary();
                    }

                    // 7. NLG test: only at premium payment dates
                    let is_premium_date = context.premium_amount > 0.0;
                    let nlg_test_performed = is_premium_date;
                    let mut nlg_test_passed = true;
                    if is_premium_date && cg.total() < 0.0 {
                        state.nlg_active = false;
                        state.nlg_ever_failed = true;
                        nlg_test_passed = false;
                    } else if cg.total() >= 0.0
                        && (nlg_spec.catch_up_allowed || !state.nlg_ever_failed)
                    {
                        state.nlg_active = true;
                    }

                    // Report CG bucket values as shadow_account_values (only when
                    // the period is kept or audited; PvCollector/SolveCollector drop it).
                    if context.record_period_detail {
                        period.shadow_account_values = vec![cg.cg1, cg.cg2, cg.cg3];
                    }

                    // Audit: populate CG detail
                    if context.audit {
                        use super::nlg::CgBucketPeriodDetail;
                        let total_charges = admin_fee + expense_charge + annual_charge + cg_coi;
                        period.cg_detail = Some(Box::new(CgBucketPeriodDetail {
                            bom_cg1,
                            bom_cg2,
                            bom_cg3,
                            bom_cg_total: bom_cg1 + bom_cg2 + bom_cg3,
                            gross_premium: premium,
                            net_premium,
                            premium_routed_to: target.to_string(),
                            admin_fee,
                            expense_charge,
                            coi_table_used: coi_table_used.to_string(),
                            cg_coi_rate: context.cg_coi_rate,
                            cg_naar,
                            cg_coi_charge: cg_coi,
                            total_charges,
                            charges_from_cg3: total_from_cg3,
                            charges_from_cg2: total_from_cg2,
                            charges_from_cg1: total_from_cg1,
                            cg1_interest,
                            cg2_interest,
                            cg3_interest,
                            annual_charge,
                            eom_cg1: cg.cg1,
                            eom_cg2: cg.cg2,
                            eom_cg3: cg.cg3,
                            eom_cg_total: cg.total(),
                            nlg_test_performed,
                            nlg_test_passed,
                        }));
                    }
                }
            } else {
                // === Flat shadow account test ===
                // Run mini-cycle for each shadow account in lockstep.
                let mut all_passing = true;
                for (i, shadow_spec) in nlg_spec.shadow_accounts.iter().enumerate() {
                    if let Some(shadow_state) = state.shadow_account_states.get_mut(i) {
                        // 1. Apply same premium as main account
                        shadow_state.account_value += context.premium_amount;

                        // 2. Deduct shadow charges
                        let shadow_charges = calculate_total_charges(
                            &shadow_spec.charges,
                            state.policy_month,
                            policy_year,
                            context.premium_amount,
                            context.face_amount,
                            shadow_state.account_value,
                            context.basis,
                        );
                        shadow_state.account_value -= shadow_charges;

                        // 3. Deduct shadow COI (NAAR based on face amount)
                        let shadow_coi_rate =
                            context.shadow_coi_rates.get(i).copied().unwrap_or(0.0);
                        let shadow_naar = (context.face_amount
                            / (1.0 + context.guaranteed_rate_monthly)
                            - shadow_state.account_value.max(0.0))
                        .max(0.0);
                        let shadow_coi = (shadow_naar / 1000.0) * shadow_coi_rate;
                        shadow_state.account_value -= shadow_coi;

                        // 4. Credit shadow interest (duration-graded, pre-computed on context)
                        let monthly_rate =
                            context.shadow_interest_rates.get(i).copied().unwrap_or(0.0);
                        let interest = (shadow_state.account_value * monthly_rate).max(0.0);
                        shadow_state.account_value += interest;

                        // 5. Check shadow AV
                        if shadow_state.account_value < 0.0 {
                            shadow_state.consecutive_negative_months += 1;
                            if shadow_state.consecutive_negative_months
                                > shadow_spec.grace_period_months
                            {
                                shadow_state.passing = false;
                                all_passing = false;
                            }
                        } else {
                            shadow_state.consecutive_negative_months = 0;
                            shadow_state.passing = true;
                        }
                    }
                }

                // NLG active only if ALL shadow accounts pass
                if all_passing {
                    if nlg_spec.catch_up_allowed || !state.nlg_ever_failed {
                        state.nlg_active = true;
                    }
                } else {
                    state.nlg_active = false;
                    state.nlg_ever_failed = true;
                }
            }

            // Report shadow values (if not already set by CG bucket branch)
            if context.record_period_detail && period.shadow_account_values.is_empty() {
                period.shadow_account_values = state
                    .shadow_account_states
                    .iter()
                    .map(|s| s.account_value)
                    .collect();
            }
            period.nlg_active = state.nlg_active;
        }
        if self.trace.is_some() {
            self.trace_evaluate_nlg(context, state, period, product);
        }
    }

    /// `CycleStep::CalculateDeathBenefit`.
    #[inline]
    pub(crate) fn step_calculate_death_benefit(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        _product: &UniversalLifeProduct,
    ) {
        // Compute DB from current AV and write to context
        let db = context.db_option.calculate_death_benefit(
            context.face_amount,
            state.account_value,
            state.cumulative_premiums,
            context.corridor_factor,
        );
        context.death_benefit = db;
        state.death_benefit = db;
        period.death_benefit = db;
        if self.trace.is_some() {
            self.trace_calculate_death_benefit(context, state, period);
        }
    }

    /// `CycleStep::CalculateNAAR`.
    #[inline]
    pub(crate) fn step_calculate_n_a_a_r(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        _product: &UniversalLifeProduct,
    ) {
        // NAAR: discount DB by guaranteed rate, subtract AV floored at zero.
        // Reads death_benefit from context (must follow CalculateDeathBenefit).
        context.net_amount_at_risk = (context.death_benefit
            / (1.0 + context.guaranteed_rate_monthly)
            - state.account_value.max(0.0))
        .max(0.0);
        if self.trace.is_some() {
            self.trace_calculate_naar(context, state, period);
        }
    }

    /// `CycleStep::DeductCOI`.
    #[inline]
    pub(crate) fn step_deduct_c_o_i(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        product: &UniversalLifeProduct,
    ) {
        // Reads net_amount_at_risk from context (must follow CalculateNAAR).
        // When tiered COI is configured, use the marginal-bracket formula.
        // When banded COI is configured, select one band and apply its
        // single rate to the full NAAR. Otherwise fall through to the
        // flat formula unchanged. (Tiered and banded are mutually
        // exclusive — enforced at product build time.)
        let coi_charge = if let Some(ref spec) = product.tiered_coi {
            tiered_coi_charge(context.net_amount_at_risk, spec, context.coi_rate)
        } else if let Some(ref spec) = product.banded_coi {
            banded_coi_charge(
                context.net_amount_at_risk,
                spec,
                context.coi_rate,
                context.banded_coi_rates_slice(),
            )
        } else {
            context.calculate_coi_charge()
        };
        let collected = if let Some(ref mut buckets) = state.buckets {
            // The buckets yield only what they hold; the rest is not
            // carried (they cannot go negative).
            let collected = buckets.deduct_charge(coi_charge);
            // What the buckets cannot pay becomes the deficit, so the
            // account value goes negative like any other UL fund.
            state.bucket_deficit += coi_charge - collected;
            state.sync_from_buckets();
            collected
        } else {
            state.deduct_charge(coi_charge);
            let collected = coi_charge.min(context.charge_funds);
            context.charge_funds -= collected;
            collected
        };
        period.coi_charge = coi_charge * state.inforce; // pool-level
        if collected < coi_charge {
            period.coi_charge_shortfall += (coi_charge - collected) * state.inforce;
        }
        if self.trace.is_some() {
            self.trace_deduct_coi(context, state, period, product);
        }
    }

    /// `CycleStep::DeductExpenseCharges`.
    #[inline]
    pub(crate) fn step_deduct_expense_charges(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        _product: &UniversalLifeProduct,
    ) {
        let expense = context.expense_charge;
        let collected = if let Some(ref mut buckets) = state.buckets {
            let collected = buckets.deduct_charge(expense);
            state.bucket_deficit += expense - collected;
            state.sync_from_buckets();
            collected
        } else {
            state.deduct_charge(expense);
            let collected = expense.min(context.charge_funds);
            context.charge_funds -= collected;
            collected
        };
        period.expense_charges = expense * state.inforce;
        if collected < expense {
            period.expense_charges_shortfall += (expense - collected) * state.inforce;
        }
        // pool-level
        if self.trace.is_some() {
            self.trace_deduct_expense_charges(context, state, period);
        }
    }

    /// `CycleStep::DeductSurrenderCharges`.
    #[inline]
    pub(crate) fn step_deduct_surrender_charges(
        &self,
        _state: &mut PolicyState,
        _context: &mut CycleContext,
        _period: &mut MonthlyPeriod,
        _product: &UniversalLifeProduct,
    ) {
        // Surrender charges applied on surrender, not monthly
        // This step is for partial surrender (future enhancement)
    }

    /// `CycleStep::CreditInterest`.
    #[inline]
    pub(crate) fn step_credit_interest(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        _product: &UniversalLifeProduct,
    ) {
        if let Some(ref mut buckets) = state.buckets {
            // new-money-crediting: the fixed (portfolio) holding tracks the
            // per-month portfolio credited rate when new-money crediting is
            // on. Update the stored annual rate unconditionally (read by the
            // loan spread differential, inner-loop snapshots, and tracing) and
            // seed the rate cache with `context.credited_rate` to avoid a
            // `powf(1/12)` round-trip.
            let fixed_monthly_override = if context.new_money.is_some() {
                let annual = (1.0 + context.credited_rate).powi(12) - 1.0;
                buckets.set_fixed_holding_rate_with_monthly(annual, context.credited_rate);
                Some(context.credited_rate)
            } else {
                None
            };
            let bucket_assumptions = context.bucket_assumptions.as_ref();
            let default_ba = fund_bucket::BucketAssumptions::default();
            let ba = bucket_assumptions.unwrap_or(&default_ba);
            let interest = buckets.credit_all_with_fixed_rate(
                context.policy_month,
                ba,
                fixed_monthly_override,
            );
            state.sync_from_buckets();
            period.interest_credited = interest * state.inforce;
        } else {
            let interest = (state.account_value * context.credited_rate).max(0.0);
            state.credit_interest(context.credited_rate);
            period.interest_credited = interest * state.inforce; // pool-level
        }
        if self.trace.is_some() {
            self.trace_credit_interest(context, state, period);
        }
    }

    /// `CycleStep::ApplyMortality`.
    #[inline]
    pub(crate) fn step_apply_mortality(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        _product: &UniversalLifeProduct,
    ) -> ActuarialResult<()> {
        let rate = context.mortality_rate;
        let (dying, survivors) = match context.decrement_draw {
            None => decrement(state.inforce, rate),
            Some(draws) => {
                if !state.inforce.is_finite() || !rate.is_finite() || !draws.mortality.is_finite() {
                    return Err(ActuarialError::Validation(format!(
                        "non-finite mortality decrement inputs (inforce={}, rate={rate}, draw={}) at month {}",
                        state.inforce, draws.mortality, context.policy_month
                    )));
                }
                let (dying, survivors) = actuarial_math::policy_month::decrement_stochastic(
                    state.inforce,
                    rate,
                    draws.mortality,
                );
                if !dying.is_finite() || !survivors.is_finite() {
                    return Err(ActuarialError::Validation(format!(
                        "non-finite mortality decrement outcome at month {}",
                        context.policy_month
                    )));
                }
                if dying > 0.0 {
                    period.realized_decrement =
                        actuarial_math::policy_month::RealizedDecrement::Died;
                }
                (dying, survivors)
            }
        };
        self.book_mortality(state, context, period, rate, dying, survivors);
        Ok(())
    }

    /// The month's deaths, `dying` of them at the monthly `rate`, leaving
    /// `survivors` in force: `ApplyMortality`'s booking.
    #[inline]
    pub(crate) fn book_mortality(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        rate: f64,
        dying: f64,
        survivors: f64,
    ) {
        // Uses death_benefit from context
        period.death_benefit = context.death_benefit;
        period.death_claims = dying * context.death_benefit;
        period.av_released_at_death = dying * state.fund();
        // The loan the claim settles, beside the gross claim (REQ-301).
        if state.loan_state.is_some() {
            let (released, loss) = loans::settle(state.loan_owed(), context.death_benefit);
            period.loan_released_at_death += dying * released;
            period.loan_loss += dying * loss;
        }
        period.mortality_rate = rate;
        state.inforce = survivors;
        if self.trace.is_some() {
            self.trace_apply_mortality(context, state, period);
        }
    }

    /// `CycleStep::ApplyLapse`.
    #[inline]
    pub(crate) fn step_apply_lapse(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        _product: &UniversalLifeProduct,
    ) -> ActuarialResult<()> {
        // If NLG is active, override lapse rate to zero — policy cannot lapse
        let effective_lapse_rate = if state.nlg_active {
            0.0
        } else {
            context.lapse_rate
        };
        let (lapsing, survivors) = match context.decrement_draw {
            None => decrement(state.inforce, effective_lapse_rate),
            Some(draws) => {
                if !state.inforce.is_finite()
                    || !effective_lapse_rate.is_finite()
                    || !draws.lapse.is_finite()
                {
                    return Err(ActuarialError::Validation(format!(
                        "non-finite lapse decrement inputs (inforce={}, rate={effective_lapse_rate}, draw={}) at month {}",
                        state.inforce, draws.lapse, context.policy_month
                    )));
                }
                let (lapsing, survivors) = actuarial_math::policy_month::decrement_stochastic(
                    state.inforce,
                    effective_lapse_rate,
                    draws.lapse,
                );
                if !lapsing.is_finite() || !survivors.is_finite() {
                    return Err(ActuarialError::Validation(format!(
                        "non-finite lapse decrement outcome at month {}",
                        context.policy_month
                    )));
                }
                if lapsing > 0.0 {
                    period.realized_decrement =
                        actuarial_math::policy_month::RealizedDecrement::Lapsed;
                }
                (lapsing, survivors)
            }
        };
        self.book_lapse(
            state,
            context,
            period,
            effective_lapse_rate,
            lapsing,
            survivors,
        );
        Ok(())
    }

    /// The month's lapses, `lapsing` of them at the monthly `rate`, leaving
    /// `survivors` in force: `ApplyLapse`'s booking.
    #[inline]
    pub(crate) fn book_lapse(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        rate: f64,
        lapsing: f64,
        survivors: f64,
    ) {
        let surrender_value = state.account_value - context.surrender_charge;
        period.surrender_value = surrender_value.max(0.0);
        // Added, not assigned: in the GUL and death-first cycles this follows
        // `MaintainPolicyLoan`, whose overloan has already booked its
        // surrender here. Every other month it adds to the period's zero.
        let lapse_benefits = lapsing * surrender_value.max(0.0);
        period.surrender_benefits += lapse_benefits;
        period.av_released_at_lapse += lapsing * state.account_value.max(0.0);
        // The loan the surrender settles, beside the gross surrender
        // value (REQ-302); a loan beyond it is a loss (Q-3).
        if state.loan_state.is_some() {
            let (released, loss) = loans::settle(state.loan_owed(), surrender_value);
            period.loan_released_at_surrender += lapsing * released;
            period.loan_loss += lapsing * loss;
        }
        period.lapse_rate = rate;
        state.inforce = survivors;
        if self.trace.is_some() {
            self.trace_apply_lapse(context, state, period, lapse_benefits);
        }
    }

    /// `CycleStep::ApplyOtherDecrements`.
    #[inline]
    pub(crate) fn step_apply_other_decrements(
        &self,
        _state: &mut PolicyState,
        _context: &mut CycleContext,
        _period: &mut MonthlyPeriod,
        _product: &UniversalLifeProduct,
    ) {
        // Placeholder for disability, partial surrender, etc.
    }

    /// `CycleStep::MaintainPolicyLoan`.
    #[inline]
    pub(crate) fn step_maintain_policy_loan(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        product: &UniversalLifeProduct,
    ) {
        // `spec/ul-loans` D-2, D-3. Every money field is pool-level
        // (REQ-501): the per-policy figure times the in-force after the
        // month's lapses, which is what the asset carries.
        let mut traced = None;
        if let (Some(loan_spec), Some(loan)) = (&product.loan_spec, &mut state.loan_state) {
            let utilization_rate = context.loan_utilization_rate;
            let n = state.inforce;

            // 1. Effective rates (preferred if eligible).
            let policy_year = context.policy_year;
            let is_preferred = loan_spec.preferred_loan_after_year > 0
                && policy_year > loan_spec.preferred_loan_after_year;
            let (interest_rate, credited_rate) = if is_preferred {
                (
                    loan_spec.preferred_interest_rate_monthly,
                    loan_spec.preferred_credited_rate_monthly,
                )
            } else {
                (
                    loan_spec.loan_interest_rate_monthly,
                    loan_spec.loan_credited_rate_monthly,
                )
            };

            // 2. Accrue, whatever the utilization (defect 6). Simple
            //    within the policy year under arrears, settled at the
            //    anniversary; added at once under advance.
            let balance_before = loan.loan_balance;
            let monthly_interest = loan.loan_balance * interest_rate;
            match loan_spec.interest_convention {
                product_config::LoanInterestConvention::Advance => {
                    loan.loan_balance += monthly_interest;
                }
                product_config::LoanInterestConvention::Arrears => {
                    loan.accrued_interest += monthly_interest;
                    if state.policy_month > 1 && (state.policy_month - 1).is_multiple_of(12) {
                        loan.loan_balance += loan.accrued_interest;
                        loan.accrued_interest = 0.0;
                    }
                }
            }
            period.loan_interest = monthly_interest * n;

            // 3. The loaned AV earns the loan credited rate: the
            //    regular CreditInterest step credited all of the AV at
            //    the regular rate, so adjust by the differential.
            //    For bucketed policies, CreditInterest credited the
            //    FixedHolding bucket at its own effective monthly rate
            //    (not `context.credited_rate` unless new-money crediting
            //    synced it), so compute the differential against that rate.
            let loan_spread_diff = if let Some(ref mut buckets) = state.buckets {
                let default_ba = fund_bucket::BucketAssumptions::default();
                let ba = context.bucket_assumptions.as_ref().unwrap_or(&default_ba);
                let regular_rate = buckets
                    .effective_fixed_holding_rate(ba)
                    .unwrap_or(context.credited_rate);
                let diff = loan.loaned_av * (credited_rate - regular_rate);
                buckets.apply_loan_spread_differential(diff, &mut state.bucket_deficit);
                state.account_value = buckets.total_value() - state.bucket_deficit;
                diff
            } else {
                let diff = loan.loaned_av * (credited_rate - context.credited_rate);
                state.account_value += diff;
                diff
            };
            // Reflect the two-pool crediting differential in pool-level
            // interest_credited so AV roll-forward and ledger 30517540 /
            // 30214010 reconcile to EOM AV.
            period.interest_credited += loan_spread_diff * n;

            // 4. The notice test (REQ-401): the loan after one more
            //    month's interest would pass the CSV.
            let csv = (state.account_value - context.surrender_charge).max(0.0);
            let owed = loan.owed();
            let mut step = crate::engine_trace::LoanStepTrace {
                interest_rate,
                is_preferred,
                balance_before,
                interest: monthly_interest,
                target: 0.0,
                advanced: 0.0,
                repaid: 0.0,
                csv,
                overloaned: false,
            };
            let mut overloan_surrender_benefit = 0.0;
            if owed + loan.loan_balance * interest_rate > csv {
                // D-3: the overloan surrenders every survivor in the
                // month. The gross CSV is paid, the loan it settles
                // comes back beside it, and the policy leaves the books.
                let (released, loss) = loans::settle(owed, csv);
                overloan_surrender_benefit = n * csv;
                period.surrender_benefits += overloan_surrender_benefit;
                period.av_released_at_lapse += n * state.account_value.max(0.0);
                period.loan_released_at_surrender += n * released;
                period.loan_loss += n * loss;
                // Latched, so `Termination::Reported` names the reason.
                *loan = LoanState {
                    overloan: true,
                    ..LoanState::default()
                };
                state.inforce = 0.0;
                step.overloaned = true;
            } else if utilization_rate > 0.0 {
                // 5. The reset, only where utilization is stated
                //    (REQ-103). The target sets the balance; accrued
                //    interest is untouched.
                let target = state.account_value.max(0.0) * utilization_rate;
                loan.loaned_av = target.min(state.account_value.max(0.0));
                let delta = target - loan.loan_balance;
                if delta > 0.0 {
                    step.advanced = delta;
                    period.loan_advanced = delta * n;
                } else if delta < 0.0 {
                    step.repaid = -delta;
                    period.loan_repaid = -delta * n;
                }
                loan.loan_balance = target;
                step.target = target;
            }
            period.overloan = loan.overloan;

            // The per-policy detail (Q-2). UL does not split principal
            // from capitalised interest, so the balance sits in
            // `capitalised_interest`; its security is the CSV. Skip the Box
            // allocation when the collector discards periods (inner-loop PV /
            // solve marches).
            if context.record_period_detail {
                period.policy_loan = Some(Box::new(LoanPeriodDetail {
                    principal: 0.0,
                    capitalised_interest: loan.loan_balance,
                    accrued_interest: loan.accrued_interest,
                    value: csv,
                    target: step.target,
                    overloan_surrender_benefit,
                }));
            }
            traced = Some(step);
        }
        if self.trace.is_some()
            && let Some(step) = traced
        {
            self.trace_maintain_loan(context, state, &step);
        }
    }

    /// `CycleStep::ProcessWithdrawal`.
    #[inline]
    pub(crate) fn step_process_withdrawal(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        product: &UniversalLifeProduct,
    ) {
        if let Some(ref wd_spec) = product.withdrawal_spec {
            let rate = context.withdrawal_rate_monthly;
            let policy_year = context.policy_year;
            // Read before `withdrawal_state` is borrowed mutably.
            let loan_owed = state.loan_owed();

            if rate > 0.0
                && policy_year > wd_spec.available_after_year
                && let Some(ref mut wd) = state.withdrawal_state
            {
                // Reset free withdrawal limit at anniversary
                if state.policy_month > 1 && (state.policy_month - 1).is_multiple_of(12) {
                    wd.free_remaining_this_year =
                        (state.account_value - loan_owed).max(0.0) * wd_spec.free_withdrawal_pct;
                }

                // Compute withdrawal amount for this month
                let eligible = (state.account_value - loan_owed).max(0.0);
                let gross_withdrawal = eligible * rate;

                // Enforce minimum remaining face — the policy's own
                // face (the override when set), not the product's.
                // Under Option A (LevelA), partial withdrawals reduce
                // face dollar-for-dollar by the gross withdrawal amount W.
                let face_amount = context.face_amount;
                let face_reduction = if context.db_option == DeathBenefitOption::LevelA {
                    gross_withdrawal
                } else {
                    0.0
                };
                let remaining_face = face_amount - face_reduction;

                if remaining_face < wd_spec.min_remaining_face {
                    // Skip withdrawal — would violate min face
                } else if gross_withdrawal > 0.0 {
                    // Split into free vs excess
                    let free_amount = gross_withdrawal.min(wd.free_remaining_this_year);
                    let excess = gross_withdrawal - free_amount;

                    // Surrender charge on the excess portion
                    let surrender_charge_pct = if product.surrender_schedule.is_percentage {
                        product.surrender_schedule.get_factor(policy_year)
                    } else {
                        0.0 // flat surrender charges don't apply % to withdrawals
                    };
                    let surrender_charge = excess * surrender_charge_pct;

                    // Fee
                    let fee = wd_spec.fee_per_withdrawal;

                    // Update free remaining, cumulative withdrawals, and Option-A face reduction
                    wd.free_remaining_this_year -= free_amount;
                    wd.cumulative_withdrawals += gross_withdrawal;
                    wd.cumulative_face_reduction += face_reduction;

                    // Total deduction from AV (routed through buckets when present)
                    let total_deduction = gross_withdrawal + surrender_charge + fee;
                    if let Some(ref mut buckets) = state.buckets {
                        let collected = buckets.deduct_charge(total_deduction);
                        state.bucket_deficit += total_deduction - collected;
                        state.sync_from_buckets();
                    } else {
                        state.account_value -= total_deduction;
                    }

                    context.face_amount = remaining_face;
                    let updated_db = context.db_option.calculate_death_benefit(
                        context.face_amount,
                        state.account_value,
                        state.cumulative_premiums,
                        context.corridor_factor,
                    );
                    context.death_benefit = updated_db;
                    state.death_benefit = updated_db;
                    period.death_benefit = updated_db;

                    // The basic guarantee's test nets partial
                    // surrenders and their surrender charges.
                    if let Some(ref mut basic) = state.basic_nlg {
                        basic.credited -= gross_withdrawal + surrender_charge;
                    }

                    // Record on period (pool-level)
                    period.withdrawal_amount = gross_withdrawal * state.inforce;
                    period.withdrawal_surrender_charge = surrender_charge * state.inforce;
                    period.withdrawal_fee = fee * state.inforce;
                }
            }
        }
        if self.trace.is_some() {
            self.trace_process_withdrawal(context, state, period);
        }
    }

    /// `CycleStep::CalculateSurrenderValue`.
    #[inline]
    pub(crate) fn step_calculate_surrender_value(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        _product: &UniversalLifeProduct,
    ) {
        let loan_balance = state.loan_owed();
        state.surrender_value =
            (state.account_value - context.surrender_charge - loan_balance).max(0.0);
        period.surrender_value = state.surrender_value;
        if self.trace.is_some() {
            self.trace_calculate_surrender_value(context, state, period);
        }
    }

    /// `CycleStep::Evaluate7702`.
    #[inline]
    pub(crate) fn step_evaluate7702(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        product: &UniversalLifeProduct,
    ) {
        if let Some(ref mut tq) = state.tax_qualification_state
            && let Some(ref spec) = product.tax_qualification
        {
            use crate::tax7702::TaxQualificationTest;
            match spec.test {
                TaxQualificationTest::CVAT => {
                    let nsp_limit = context.cvat_nsp_rate * (context.death_benefit / 1000.0);
                    let cash_value = (state.account_value - context.surrender_charge).max(0.0);
                    tq.cvat_nsp_limit = nsp_limit;
                    tq.qualifies = cash_value <= nsp_limit;
                    tq.excess_amount = (cash_value - nsp_limit).max(0.0);

                    period.tax_7702_qualifies = tq.qualifies;
                    period.tax_7702_limit = nsp_limit;
                    period.tax_7702_actual = cash_value;
                    period.tax_7702_excess = tq.excess_amount;
                }
                TaxQualificationTest::GPT => {
                    // Limits and anniversary accrual happen in
                    // `EnforceTaxLimits`; this step is a post-
                    // facto sanity check. With the refund in
                    // place, `qualifies` should always be true.
                    let gpt_limit = tq.gsp.max(tq.cumulative_glp_limit);
                    tq.qualifies = state.cumulative_premiums <= gpt_limit;
                    tq.excess_amount = (state.cumulative_premiums - gpt_limit).max(0.0);

                    period.tax_7702_qualifies = tq.qualifies;
                    period.tax_7702_limit = gpt_limit;
                    period.tax_7702_actual = state.cumulative_premiums;
                    period.tax_7702_excess = tq.excess_amount;
                }
            }
        }
        if self.trace.is_some() {
            self.trace_evaluate_7702(context, state, period, product);
        }
    }

    /// `CycleStep::RecordEndOfPeriod`.
    #[inline]
    pub(crate) fn step_record_end_of_period(
        &self,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        _product: &UniversalLifeProduct,
    ) -> actuarial_math::error::ActuarialResult<()> {
        // Process bucket maturities and buy-ins at end of period
        if let Some(ref mut buckets) = state.buckets {
            // Record monthly AV readings for eligible value averaging
            buckets.record_segment_readings();

            let bucket_assumptions = context.bucket_assumptions.as_ref();
            let default_ba = fund_bucket::BucketAssumptions::default();
            let ba = bucket_assumptions.unwrap_or(&default_ba);
            buckets.process_maturities(context.policy_month, ba)?;
            buckets.process_buy_ins(context.policy_month);
            state.sync_from_buckets();
        }
        period.eom_account_value = state.account_value * state.inforce; // pool-level
        period.eom_inforce = state.inforce;
        // The loan the asset carries, after the month's deaths (D-5).
        if state.loan_state.is_some() {
            period.loan_balance = state.loan_owed() * state.inforce;
        }

        // Capture state snapshot before advancing month
        if context.capture_snapshots {
            period.snapshot = Some(Box::new(state.snapshot()));
        }

        // Emit trace before advance_month so records carry the
        // month that just completed (advance_month increments
        // state.policy_month, which our trace reads).
        if self.trace.is_some() {
            self.trace_record_end_of_period(context, state, period);
        }

        state.advance_month();
        Ok(())
    }
}

#[cfg(test)]
mod discrete_decrement_tests {
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };
    use actuarial_math::policy_month::{DiscreteDecrementDraws, RealizedDecrement};

    use crate::FlexibleAssumptions;
    use crate::PolicyOverrides;
    use crate::cycle::{CycleOptions, NamedCycle};
    use crate::engine::FlexibleProductEngine;
    use crate::product::UniversalLifeProduct;
    use crate::state::PolicyState;

    fn mort(q: f64) -> MortalityAssumptionSet {
        let tbl = MortalityTable::new(vec![q; 25], 40, 44, 5, 0);
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &tbl,
            &[],
        ))
    }

    #[test]
    fn ul_named_cycles_nlg_and_non_finite_discrete_decrements() {
        let eng = FlexibleProductEngine::new();
        let m = mort(1.0 - (0.5_f64).powi(12));
        let lapse_rt = actuarial_math::common::RateTableBuilder::new("w")
            .add_dimension("Issue_Age", 0, 100)
            .add_dimension("Policy_Year", 1, 5)
            .build_with_fill(1000.0 * (1.0 - (0.5_f64).powi(12)))
            .unwrap();
        let lapse_tbl =
            actuarial_math::decrement::lapse::LapseTable::from_rate_table(&lapse_rt, "w").unwrap();
        let a = FlexibleAssumptions::new(&m, 0.0).with_lapse(&lapse_tbl);
        let ov = PolicyOverrides {
            face_amount: 100_000.0,
            annual_premium: 0.0,
            premium_mode: Some(12),
            minimum_monthly_premium: None,
        };
        let competing = DiscreteDecrementDraws {
            mortality: 0.25,
            lapse: 0.25,
        };
        for (cycle, want) in [
            (NamedCycle::Ul, RealizedDecrement::Lapsed),
            (NamedCycle::Vul, RealizedDecrement::Lapsed),
            (NamedCycle::Gul, RealizedDecrement::Lapsed),
            (NamedCycle::DeathFirst, RealizedDecrement::Died),
        ] {
            let mut p = UniversalLifeProduct::new("UL", 40, 100_000.0, 0.0);
            p.cycle_steps = cycle.expand(CycleOptions::default());
            let mut st = PolicyState::with_details(10_000.0, 100_000.0, 40);
            let out = eng
                .run_cycle_with_overrides_and_decrement(
                    &mut st,
                    &p,
                    &ov,
                    &a,
                    0.0,
                    false,
                    Some(competing),
                )
                .unwrap();
            assert_eq!(out.realized_decrement, want, "{cycle:?}");
            assert_eq!(st.inforce, 0.0, "{cycle:?}");
        }
        // NLG overrides lapse to zero so a lapse-first cycle survives into mortality.
        let mut p_ul = UniversalLifeProduct::new("UL", 40, 100_000.0, 0.0);
        p_ul.cycle_steps = NamedCycle::Ul.expand(CycleOptions::default());
        let mut st_nlg = PolicyState::with_details(10_000.0, 100_000.0, 40);
        st_nlg.nlg_active = true;
        let out_nlg = eng
            .run_cycle_with_overrides_and_decrement(
                &mut st_nlg,
                &p_ul,
                &ov,
                &a,
                0.0,
                false,
                Some(DiscreteDecrementDraws {
                    mortality: 0.99,
                    lapse: 0.0,
                }),
            )
            .unwrap();
        assert_eq!(out_nlg.realized_decrement, RealizedDecrement::Survived);
        assert_eq!(st_nlg.inforce, 1.0);

        // ExpectedFractional omits realized_decrement from JSON and matches None bit-identically.
        let mut st_f1 = PolicyState::with_details(10_000.0, 100_000.0, 40);
        let mut st_f2 = st_f1.clone();
        let f1 = eng
            .run_cycle_with_overrides(&mut st_f1, &p_ul, &ov, &a, 0.0)
            .unwrap();
        let f2 = eng
            .run_cycle_with_overrides_and_decrement(&mut st_f2, &p_ul, &ov, &a, 0.0, true, None)
            .unwrap();
        let j1 = serde_json::to_value(&f1).unwrap();
        let j2 = serde_json::to_value(&f2).unwrap();
        assert_eq!(j1, j2);
        assert!(j1.get("realized_decrement").is_none());

        // Non-finite draw and non-finite rate reject before mutating state.
        let mut st_bad = PolicyState::with_details(10_000.0, 100_000.0, 40);
        assert!(
            eng.run_cycle_with_overrides_and_decrement(
                &mut st_bad,
                &p_ul,
                &ov,
                &a,
                0.0,
                false,
                Some(DiscreteDecrementDraws {
                    mortality: f64::NAN,
                    lapse: 0.1,
                }),
            )
            .is_err()
        );
        assert_eq!(st_bad.policy_month, 1);
        let mut st_rate = PolicyState::with_details(10_000.0, 100_000.0, 40);
        let mut ctx_nan = crate::context::CycleContext {
            policy_month: 1,
            mortality_rate: f64::NAN,
            decrement_draw: Some(DiscreteDecrementDraws {
                mortality: 0.1,
                lapse: 0.1,
            }),
            ..Default::default()
        };
        let mut per_nan = crate::output::MonthlyPeriod::new(1, 10_000.0, 1.0);
        assert!(
            eng.step_apply_mortality(&mut st_rate, &mut ctx_nan, &mut per_nan, &p_ul)
                .is_err()
        );
        assert_eq!(st_rate.inforce, 1.0);
        assert_eq!(
            per_nan.realized_decrement,
            RealizedDecrement::ExpectedFractional
        );
        assert_eq!(std::mem::size_of::<crate::output::MonthlyPeriod>(), 664);

        // Overloan terminates once without double surrender release or death claim.
        let m_zero = mort(0.0);
        let a_over = FlexibleAssumptions::new(&m_zero, 0.0);
        let mut p_over = UniversalLifeProduct::new("UL_OVER", 40, 100_000.0, 0.0);
        p_over.guaranteed_interest_rate = 0.0;
        p_over.guaranteed_rate_monthly = 0.0;
        p_over.cycle_steps = NamedCycle::Gul.expand(CycleOptions {
            loan_after_interest: true,
            ..Default::default()
        });
        p_over.loan_spec = Some(crate::loans::PolicyLoanSpec {
            loan_interest_rate_monthly: 0.01,
            loan_credited_rate_monthly: 0.0,
            interest_convention: crate::product_config::LoanInterestConvention::Advance,
            preferred_loan_after_year: 0,
            preferred_interest_rate_monthly: 0.0,
            preferred_credited_rate_monthly: 0.0,
        });
        let mut st_over = PolicyState::with_details(10_000.0, 100_000.0, 40);
        st_over.loan_state = Some(crate::loans::LoanState {
            loan_balance: 9_950.0,
            loaned_av: 9_950.0,
            accrued_interest: 0.0,
            overloan: false,
        });
        let out_over = eng
            .run_cycle_with_overrides_and_decrement(
                &mut st_over,
                &p_over,
                &ov,
                &a_over,
                0.0,
                false,
                Some(DiscreteDecrementDraws {
                    mortality: 0.0,
                    lapse: 0.0,
                }),
            )
            .unwrap();
        assert!(out_over.overloan);
        assert_eq!(st_over.inforce, 0.0);
        assert_eq!(out_over.death_claims, 0.0);
        assert_eq!(out_over.surrender_benefits, out_over.surrender_value);
        assert_eq!(out_over.av_released_at_lapse, 10_000.0);

        // Realized expense counts book per_death on Died, per_surrender on Lapsed, zero on Survived.
        let exp_cfg = crate::assumptions::components::ExpenseComponentConfig {
            name: "disc_exp".into(),
            body: crate::assumption_bundle::ExpensesConfig {
                component: None,
                categories: vec![crate::expense_category::ExpenseCategory {
                    name: "claims".into(),
                    deferrable: false,
                    durations: vec![crate::expense_category::DurationRow {
                        from: 1,
                        per_death: 500.0,
                        per_surrender: 250.0,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            },
        };
        let expenses = crate::assumptions::resolved::ResolvedExpenses::from(&exp_cfg);
        let a_exp = FlexibleAssumptions::new(&m, 0.0)
            .with_lapse(&lapse_tbl)
            .with_expenses(&expenses);
        for (draws, want_dec, want_exp) in [
            (
                DiscreteDecrementDraws {
                    mortality: 0.0,
                    lapse: 0.99,
                },
                RealizedDecrement::Died,
                500.0,
            ),
            (
                DiscreteDecrementDraws {
                    mortality: 0.99,
                    lapse: 0.0,
                },
                RealizedDecrement::Lapsed,
                250.0,
            ),
            (
                DiscreteDecrementDraws {
                    mortality: 0.99,
                    lapse: 0.99,
                },
                RealizedDecrement::Survived,
                0.0,
            ),
        ] {
            let mut st_e = PolicyState::with_details(10_000.0, 100_000.0, 40);
            let out_e = eng
                .run_cycle_with_overrides_and_decrement(
                    &mut st_e,
                    &p_ul,
                    &ov,
                    &a_exp,
                    0.0,
                    false,
                    Some(draws),
                )
                .unwrap();
            assert_eq!(out_e.realized_decrement, want_dec);
            assert!((out_e.maintenance_expense - want_exp).abs() < 1e-12);
        }

        // Empirical conditional probabilities verify lapse-first (Ul) vs death-first (DeathFirst).
        let q_ann = 0.30;
        let w_ann = 0.40;
        let q_m = actuarial_math::policy_month::conventions::monthly_rate(q_ann);
        let w_m = actuarial_math::policy_month::conventions::monthly_rate(w_ann);
        let m_emp = mort(q_ann);
        let w_rt = actuarial_math::common::RateTableBuilder::new("w_emp")
            .add_dimension("Issue_Age", 0, 100)
            .add_dimension("Policy_Year", 1, 5)
            .build_with_fill(1000.0 * w_ann)
            .unwrap();
        let w_emp =
            actuarial_math::decrement::lapse::LapseTable::from_rate_table(&w_rt, "w_emp").unwrap();
        let a_emp = FlexibleAssumptions::new(&m_emp, 0.0).with_lapse(&w_emp);
        let n = 2_000_usize;
        for (cycle, p_d, p_l) in [
            (NamedCycle::Ul, (1.0 - w_m) * q_m, w_m),
            (NamedCycle::DeathFirst, q_m, (1.0 - q_m) * w_m),
        ] {
            let mut p_c = UniversalLifeProduct::new("UL_EMP", 40, 100_000.0, 0.0);
            p_c.cycle_steps = cycle.expand(CycleOptions::default());
            let (mut deaths, mut lapses) = (0_usize, 0_usize);
            for i in 0..n {
                let mut st_i = PolicyState::with_details(10_000.0, 100_000.0, 40);
                let draws = DiscreteDecrementDraws::from_key(451, 0, &format!("P{i}"), 1);
                let out_i = eng
                    .run_cycle_with_overrides_and_decrement(
                        &mut st_i,
                        &p_c,
                        &ov,
                        &a_emp,
                        0.0,
                        false,
                        Some(draws),
                    )
                    .unwrap();
                match out_i.realized_decrement {
                    RealizedDecrement::Died => deaths += 1,
                    RealizedDecrement::Lapsed => lapses += 1,
                    RealizedDecrement::Survived => {}
                    RealizedDecrement::ExpectedFractional => panic!("unexpected fractional"),
                }
            }
            let se_d = (p_d * (1.0 - p_d) / n as f64).sqrt();
            let se_l = (p_l * (1.0 - p_l) / n as f64).sqrt();
            assert!(
                (deaths as f64 / n as f64 - p_d).abs() <= 4.0 * se_d,
                "{cycle:?} deaths"
            );
            assert!(
                (lapses as f64 / n as f64 - p_l).abs() <= 4.0 * se_l,
                "{cycle:?} lapses"
            );
        }
    }
}
