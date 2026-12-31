//! Calculation-trace emission helpers for the flexible engine.
//!
//! Stage 2 of the calculation-trace plan
//! (`docs/planning/calculation_trace_viewer.md`). Each method records
//! a handful of `CalculationRecord`s for one `CycleStep` so an actuary
//! can later walk the formula DAG back to the leaves that produced
//! each value.
//!
//! These methods are no-ops when no trace collector is attached to the
//! engine, so calling them unconditionally from `execute_step` costs
//! only a branch-predict when tracing is off.
//!
//! Scope for Stage 2: eight phases are currently instrumented — the
//! six high-signal phases (premium movement, AV movement, COI, interest
//! credit, mortality/lapse termination) plus the no-lapse guarantee
//! and policy-loan maintenance. Other phases can be added incrementally
//! — until they are, values they produce appear in formulas as
//! `InputSource::State` leaves rather than `Calc` references.

use super::context::CycleContext;
use super::engine::FlexibleProductEngine;
use super::product::UniversalLifeProduct;
use super::state::PolicyState;
use crate::output::MonthlyPeriod;
use actuarial_math::trace::record::{CalculationRecord, CyclePhase, InputRef};

impl FlexibleProductEngine {
    /// Record beginning-of-period state values before any cycle step
    /// has run. Emits `bom_account_value` (pool-level: per-policy AV ×
    /// inforce) and `bom_inforce`. Without these, month-1 BOM in the
    /// audit reconstructor reads as zero — there's no prior-month EOM
    /// to roll forward from.
    pub(crate) fn trace_record_beginning_of_period(
        &self,
        context: &CycleContext,
        state: &PolicyState,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let basis = context_basis(context);

        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "bom_account_value",
            state.account_value * state.inforce,
            CyclePhase::State,
            basis,
            "bom_account_value = {account_value_per_contract} * {inforce}",
            vec![
                InputRef::state(
                    "account_value_per_contract",
                    state.account_value,
                    "account_value",
                ),
                InputRef::state("inforce", state.inforce, "inforce"),
            ],
        ));
        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "bom_inforce",
            state.inforce,
            CyclePhase::State,
            basis,
        ));
        // Attained age in months — the fine-grained source. Viewers
        // derive whole-year attained age as (value / 12) for display.
        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "attained_age_months",
            state.attained_age_months as f64,
            CyclePhase::State,
            basis,
        ));
    }

    /// Record calculations for `CycleStep::EnforceTaxLimits`.
    ///
    /// For GPT products, emits the GPT headroom computation and (when
    /// the incoming premium would have exceeded the limit) a
    /// `premium_refund` record showing how much was returned. For CVAT
    /// products, emits the CVAT required-DB check and — when a bump
    /// was required — a `cvat_db_increase` record. No-op for products
    /// with no `tax_qualification` spec.
    pub(crate) fn trace_enforce_tax_limits(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        period: &MonthlyPeriod,
        product: &UniversalLifeProduct,
        requested_premium: f64,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let Some(spec) = product.tax_qualification.as_ref() else {
            return;
        };
        let basis = context_basis(context);

        use crate::tax7702::TaxQualificationTest;
        match spec.test {
            TaxQualificationTest::GPT => {
                let tq = match state.tax_qualification_state.as_ref() {
                    Some(tq) => tq,
                    None => return,
                };
                let gpt_limit = tq.gsp.max(tq.cumulative_glp_limit);
                let headroom = (gpt_limit - state.cumulative_premiums).max(0.0);
                let accepted = requested_premium.min(headroom);
                let refund_per_contract = (requested_premium - accepted).max(0.0);

                self.record_trace(CalculationRecord::derived(
                    &pid,
                    context.policy_month,
                    "gpt_limit",
                    gpt_limit,
                    CyclePhase::EnforceTaxLimits,
                    basis,
                    "gpt_limit = max({gsp}, {cumulative_glp_limit})",
                    vec![
                        InputRef::state("gsp", tq.gsp, "gsp"),
                        InputRef::state(
                            "cumulative_glp_limit",
                            tq.cumulative_glp_limit,
                            "cumulative_glp_limit",
                        ),
                    ],
                ));
                self.record_trace(CalculationRecord::leaf(
                    &pid,
                    context.policy_month,
                    "requested_premium",
                    requested_premium,
                    CyclePhase::EnforceTaxLimits,
                    basis,
                ));
                let mut refund_rec = CalculationRecord::derived(
                    &pid,
                    context.policy_month,
                    "premium_refund",
                    refund_per_contract,
                    CyclePhase::EnforceTaxLimits,
                    basis,
                    "premium_refund = max(0, {requested_premium} - ({gpt_limit} - {cumulative_premiums}))",
                    vec![
                        InputRef::calc(
                            "requested_premium",
                            requested_premium,
                            pid.clone(),
                            context.policy_month,
                            "requested_premium",
                        ),
                        InputRef::calc(
                            "gpt_limit",
                            gpt_limit,
                            pid.clone(),
                            context.policy_month,
                            "gpt_limit",
                        ),
                        InputRef::state(
                            "cumulative_premiums",
                            state.cumulative_premiums,
                            "cumulative_premiums",
                        ),
                    ],
                );
                if refund_per_contract > 0.0 {
                    refund_rec = refund_rec.with_note(format!(
                        "GPT cap — returning {:.2} to policyholder",
                        refund_per_contract
                    ));
                }
                self.record_trace(refund_rec);
            }
            TaxQualificationTest::CVAT => {
                let nsp_rate = context.cvat_nsp_rate;
                if nsp_rate <= 0.0 {
                    return;
                }
                let projected_cv = (state.account_value + context.premium_amount).max(0.0);
                let required_db = projected_cv * 1000.0 / nsp_rate;

                self.record_trace(CalculationRecord::derived(
                    &pid,
                    context.policy_month,
                    "cvat_required_db",
                    required_db,
                    CyclePhase::EnforceTaxLimits,
                    basis,
                    "cvat_required_db = ({account_value} + {requested_premium}) * 1000 / {cvat_nsp_rate}",
                    vec![
                        InputRef::state("account_value", state.account_value, "account_value"),
                        InputRef::calc(
                            "requested_premium",
                            requested_premium,
                            pid.clone(),
                            context.policy_month,
                            "requested_premium",
                        ),
                        InputRef::assumption(
                            "cvat_nsp_rate",
                            nsp_rate,
                            "cvat_nsp",
                            format!("attained_age_months_{}", state.attained_age_months),
                        ),
                    ],
                ));
                let mut bump_rec = CalculationRecord::derived(
                    &pid,
                    context.policy_month,
                    "cvat_db_increase",
                    period.cvat_db_increase,
                    CyclePhase::EnforceTaxLimits,
                    basis,
                    "cvat_db_increase = max(0, {cvat_required_db} - {prev_death_benefit})",
                    vec![
                        InputRef::calc(
                            "cvat_required_db",
                            required_db,
                            pid.clone(),
                            context.policy_month,
                            "cvat_required_db",
                        ),
                        InputRef::state(
                            "prev_death_benefit",
                            state.death_benefit - period.cvat_db_increase,
                            "death_benefit",
                        ),
                    ],
                );
                if period.cvat_db_increase > 0.0 {
                    bump_rec = bump_rec.with_note(format!(
                        "CVAT corridor — specified amount raised by {:.2}",
                        period.cvat_db_increase
                    ));
                }
                self.record_trace(bump_rec);
            }
        }

        // GPT refund also needs to emit a CVAT no-op leaf record? No —
        // each branch handles its own diagnostic. The requested_premium
        // leaf above already anchors the pre-cap figure for downstream
        // resolution of `premium_per_contract` in `ApplyPremium`.

        // A compact leaf for `accepted_premium` makes the step's net
        // effect on downstream ApplyPremium traceable, regardless of
        // which test branch ran.
        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "accepted_premium",
            context.premium_amount,
            CyclePhase::EnforceTaxLimits,
            basis,
        ));
    }

    /// Record calculations for `CycleStep::ApplyPremium`.
    ///
    /// Emitted records (for the traced policy at the current month):
    /// - `premium` (leaf; from context — eventually `InputSource::Assumption`)
    /// - `cumulative_premiums` (derived: prev + premium)
    /// - `tax_basis` (derived: prev + premium, same formula as cumulative)
    pub(crate) fn trace_apply_premium(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        period: &MonthlyPeriod,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let basis = context_basis(context);

        // `period.premium` is the pool-level scalar (premium * inforce).
        // We record the scalar here because that's what flows into all
        // downstream cash-flow aggregations. Record the per-contract
        // input separately so drill-down can explain the × inforce step.
        let per_contract = context.premium_amount;
        let inforce = state.inforce;

        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "premium_per_contract",
            per_contract,
            CyclePhase::Assumption,
            basis,
        ));
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "premium",
            period.premium,
            CyclePhase::ApplyPremium,
            basis,
            "premium = {premium_per_contract} * {inforce}",
            vec![
                InputRef::calc(
                    "premium_per_contract",
                    per_contract,
                    pid.clone(),
                    context.policy_month,
                    "premium_per_contract",
                ),
                InputRef::state("inforce", inforce, "inforce"),
            ],
        ));
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "cumulative_premiums",
            state.cumulative_premiums,
            CyclePhase::ApplyPremium,
            basis,
            "cumulative_premiums = {prev_cumulative} + {premium_per_contract}",
            vec![
                InputRef::state(
                    "prev_cumulative",
                    state.cumulative_premiums - per_contract,
                    "cumulative_premiums",
                ),
                InputRef::calc(
                    "premium_per_contract",
                    per_contract,
                    pid.clone(),
                    context.policy_month,
                    "premium_per_contract",
                ),
            ],
        ));
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "tax_basis",
            state.tax_basis,
            CyclePhase::ApplyPremium,
            basis,
            "tax_basis = {prev_tax_basis} + {premium_per_contract}",
            vec![
                InputRef::state(
                    "prev_tax_basis",
                    state.tax_basis - per_contract,
                    "tax_basis",
                ),
                InputRef::calc(
                    "premium_per_contract",
                    per_contract,
                    pid.clone(),
                    context.policy_month,
                    "premium_per_contract",
                ),
            ],
        ));
        // Premium-suspension leaf (PR-3): the surviving full-pay share applied to
        // the scheduled premium this month. Emitted only when suspension actually
        // withheld premium (factor < 1.0) — absent/zero-overhead when the feature
        // is off or the policy is in its full-pay durations.
        if context.premium_suspension_factor < 1.0 {
            self.record_trace(CalculationRecord::leaf(
                &pid,
                context.policy_month,
                "premium_suspension_factor",
                context.premium_suspension_factor,
                CyclePhase::Assumption,
                basis,
            ));
        }
        // Generational mortality improvement (FR-7 of
        // spec/generational-mortality-improvement): the factor this policy
        // year's rate carries. Absent — not 1.0 — when no scale is declared,
        // so an existing run's trace is unchanged.
        if let Some(factor) = context.mortality_improvement_factor {
            self.record_trace(CalculationRecord::leaf(
                &pid,
                context.policy_month,
                "mortality_improvement_factor",
                factor,
                CyclePhase::Assumption,
                basis,
            ));
        }
    }

    /// Record calculations for `CycleStep::DeductExpenseCharges`.
    pub(crate) fn trace_deduct_expense_charges(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        period: &MonthlyPeriod,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let basis = context_basis(context);

        // Premium load — the subset of charges assessed as % of premium.
        // Emitted unconditionally so readers always find the field, even when
        // the value is zero (products with no premium-load charge).
        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "premium_load_per_contract",
            context.premium_load,
            CyclePhase::Assumption,
            basis,
        ));
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "premium_load",
            context.premium_load * state.inforce,
            CyclePhase::DeductExpenses,
            basis,
            "premium_load = {premium_load_per_contract} * {inforce}",
            vec![
                InputRef::calc(
                    "premium_load_per_contract",
                    context.premium_load,
                    pid.clone(),
                    context.policy_month,
                    "premium_load_per_contract",
                ),
                InputRef::state("inforce", state.inforce, "inforce"),
            ],
        ));
        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "expense_charge_per_contract",
            context.expense_charge,
            CyclePhase::Assumption,
            basis,
        ));
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "expense_charges",
            period.expense_charges,
            CyclePhase::DeductExpenses,
            basis,
            "expense_charges = {expense_charge_per_contract} * {inforce}",
            vec![
                InputRef::calc(
                    "expense_charge_per_contract",
                    context.expense_charge,
                    pid.clone(),
                    context.policy_month,
                    "expense_charge_per_contract",
                ),
                InputRef::state("inforce", state.inforce, "inforce"),
            ],
        ));
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "account_value_after_expenses",
            state.account_value,
            CyclePhase::DeductExpenses,
            basis,
            "account_value = {prev_account_value} - {expense_charge_per_contract}",
            vec![
                InputRef::state(
                    "prev_account_value",
                    state.account_value + context.expense_charge,
                    "account_value",
                ),
                InputRef::calc(
                    "expense_charge_per_contract",
                    context.expense_charge,
                    pid.clone(),
                    context.policy_month,
                    "expense_charge_per_contract",
                ),
            ],
        ));
    }

    /// Record calculations for `CycleStep::DeductCOI`.
    ///
    /// When `product.tiered_coi` is set, emits one `per_band_coi_charge_{i}` derived
    /// record per non-zero band plus a summing `coi_charge_per_contract` record.
    /// When flat (no tiered spec), behaviour is unchanged.
    pub(crate) fn trace_deduct_coi(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        period: &MonthlyPeriod,
        product: &UniversalLifeProduct,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let basis = context_basis(context);

        // coi_rate is always emitted — it is the base rate from the rate table
        // regardless of whether tiered bands multiply it.
        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "coi_rate",
            context.coi_rate,
            CyclePhase::Assumption,
            basis,
        ));

        let per_contract_coi = period.coi_charge / state.inforce.max(f64::EPSILON);

        if let Some(ref spec) = product.tiered_coi {
            // Tiered path: emit one record per non-zero band, then a sum record.
            use super::charges::tiered_coi_charge_by_band;
            let bands =
                tiered_coi_charge_by_band(context.net_amount_at_risk, spec, context.coi_rate);
            for (i, (slice, rate, charge)) in bands.iter().enumerate() {
                let field = format!("per_band_coi_charge_{i}");
                let formula = format!(
                    "per_band_coi_charge_{i} = {{slice_{i}}} / {{scale}} * {{band_rate_{i}}}"
                );
                self.record_trace(CalculationRecord::derived(
                    &pid,
                    context.policy_month,
                    &field,
                    *charge,
                    CyclePhase::DeductCoi,
                    basis,
                    &formula,
                    vec![
                        InputRef::literal(format!("slice_{i}"), *slice),
                        InputRef::literal("scale", 1000.0),
                        InputRef::literal(format!("band_rate_{i}"), *rate),
                    ],
                ));
            }
            // Top-level sum record referencing the per-band fields.
            let mut sum_inputs: Vec<InputRef> = bands
                .iter()
                .enumerate()
                .map(|(i, (_, _, charge))| {
                    InputRef::calc(
                        format!("per_band_coi_charge_{i}"),
                        *charge,
                        pid.clone(),
                        context.policy_month,
                        format!("per_band_coi_charge_{i}"),
                    )
                })
                .collect();
            // Also expose naar and base rate as literal inputs for context.
            sum_inputs.push(InputRef::calc(
                "net_amount_at_risk",
                context.net_amount_at_risk,
                pid.clone(),
                context.policy_month,
                "net_amount_at_risk",
            ));
            self.record_trace(CalculationRecord::derived(
                &pid,
                context.policy_month,
                "coi_charge_per_contract",
                per_contract_coi,
                CyclePhase::DeductCoi,
                basis,
                "coi_charge_per_contract = sum of per_band_coi_charge_i (tiered)",
                sum_inputs,
            ));
        } else if let Some(ref spec) = product.banded_coi {
            // Banded path: emit a "selected band" leaf record carrying the
            // band index, then a single coi_charge_per_contract derived record
            // keyed to that band's effective rate. Full NAAR × band rate.
            use super::charges::banded_coi_charge_detail;
            if let Some((idx, rate, _charge)) = banded_coi_charge_detail(
                context.net_amount_at_risk,
                spec,
                context.coi_rate,
                context.banded_coi_rates_slice(),
            ) {
                self.record_trace(CalculationRecord::leaf(
                    &pid,
                    context.policy_month,
                    "banded_coi_selected_band",
                    idx as f64,
                    CyclePhase::DeductCoi,
                    basis,
                ));
                self.record_trace(CalculationRecord::leaf(
                    &pid,
                    context.policy_month,
                    "banded_coi_band_rate",
                    rate,
                    CyclePhase::DeductCoi,
                    basis,
                ));
                self.record_trace(CalculationRecord::derived(
                    &pid,
                    context.policy_month,
                    "coi_charge_per_contract",
                    per_contract_coi,
                    CyclePhase::DeductCoi,
                    basis,
                    "coi_charge_per_contract = {net_amount_at_risk} * {banded_coi_band_rate} / {scale}",
                    vec![
                        InputRef::calc(
                            "net_amount_at_risk",
                            context.net_amount_at_risk,
                            pid.clone(),
                            context.policy_month,
                            "net_amount_at_risk",
                        ),
                        InputRef::calc(
                            "banded_coi_band_rate",
                            rate,
                            pid.clone(),
                            context.policy_month,
                            "banded_coi_band_rate",
                        ),
                        InputRef::literal("scale", 1000.0),
                    ],
                ));
            } else {
                // naar <= 0 → zero charge, emit a simple record to keep the
                // trace self-consistent across months.
                self.record_trace(CalculationRecord::derived(
                    &pid,
                    context.policy_month,
                    "coi_charge_per_contract",
                    per_contract_coi,
                    CyclePhase::DeductCoi,
                    basis,
                    "coi_charge_per_contract = 0 (naar <= 0)",
                    vec![InputRef::calc(
                        "net_amount_at_risk",
                        context.net_amount_at_risk,
                        pid.clone(),
                        context.policy_month,
                        "net_amount_at_risk",
                    )],
                ));
            }
        } else {
            // Flat path — unchanged.
            self.record_trace(CalculationRecord::derived(
                &pid,
                context.policy_month,
                "coi_charge_per_contract",
                per_contract_coi,
                CyclePhase::DeductCoi,
                basis,
                "coi_charge_per_contract = {net_amount_at_risk} * {coi_rate} / {scale}",
                vec![
                    InputRef::calc(
                        "net_amount_at_risk",
                        context.net_amount_at_risk,
                        pid.clone(),
                        context.policy_month,
                        "net_amount_at_risk",
                    ),
                    InputRef::calc(
                        "coi_rate",
                        context.coi_rate,
                        pid.clone(),
                        context.policy_month,
                        "coi_rate",
                    ),
                    InputRef::literal("scale", 1000.0),
                ],
            ));
        }

        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "coi_charge",
            period.coi_charge,
            CyclePhase::DeductCoi,
            basis,
            "coi_charge = {coi_charge_per_contract} * {inforce}",
            vec![
                InputRef::calc(
                    "coi_charge_per_contract",
                    per_contract_coi,
                    pid.clone(),
                    context.policy_month,
                    "coi_charge_per_contract",
                ),
                InputRef::state("inforce", state.inforce, "inforce"),
            ],
        ));
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "account_value_after_coi",
            state.account_value,
            CyclePhase::DeductCoi,
            basis,
            "account_value = {prev_account_value} - {coi_charge_per_contract}",
            vec![
                InputRef::state(
                    "prev_account_value",
                    state.account_value + per_contract_coi,
                    "account_value",
                ),
                InputRef::calc(
                    "coi_charge_per_contract",
                    per_contract_coi,
                    pid.clone(),
                    context.policy_month,
                    "coi_charge_per_contract",
                ),
            ],
        ));
    }

    /// Record calculations for `CycleStep::CreditInterest`.
    pub(crate) fn trace_credit_interest(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        period: &MonthlyPeriod,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let basis = context_basis(context);

        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "credited_rate",
            context.credited_rate,
            CyclePhase::Scenario,
            basis,
        ));
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "interest_credited",
            period.interest_credited,
            CyclePhase::CreditInterest,
            basis,
            "interest_credited = {pre_interest_av} * {credited_rate} * {inforce}",
            vec![
                InputRef::state(
                    "pre_interest_av",
                    state.account_value - (period.interest_credited / state.inforce.max(1e-9)),
                    "account_value",
                ),
                InputRef::calc(
                    "credited_rate",
                    context.credited_rate,
                    pid.clone(),
                    context.policy_month,
                    "credited_rate",
                ),
                InputRef::state("inforce", state.inforce, "inforce"),
            ],
        ));
    }

    /// Record calculations for `CycleStep::ApplyMortality`.
    pub(crate) fn trace_apply_mortality(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        period: &MonthlyPeriod,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let basis = context_basis(context);

        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "mortality_rate",
            context.mortality_rate,
            CyclePhase::Assumption,
            basis,
        ));
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "death_claims",
            period.death_claims,
            CyclePhase::ApplyMortality,
            basis,
            "death_claims = {mortality_rate} * {pre_decrement_inforce} * {death_benefit}",
            vec![
                InputRef::calc(
                    "mortality_rate",
                    context.mortality_rate,
                    pid.clone(),
                    context.policy_month,
                    "mortality_rate",
                ),
                InputRef::state(
                    "pre_decrement_inforce",
                    state.inforce + period.death_claims / period.death_benefit.max(1e-9),
                    "inforce",
                ),
                InputRef::calc(
                    "death_benefit",
                    period.death_benefit,
                    pid.clone(),
                    context.policy_month,
                    "death_benefit",
                ),
            ],
        ));
    }

    /// Record calculations for `CycleStep::ApplyLapse`. `lapse_benefits` is
    /// the lapse's own surrender benefit: the period's total also holds an
    /// overloan's, when one surrendered the policy earlier in the month.
    pub(crate) fn trace_apply_lapse(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        period: &MonthlyPeriod,
        lapse_benefits: f64,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let basis = context_basis(context);

        let note = if state.nlg_active {
            Some("NLG active — lapse rate overridden to 0".to_string())
        } else {
            None
        };

        let mut rec = CalculationRecord::derived(
            &pid,
            context.policy_month,
            "lapse_rate_effective",
            period.lapse_rate,
            CyclePhase::ApplyLapse,
            basis,
            "lapse_rate_effective = if {nlg_active} then 0 else {lapse_rate_raw}",
            vec![
                InputRef::state(
                    "nlg_active",
                    if state.nlg_active { 1.0 } else { 0.0 },
                    "nlg_active",
                ),
                InputRef::assumption(
                    "lapse_rate_raw",
                    context.lapse_rate,
                    "lapse",
                    format!("policy_year_{}", context.policy_year),
                ),
            ],
        );
        if let Some(n) = note {
            rec = rec.with_note(n);
        }
        self.record_trace(rec);

        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "surrender_benefits",
            lapse_benefits,
            CyclePhase::ApplyLapse,
            basis,
            "surrender_benefits = {lapse_rate_effective} * {pre_decrement_inforce} * {surrender_value}",
            vec![
                InputRef::calc(
                    "lapse_rate_effective",
                    period.lapse_rate,
                    pid.clone(),
                    context.policy_month,
                    "lapse_rate_effective",
                ),
                InputRef::state(
                    "pre_decrement_inforce",
                    state.inforce + lapse_benefits / period.surrender_value.max(1e-9),
                    "inforce",
                ),
                InputRef::calc(
                    "surrender_value",
                    period.surrender_value,
                    pid.clone(),
                    context.policy_month,
                    "surrender_value",
                ),
            ],
        ));
    }
}

impl FlexibleProductEngine {
    /// Record calculations for `CycleStep::EvaluateNoLapseGuarantee`.
    ///
    /// Always emits the state values that a variance investigation
    /// typically needs: `nlg_accumulated_value`, `nlg_threshold`,
    /// `nlg_active`. When the product uses CG buckets, also emits
    /// `cg1_balance`, `cg2_balance`, `cg3_balance` leaves. When the
    /// product uses shadow accounts, emits one `shadow_account_{i}`
    /// leaf per shadow. Path selection (premium funding vs CG vs
    /// shadow) is inferred from which `PolicyState` fields are
    /// populated; a product with no NLG produces no records.
    pub(crate) fn trace_evaluate_nlg(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        period: &MonthlyPeriod,
        product: &UniversalLifeProduct,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let Some(ref nlg_spec) = product.nlg else {
            return;
        };
        if !nlg_spec.enabled {
            return;
        }
        let basis = context_basis(context);

        // Premium-funding common case: accumulated value tracks
        // `prev * (1 + rate) + premium`. For CG and shadow paths this
        // field is unused by the engine but still carried; record its
        // current value as a leaf so the trace is uniform.
        let accumulation_rate = if nlg_spec.accumulate_with_interest {
            nlg_spec.accumulation_rate_monthly
        } else {
            0.0
        };

        // Derive the previous accumulated value analytically from the
        // current state: `prev = (current - premium) / (1 + rate)`.
        // When rate == 0, this simplifies to `current - premium`.
        let premium_per_contract = context.premium_amount;
        let prev_accumulated = if (1.0 + accumulation_rate).abs() > 1e-12 {
            (state.nlg_accumulated_value - premium_per_contract) / (1.0 + accumulation_rate)
        } else {
            state.nlg_accumulated_value - premium_per_contract
        };

        let mut accumulated_rec = CalculationRecord::derived(
            &pid,
            context.policy_month,
            "nlg_accumulated_value",
            state.nlg_accumulated_value,
            CyclePhase::EvaluateNlg,
            basis,
            "nlg_accumulated_value = {prev_accumulated} * (1 + {accumulation_rate_monthly}) + {premium_per_contract}",
            vec![
                InputRef::state(
                    "prev_accumulated",
                    prev_accumulated,
                    "nlg_accumulated_value",
                ),
                InputRef::assumption(
                    "accumulation_rate_monthly",
                    accumulation_rate,
                    "nlg",
                    "accumulation_rate_monthly",
                ),
                InputRef::calc(
                    "premium_per_contract",
                    premium_per_contract,
                    pid.clone(),
                    context.policy_month,
                    "premium_per_contract",
                ),
            ],
        );
        if !nlg_spec.accumulate_with_interest {
            accumulated_rec = accumulated_rec.with_note(
                "accumulate_with_interest=false — rate forced to 0 regardless of product spec",
            );
        }
        self.record_trace(accumulated_rec);

        // Threshold: the per-month required cumulative premium from the
        // NLG schedule table. Always recorded (leaf) for comparability
        // across months; meaningless for shadow/CG paths but harmless.
        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "nlg_threshold",
            context.nlg_required_threshold,
            CyclePhase::Assumption,
            basis,
        ));

        // nlg_active encoded as 1.0 / 0.0 for JSONL consumers. The rule
        // embeds the catch-up semantics as a note rather than cramming
        // them into a formula template.
        let passes_compare = state.nlg_accumulated_value >= context.nlg_required_threshold;
        let active_value = if state.nlg_active { 1.0 } else { 0.0 };
        let mut active_rec = CalculationRecord::derived(
            &pid,
            context.policy_month,
            "nlg_active",
            active_value,
            CyclePhase::EvaluateNlg,
            basis,
            "nlg_active = ({nlg_accumulated_value} >= {nlg_threshold})",
            vec![
                InputRef::calc(
                    "nlg_accumulated_value",
                    state.nlg_accumulated_value,
                    pid.clone(),
                    context.policy_month,
                    "nlg_accumulated_value",
                ),
                InputRef::calc(
                    "nlg_threshold",
                    context.nlg_required_threshold,
                    pid.clone(),
                    context.policy_month,
                    "nlg_threshold",
                ),
            ],
        );
        let catch_up_note = if state.nlg_ever_failed && !nlg_spec.catch_up_allowed {
            Some(
                "catch_up_allowed=false and NLG has previously failed — cannot restore".to_string(),
            )
        } else if state.nlg_ever_failed && nlg_spec.catch_up_allowed {
            Some("catch_up_allowed=true — policy may restore after previous failure".to_string())
        } else if !passes_compare && !state.nlg_active {
            Some("compare failed — NLG off".to_string())
        } else {
            None
        };
        if let Some(n) = catch_up_note {
            active_rec = active_rec.with_note(n);
        }
        self.record_trace(active_rec);

        // CG bucket balances. End-of-step values are leaves — the
        // charge waterfall that produced them is decomposed in
        // `trace_cg_waterfall` below when `period.cg_detail` is
        // populated (audit policies only).
        if let Some(ref cg) = state.cg_bucket_state {
            for (name, value) in [
                ("cg1_balance", cg.cg1),
                ("cg2_balance", cg.cg2),
                ("cg3_balance", cg.cg3),
            ] {
                self.record_trace(CalculationRecord::leaf(
                    &pid,
                    context.policy_month,
                    name,
                    value,
                    CyclePhase::EvaluateNlg,
                    basis,
                ));
            }
        }

        self.trace_cg_waterfall(context, state, period);

        // Shadow account balances. Index = i'th shadow.
        for (i, shadow) in state.shadow_account_states.iter().enumerate() {
            let mut rec = CalculationRecord::leaf(
                &pid,
                context.policy_month,
                format!("shadow_account_{}_value", i),
                shadow.account_value,
                CyclePhase::EvaluateNlg,
                basis,
            );
            if !shadow.passing {
                rec = rec.with_note(format!(
                    "shadow {} failing — {} consecutive months negative",
                    i, shadow.consecutive_negative_months
                ));
            }
            self.record_trace(rec);
        }

        // Reassurance: the period's published nlg_active should match
        // the state we recorded. If not, the engine and the trace have
        // drifted — recorded as a note on a 0-value probe record so a
        // reader sees it without grepping the stderr logs.
        if period.nlg_active != state.nlg_active {
            self.record_trace(
                CalculationRecord::leaf(
                    &pid,
                    context.policy_month,
                    "nlg_active_trace_mismatch",
                    if period.nlg_active { 1.0 } else { 0.0 },
                    CyclePhase::EvaluateNlg,
                    basis,
                )
                .with_note(format!(
                    "period.nlg_active={} but state.nlg_active={}",
                    period.nlg_active, state.nlg_active
                )),
            );
        }
    }

    /// Decompose the CG bucket waterfall into trace records. Emitted
    /// only when `period.cg_detail` is populated (audit-flagged
    /// policies running the CG bucket NLG path). The records mirror
    /// `CgBucketPeriodDetail` field-for-field so the audit
    /// reconstructor can rebuild the waterfall table from trace alone.
    ///
    /// Two non-numeric fields (`premium_routed_to`, `coi_table_used`)
    /// are surfaced as notes on the EOM CG total record — readers that
    /// want them can grep the note string. Booleans (`nlg_test_*`)
    /// serialize as 1.0 / 0.0.
    pub(crate) fn trace_cg_waterfall(
        &self,
        context: &CycleContext,
        _state: &PolicyState,
        period: &MonthlyPeriod,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let Some(ref cg) = period.cg_detail else {
            return;
        };
        let basis = context_basis(context);
        let m = context.policy_month;
        let phase = CyclePhase::EvaluateNlg;

        // BOM bucket state — leaves derived analytically from the
        // engine's pre-waterfall snapshot.
        for (name, value) in [
            ("bom_cg1", cg.bom_cg1),
            ("bom_cg2", cg.bom_cg2),
            ("bom_cg3", cg.bom_cg3),
        ] {
            self.record_trace(CalculationRecord::leaf(&pid, m, name, value, phase, basis));
        }
        self.record_trace(CalculationRecord::derived(
            &pid,
            m,
            "bom_cg_total",
            cg.bom_cg_total,
            phase,
            basis,
            "bom_cg_total = {bom_cg1} + {bom_cg2} + {bom_cg3}",
            vec![
                InputRef::calc("bom_cg1", cg.bom_cg1, pid.clone(), m, "bom_cg1"),
                InputRef::calc("bom_cg2", cg.bom_cg2, pid.clone(), m, "bom_cg2"),
                InputRef::calc("bom_cg3", cg.bom_cg3, pid.clone(), m, "bom_cg3"),
            ],
        ));

        // Premium leg — gross is the same scalar that
        // `trace_apply_premium` emitted as `premium_per_contract`, so
        // we reference it as a Calc input rather than re-recording it.
        self.record_trace(
            CalculationRecord::derived(
                &pid,
                m,
                "cg_net_premium",
                cg.net_premium,
                phase,
                basis,
                "cg_net_premium = {gross_premium} - cg_premium_expense_charge",
                vec![InputRef::calc(
                    "gross_premium",
                    cg.gross_premium,
                    pid.clone(),
                    m,
                    "premium_per_contract",
                )],
            )
            .with_note(format!("premium routed to {}", cg.premium_routed_to)),
        );

        // Charge leg.
        self.record_trace(CalculationRecord::leaf(
            &pid,
            m,
            "cg_admin_fee",
            cg.admin_fee,
            phase,
            basis,
        ));
        self.record_trace(CalculationRecord::leaf(
            &pid,
            m,
            "cg_expense_charge",
            cg.expense_charge,
            phase,
            basis,
        ));

        // CG-side COI: NAAR derived from CG totals + corridor.
        self.record_trace(CalculationRecord::leaf(
            &pid,
            m,
            "cg_coi_rate",
            cg.cg_coi_rate,
            CyclePhase::Assumption,
            basis,
        ));
        self.record_trace(
            CalculationRecord::leaf(&pid, m, "cg_naar", cg.cg_naar, phase, basis).with_note(
                format!("COI table {} (A=by year, B=by age)", cg.coi_table_used),
            ),
        );
        self.record_trace(CalculationRecord::derived(
            &pid,
            m,
            "cg_coi_charge",
            cg.cg_coi_charge,
            phase,
            basis,
            "cg_coi_charge = {cg_naar} * {cg_coi_rate} / {scale}",
            vec![
                InputRef::calc("cg_naar", cg.cg_naar, pid.clone(), m, "cg_naar"),
                InputRef::calc("cg_coi_rate", cg.cg_coi_rate, pid.clone(), m, "cg_coi_rate"),
                InputRef::literal("scale", 1000.0),
            ],
        ));

        // Charge waterfall split: CG3 → CG2 → CG1.
        self.record_trace(CalculationRecord::derived(
            &pid,
            m,
            "cg_total_charges",
            cg.total_charges,
            phase,
            basis,
            "cg_total_charges = {cg_admin_fee} + {cg_expense_charge} + {cg_coi_charge}",
            vec![
                InputRef::calc("cg_admin_fee", cg.admin_fee, pid.clone(), m, "cg_admin_fee"),
                InputRef::calc(
                    "cg_expense_charge",
                    cg.expense_charge,
                    pid.clone(),
                    m,
                    "cg_expense_charge",
                ),
                InputRef::calc(
                    "cg_coi_charge",
                    cg.cg_coi_charge,
                    pid.clone(),
                    m,
                    "cg_coi_charge",
                ),
            ],
        ));
        for (name, value) in [
            ("cg_charges_from_cg3", cg.charges_from_cg3),
            ("cg_charges_from_cg2", cg.charges_from_cg2),
            ("cg_charges_from_cg1", cg.charges_from_cg1),
        ] {
            self.record_trace(CalculationRecord::leaf(&pid, m, name, value, phase, basis));
        }

        // Per-bucket interest credit.
        for (name, value) in [
            ("cg1_interest", cg.cg1_interest),
            ("cg2_interest", cg.cg2_interest),
            ("cg3_interest", cg.cg3_interest),
        ] {
            self.record_trace(CalculationRecord::leaf(&pid, m, name, value, phase, basis));
        }

        // EOM bucket state.
        for (name, value) in [
            ("eom_cg1", cg.eom_cg1),
            ("eom_cg2", cg.eom_cg2),
            ("eom_cg3", cg.eom_cg3),
        ] {
            self.record_trace(CalculationRecord::leaf(&pid, m, name, value, phase, basis));
        }
        self.record_trace(CalculationRecord::derived(
            &pid,
            m,
            "eom_cg_total",
            cg.eom_cg_total,
            phase,
            basis,
            "eom_cg_total = {eom_cg1} + {eom_cg2} + {eom_cg3}",
            vec![
                InputRef::calc("eom_cg1", cg.eom_cg1, pid.clone(), m, "eom_cg1"),
                InputRef::calc("eom_cg2", cg.eom_cg2, pid.clone(), m, "eom_cg2"),
                InputRef::calc("eom_cg3", cg.eom_cg3, pid.clone(), m, "eom_cg3"),
            ],
        ));

        // NLG test outcome at premium dates.
        let mut test_rec = CalculationRecord::leaf(
            &pid,
            m,
            "cg_nlg_test_performed",
            if cg.nlg_test_performed { 1.0 } else { 0.0 },
            phase,
            basis,
        );
        if cg.nlg_test_performed && !cg.nlg_test_passed {
            test_rec = test_rec.with_note("CG total < 0 at premium date — NLG failed");
        }
        self.record_trace(test_rec);
        self.record_trace(CalculationRecord::leaf(
            &pid,
            m,
            "cg_nlg_test_passed",
            if cg.nlg_test_passed { 1.0 } else { 0.0 },
            phase,
            basis,
        ));
    }

    /// Record calculations for `CycleStep::MaintainPolicyLoan`, from the
    /// step's own per-policy figures (`spec/ul-loans` D-2). The period's loan
    /// fields are pool-level, so they are not read back here.
    pub(crate) fn trace_maintain_loan(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        step: &LoanStepTrace,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let Some(loan) = &state.loan_state else {
            return;
        };
        let basis = context_basis(context);
        let calc = |name: &str, value: f64| {
            InputRef::calc(name, value, pid.clone(), context.policy_month, name)
        };

        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "loan_utilization_rate",
            context.loan_utilization_rate,
            CyclePhase::Assumption,
            basis,
        ));
        self.record_trace(
            CalculationRecord::leaf(
                &pid,
                context.policy_month,
                "loan_interest_rate_monthly",
                step.interest_rate,
                CyclePhase::Assumption,
                basis,
            )
            .with_note(format!("preferred={}", step.is_preferred)),
        );
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "loan_interest",
            step.interest,
            CyclePhase::MaintainLoan,
            basis,
            "loan_interest = {balance_before_accrual} * {loan_interest_rate_monthly}",
            vec![
                InputRef::state(
                    "balance_before_accrual",
                    step.balance_before,
                    "loan_balance",
                ),
                calc("loan_interest_rate_monthly", step.interest_rate),
            ],
        ));
        if step.overloaned {
            self.record_trace(
                CalculationRecord::leaf(
                    &pid,
                    context.policy_month,
                    "overloan_csv",
                    step.csv,
                    CyclePhase::MaintainLoan,
                    basis,
                )
                .with_note("overloan on notice: surrendered in the month, loan settled"),
            );
        } else if step.target > 0.0 || step.advanced > 0.0 || step.repaid > 0.0 {
            self.record_trace(CalculationRecord::derived(
                &pid,
                context.policy_month,
                "target_loaned_av",
                step.target,
                CyclePhase::MaintainLoan,
                basis,
                "target_loaned_av = {account_value} * {loan_utilization_rate}",
                vec![
                    InputRef::state("account_value", state.account_value, "account_value"),
                    calc("loan_utilization_rate", context.loan_utilization_rate),
                ],
            ));
            let (name, value, formula) = if step.advanced > 0.0 {
                (
                    "loan_advanced",
                    step.advanced,
                    "loan_advanced = {target_loaned_av} - {loan_balance}",
                )
            } else {
                (
                    "loan_repaid",
                    step.repaid,
                    "loan_repaid = {loan_balance} - {target_loaned_av}",
                )
            };
            if value > 0.0 {
                self.record_trace(CalculationRecord::derived(
                    &pid,
                    context.policy_month,
                    name,
                    value,
                    CyclePhase::MaintainLoan,
                    basis,
                    formula,
                    vec![
                        calc("target_loaned_av", step.target),
                        InputRef::state("loan_balance", step.balance_before, "loan_balance"),
                    ],
                ));
            }
        }
        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "loan_balance",
            loan.owed(),
            CyclePhase::MaintainLoan,
            basis,
        ));
        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "loaned_av",
            loan.loaned_av,
            CyclePhase::MaintainLoan,
            basis,
        ));
    }
}

/// One policy's loan month, per policy, for the trace (`spec/ul-loans` D-2).
#[derive(Debug, Clone, Copy)]
pub(crate) struct LoanStepTrace {
    pub interest_rate: f64,
    pub is_preferred: bool,
    pub balance_before: f64,
    pub interest: f64,
    pub target: f64,
    pub advanced: f64,
    pub repaid: f64,
    pub csv: f64,
    pub overloaned: bool,
}

impl FlexibleProductEngine {
    /// Record calculations for `CycleStep::CalculateDeathBenefit`.
    ///
    /// The DB depends on the product's [`DeathBenefitOption`] — most
    /// commonly `Level` (face amount floored by corridor) but also
    /// `IncreasingByPremiums`, `IncreasingByFace`, etc. We note which
    /// option fired; the computation itself stays simple enough to
    /// render as one formula.
    pub(crate) fn trace_calculate_death_benefit(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        period: &MonthlyPeriod,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let basis = context_basis(context);

        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "corridor_factor",
            context.corridor_factor,
            CyclePhase::Assumption,
            basis,
        ));
        self.record_trace(
            CalculationRecord::derived(
                &pid,
                context.policy_month,
                "death_benefit",
                period.death_benefit,
                CyclePhase::CalcDeathBenefit,
                basis,
                "death_benefit = db_option({face_amount}, {account_value}, {cumulative_premiums}, {corridor_factor})",
                vec![
                    InputRef::inforce("face_amount", context.face_amount, "face_amount"),
                    InputRef::state("account_value", state.account_value, "account_value"),
                    InputRef::calc(
                        "cumulative_premiums",
                        state.cumulative_premiums,
                        pid.clone(),
                        context.policy_month,
                        "cumulative_premiums",
                    ),
                    InputRef::calc(
                        "corridor_factor",
                        context.corridor_factor,
                        pid.clone(),
                        context.policy_month,
                        "corridor_factor",
                    ),
                ],
            )
            .with_note(format!(
                "db_option = {:?} — actual formula depends on the enum variant",
                context.db_option
            )),
        );
    }

    /// Record calculations for `CycleStep::CalculateNAAR`.
    ///
    /// Closed-form: `NAAR = max(DB / (1 + guaranteed_rate_monthly) − AV, 0)`.
    pub(crate) fn trace_calculate_naar(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        _period: &MonthlyPeriod,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let basis = context_basis(context);

        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "guaranteed_rate_monthly",
            context.guaranteed_rate_monthly,
            CyclePhase::Assumption,
            basis,
        ));
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "net_amount_at_risk",
            context.net_amount_at_risk,
            CyclePhase::CalcNaar,
            basis,
            "net_amount_at_risk = max({death_benefit} / (1 + {guaranteed_rate_monthly}) - {account_value}, 0)",
            vec![
                InputRef::calc(
                    "death_benefit",
                    context.death_benefit,
                    pid.clone(),
                    context.policy_month,
                    "death_benefit",
                ),
                InputRef::calc(
                    "guaranteed_rate_monthly",
                    context.guaranteed_rate_monthly,
                    pid.clone(),
                    context.policy_month,
                    "guaranteed_rate_monthly",
                ),
                InputRef::state("account_value", state.account_value.max(0.0), "account_value"),
            ],
        ));
    }

    /// Record calculations for `CycleStep::CalculateSurrenderValue`.
    ///
    /// `SV = max(AV − surrender_charge − loan_balance, 0)`.
    pub(crate) fn trace_calculate_surrender_value(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        period: &MonthlyPeriod,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let basis = context_basis(context);

        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "surrender_charge",
            context.surrender_charge,
            CyclePhase::Assumption,
            basis,
        ));

        let loan_balance = state.loan_owed();

        // Loan balance is a Calc ref only when MaintainPolicyLoan has
        // already fired (utilization > 0). Otherwise it's a State leaf
        // with value 0. We emit as State here to keep the graph safe;
        // downstream upgrade to Calc when we verify the step ordering.
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "surrender_value",
            period.surrender_value,
            CyclePhase::CalcSurrenderValue,
            basis,
            "surrender_value = max({account_value} - {surrender_charge} - {loan_balance}, 0)",
            vec![
                InputRef::state("account_value", state.account_value, "account_value"),
                InputRef::calc(
                    "surrender_charge",
                    context.surrender_charge,
                    pid.clone(),
                    context.policy_month,
                    "surrender_charge",
                ),
                InputRef::state("loan_balance", loan_balance, "loan_balance"),
            ],
        ));
    }

    /// Record calculations for `CycleStep::ProcessWithdrawal`.
    ///
    /// Only emits records when a withdrawal actually occurred this
    /// month (period.withdrawal_amount > 0). Otherwise the phase is a
    /// no-op and there's nothing to explain.
    pub(crate) fn trace_process_withdrawal(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        period: &MonthlyPeriod,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        // No withdrawal this month — skip.
        if period.withdrawal_amount <= 0.0 {
            return;
        }
        let basis = context_basis(context);

        self.record_trace(CalculationRecord::leaf(
            &pid,
            context.policy_month,
            "withdrawal_rate_monthly",
            context.withdrawal_rate_monthly,
            CyclePhase::Assumption,
            basis,
        ));

        // Pool-level amounts (what appears in period). Per-contract
        // values are derivable as `period.X / state.inforce` but we
        // record the pool-level scalars which is what downstream
        // cash-flow aggregation sees.
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "withdrawal_amount",
            period.withdrawal_amount,
            CyclePhase::ProcessWithdrawal,
            basis,
            "withdrawal_amount = {withdrawal_rate_monthly} * {eligible_av} * {inforce}",
            vec![
                InputRef::calc(
                    "withdrawal_rate_monthly",
                    context.withdrawal_rate_monthly,
                    pid.clone(),
                    context.policy_month,
                    "withdrawal_rate_monthly",
                ),
                InputRef::state(
                    "eligible_av",
                    state.account_value
                        + (period.withdrawal_amount
                            + period.withdrawal_surrender_charge
                            + period.withdrawal_fee)
                            / state.inforce.max(1e-9),
                    "account_value",
                ),
                InputRef::state("inforce", state.inforce, "inforce"),
            ],
        ));
        if period.withdrawal_surrender_charge > 0.0 {
            self.record_trace(CalculationRecord::leaf(
                &pid,
                context.policy_month,
                "withdrawal_surrender_charge",
                period.withdrawal_surrender_charge,
                CyclePhase::ProcessWithdrawal,
                basis,
            ));
        }
        if period.withdrawal_fee > 0.0 {
            self.record_trace(CalculationRecord::leaf(
                &pid,
                context.policy_month,
                "withdrawal_fee",
                period.withdrawal_fee,
                CyclePhase::ProcessWithdrawal,
                basis,
            ));
        }
    }

    /// Record calculations for `CycleStep::Evaluate7702`.
    ///
    /// Two tests (CVAT and GPT) with different inputs and limit
    /// semantics. We emit `tax_7702_limit` and `tax_7702_actual` as
    /// derived records with formulas specific to the test, and
    /// `tax_7702_qualifies` as a compare.
    pub(crate) fn trace_evaluate_7702(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        period: &MonthlyPeriod,
        product: &UniversalLifeProduct,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let Some(ref spec) = product.tax_qualification else {
            return;
        };
        let basis = context_basis(context);

        use crate::tax7702::TaxQualificationTest;
        match spec.test {
            TaxQualificationTest::CVAT => {
                // Limit: NSP × DB / 1000.
                self.record_trace(CalculationRecord::leaf(
                    &pid,
                    context.policy_month,
                    "cvat_nsp_rate",
                    context.cvat_nsp_rate,
                    CyclePhase::Assumption,
                    basis,
                ));
                self.record_trace(
                    CalculationRecord::derived(
                        &pid,
                        context.policy_month,
                        "tax_7702_limit",
                        period.tax_7702_limit,
                        CyclePhase::Evaluate7702,
                        basis,
                        "tax_7702_limit = {cvat_nsp_rate} * {death_benefit} / {scale}",
                        vec![
                            InputRef::calc(
                                "cvat_nsp_rate",
                                context.cvat_nsp_rate,
                                pid.clone(),
                                context.policy_month,
                                "cvat_nsp_rate",
                            ),
                            InputRef::calc(
                                "death_benefit",
                                context.death_benefit,
                                pid.clone(),
                                context.policy_month,
                                "death_benefit",
                            ),
                            InputRef::literal("scale", 1000.0),
                        ],
                    )
                    .with_note("CVAT test"),
                );
                // Actual: cash value = max(AV - surrender_charge, 0).
                self.record_trace(CalculationRecord::derived(
                    &pid,
                    context.policy_month,
                    "tax_7702_actual",
                    period.tax_7702_actual,
                    CyclePhase::Evaluate7702,
                    basis,
                    "tax_7702_actual = max({account_value} - {surrender_charge}, 0)",
                    vec![
                        InputRef::state("account_value", state.account_value, "account_value"),
                        InputRef::calc(
                            "surrender_charge",
                            context.surrender_charge,
                            pid.clone(),
                            context.policy_month,
                            "surrender_charge",
                        ),
                    ],
                ));
            }
            TaxQualificationTest::GPT => {
                self.record_trace(CalculationRecord::leaf(
                    &pid,
                    context.policy_month,
                    "gpt_gsp_rate",
                    context.gpt_gsp_rate,
                    CyclePhase::Assumption,
                    basis,
                ));
                self.record_trace(CalculationRecord::leaf(
                    &pid,
                    context.policy_month,
                    "gpt_glp_rate",
                    context.gpt_glp_rate,
                    CyclePhase::Assumption,
                    basis,
                ));
                // Limit: max(GSP, cumulative_GLP). We record both the
                // GSP calc and the limit itself so drill-down shows
                // which branch of the max() dominated.
                let gsp = context.gpt_gsp_rate * (context.death_benefit / 1000.0);
                self.record_trace(CalculationRecord::derived(
                    &pid,
                    context.policy_month,
                    "gpt_gsp",
                    gsp,
                    CyclePhase::Evaluate7702,
                    basis,
                    "gpt_gsp = {gpt_gsp_rate} * {death_benefit} / {scale}",
                    vec![
                        InputRef::calc(
                            "gpt_gsp_rate",
                            context.gpt_gsp_rate,
                            pid.clone(),
                            context.policy_month,
                            "gpt_gsp_rate",
                        ),
                        InputRef::calc(
                            "death_benefit",
                            context.death_benefit,
                            pid.clone(),
                            context.policy_month,
                            "death_benefit",
                        ),
                        InputRef::literal("scale", 1000.0),
                    ],
                ));
                let cumulative_glp = state
                    .tax_qualification_state
                    .as_ref()
                    .map(|tq| tq.cumulative_glp_limit)
                    .unwrap_or(0.0);
                self.record_trace(
                    CalculationRecord::derived(
                        &pid,
                        context.policy_month,
                        "tax_7702_limit",
                        period.tax_7702_limit,
                        CyclePhase::Evaluate7702,
                        basis,
                        "tax_7702_limit = max({gpt_gsp}, {cumulative_glp})",
                        vec![
                            InputRef::calc(
                                "gpt_gsp",
                                gsp,
                                pid.clone(),
                                context.policy_month,
                                "gpt_gsp",
                            ),
                            InputRef::state(
                                "cumulative_glp",
                                cumulative_glp,
                                "cumulative_glp_limit",
                            ),
                        ],
                    )
                    .with_note("GPT test"),
                );
                // Actual: cumulative premiums to date.
                self.record_trace(CalculationRecord::derived(
                    &pid,
                    context.policy_month,
                    "tax_7702_actual",
                    period.tax_7702_actual,
                    CyclePhase::Evaluate7702,
                    basis,
                    "tax_7702_actual = {cumulative_premiums}",
                    vec![InputRef::calc(
                        "cumulative_premiums",
                        state.cumulative_premiums,
                        pid.clone(),
                        context.policy_month,
                        "cumulative_premiums",
                    )],
                ));
            }
        }

        // Qualifies: boolean compare. 1.0 = passes, 0.0 = fails.
        let qualifies = if period.tax_7702_qualifies { 1.0 } else { 0.0 };
        let mut rec = CalculationRecord::derived(
            &pid,
            context.policy_month,
            "tax_7702_qualifies",
            qualifies,
            CyclePhase::Evaluate7702,
            basis,
            "tax_7702_qualifies = ({tax_7702_actual} <= {tax_7702_limit})",
            vec![
                InputRef::calc(
                    "tax_7702_actual",
                    period.tax_7702_actual,
                    pid.clone(),
                    context.policy_month,
                    "tax_7702_actual",
                ),
                InputRef::calc(
                    "tax_7702_limit",
                    period.tax_7702_limit,
                    pid.clone(),
                    context.policy_month,
                    "tax_7702_limit",
                ),
            ],
        );
        if period.tax_7702_excess > 0.0 {
            rec = rec.with_note(format!("failing by {:.2}", period.tax_7702_excess));
        }
        self.record_trace(rec);
    }

    /// Record calculations for `CycleStep::RecordEndOfPeriod`.
    ///
    /// Emits `eom_account_value` and `eom_inforce`. Because this step
    /// advances the month counter (`state.advance_month()`), values are
    /// captured *before* advance but written with the current policy
    /// month — consistent with the rest of the period.
    pub(crate) fn trace_record_end_of_period(
        &self,
        context: &CycleContext,
        state: &PolicyState,
        period: &MonthlyPeriod,
    ) {
        let Some(pid) = trace_policy_id(self, context) else {
            return;
        };
        let basis = context_basis(context);

        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "eom_account_value",
            period.eom_account_value,
            CyclePhase::RecordEom,
            basis,
            "eom_account_value = {account_value} * {inforce}",
            vec![
                InputRef::state("account_value", state.account_value, "account_value"),
                InputRef::state("inforce", state.inforce, "inforce"),
            ],
        ));
        let bom_inforce = if period.mortality_rate < 1.0 && period.lapse_rate < 1.0 {
            period.eom_inforce / ((1.0 - period.mortality_rate) * (1.0 - period.lapse_rate))
        } else {
            period.eom_inforce
        };
        self.record_trace(CalculationRecord::derived(
            &pid,
            context.policy_month,
            "eom_inforce",
            period.eom_inforce,
            CyclePhase::RecordEom,
            basis,
            "eom_inforce = {bom_inforce} * (1 - {mortality_rate}) * (1 - {lapse_rate_effective})",
            vec![
                InputRef::calc(
                    "bom_inforce",
                    bom_inforce,
                    pid.clone(),
                    context.policy_month,
                    "bom_inforce",
                ),
                InputRef::calc(
                    "mortality_rate",
                    period.mortality_rate,
                    pid.clone(),
                    context.policy_month,
                    "mortality_rate",
                ),
                InputRef::calc(
                    "lapse_rate_effective",
                    period.lapse_rate,
                    pid.clone(),
                    context.policy_month,
                    "lapse_rate_effective",
                ),
            ],
        ));
    }
}

/// Returns the policy id to record against, or None if no trace should be
/// emitted for this invocation. Consolidates the "skip" conditions:
/// no collector attached, empty policy_id (non-ALM caller), or policy
/// outside the filter set.
fn trace_policy_id(engine: &FlexibleProductEngine, context: &CycleContext) -> Option<String> {
    if context.policy_id.is_empty() || !engine.should_trace(&context.policy_id) {
        return None;
    }
    Some(context.policy_id.clone())
}

/// Pull the projection basis off the context. Trace records are
/// keyed by basis so the audit reader can disambiguate outer-loop
/// (Current) records from inner-loop (Guaranteed) records that share
/// the same `(month, field)` key.
fn context_basis(context: &CycleContext) -> crate::ProjectionBasis {
    context.basis
}
