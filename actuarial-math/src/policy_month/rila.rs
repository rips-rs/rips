//! Index-linked RILA / NAIC ILVA contract-month step (`spec/rila`, ADR-005
//! amendment).
//!
//! Extracted from `policy_month/deferred_annuity.rs` (audit item C12) so the
//! separate index-term mechanics — point-to-point term-end crediting, optional
//! AG 54 Hypothetical Portfolio interim value, mid-term proportional withdrawal
//! scaling, and ROP / Model #805 MGSV settlement — stay cleanly isolated from
//! the VA/FA month body while sharing `DeferredAnnuityFamily` and
//! `ContractState::DeferredAnnuity`.

use crate::annuity::{RilaCrediting, rila};
use crate::error::{ActuarialError, ActuarialResult};
use crate::scenario::{AssetClass, VulReturnAssumption};

use super::deferred_annuity::{
    CreditState, DeferredAnnuityFamily, DeferredAnnuityMonth, DeferredAnnuityState,
    checked_gross_monthly_return, crediting_mismatch, mgsv_open, mgsv_roll, mgsv_take, surrender,
};
use super::{ContractMonth, Ending, PolicyClock, PremiumDue};

impl DeferredAnnuityFamily<'_> {
    /// One policy month for an index-linked RILA / NAIC ILVA contract (`spec/rila`).
    ///
    /// Routed separately from VA/FA so `SeparateAccount` and `Declared` remain
    /// bit-identical while RILA follows term-end index crediting, optional AG 54
    /// Hypothetical Portfolio interim value, proportional withdrawal scaling,
    /// and optional ROP death benefit / Model #805 MGSV floor.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn step_index_linked(
        &self,
        clock: &PolicyClock,
        state: &mut DeferredAnnuityState,
        rila_spec: &RilaCrediting,
        scenario_equity: Option<&VulReturnAssumption>,
        current_mvr: Option<f64>,
        base_annual_lapse: f64,
        premium: &PremiumDue,
    ) -> ActuarialResult<Option<ContractMonth<DeferredAnnuityMonth>>> {
        let spec = self.spec;
        let CreditState::IndexLinked {
            term_start_av,
            term_start_level,
            current_index_level,
            term_elapsed_months,
            term_index,
            initial_beta,
            term_start_mvr,
            rop_base,
            nonforfeiture_rate_monthly,
        } = &mut state.credit
        else {
            return Err(crediting_mismatch(spec));
        };

        let bom_account_value = state.account_value;
        let month = clock.policy_month;
        let year = clock.policy_year();
        let anniversary = clock.is_anniversary();
        let term_months = rila_spec.term_months();
        let ag54_active = rila_spec.ag54.is_some();
        let floor_active = spec.floor.is_some() && !ag54_active;

        // Lock term-start Market Value Rate (`mvr_0`) and align `initial_beta`
        // on the first month of a term when a live market rate is supplied.
        if *term_elapsed_months == 0
            && term_start_mvr.is_none()
            && let Some(ag54) = rila_spec.ag54
        {
            let mvr_0 = current_mvr.unwrap_or(ag54.mvr);
            *term_start_mvr = Some(mvr_0);
            if (mvr_0 - ag54.mvr).abs() > 1e-15 {
                let (beta, _) = rila::derivative_proxy(
                    rila_spec.strategy,
                    *term_start_level,
                    *term_start_level,
                    f64::from(rila_spec.term_years),
                    rila::Ag54Params { mvr: mvr_0, ..ag54 },
                );
                *initial_beta = beta;
            }
        }

        // 1. Consideration (single premium in policy year 1 / month 1).
        let premium_payable = year == 1;
        let consideration = if premium_payable { premium.due } else { 0.0 };
        if consideration > 0.0 {
            state.account_value += consideration;
            *term_start_av += consideration;
            if rila_spec.rop_death && spec.issue_age <= rila_spec.rop_max_age {
                *rop_base += consideration;
            }
            if floor_active {
                state.mgsv = mgsv_open(state.mgsv, consideration);
            }
        } else if *term_start_av <= 0.0 && state.account_value > 0.0 && *term_elapsed_months == 0 {
            *term_start_av = state.account_value;
        }

        // 2. Anniversary free-withdrawal allowance reset.
        if anniversary {
            state.free_wd_base = state.account_value;
            state.free_wd_remaining = spec.free_withdrawal_pct * state.free_wd_base;
        }

        // 3. Monthly index evolution and term-end index crediting (C6: never
        //    silently substitute 0% when a scenario series is truncated or when
        //    neither scenario equity nor deterministic index returns are given).
        let monthly_r = if let Some(scen) = scenario_equity {
            checked_gross_monthly_return(scen, AssetClass::Equity, month, &spec.product_code)?
        } else if rila_spec.index_returns.is_empty() && rila_spec.monthly_index_returns.is_empty() {
            return Err(ActuarialError::MissingData(format!(
                "{}: RILA step at month {month} has neither a bound scenario equity series \
                 nor deterministic index_returns/monthly_index_returns",
                spec.product_code
            )));
        } else {
            rila_spec.deterministic_monthly_return(month, *term_index)
        };
        *current_index_level = (*current_index_level * (1.0 + monthly_r)).max(0.0);
        *term_elapsed_months += 1;

        let is_term_end = *term_elapsed_months >= term_months;
        let mut fund_growth = 0.0;
        if is_term_end {
            let r_term = if scenario_equity.is_some() || !rila_spec.monthly_index_returns.is_empty()
            {
                if *term_start_level > 0.0 {
                    *current_index_level / *term_start_level - 1.0
                } else {
                    0.0
                }
            } else {
                rila_spec.deterministic_term_return(*term_index)
            };
            let g = rila_spec.strategy.credit_rate(r_term);
            let av_before = state.account_value;
            let av_after = (*term_start_av * (1.0 + g)).max(0.0);
            fund_growth = av_after - av_before;
            state.account_value = av_after;
        }

        // 4. Settlement basis: Book AV (term-end or non-AG54) or AG 54 interim value.
        let settlement_basis = if is_term_end {
            state.account_value
        } else if let Some(ag54) = rila_spec.ag54 {
            let mvr_0 = term_start_mvr.unwrap_or(ag54.mvr);
            let mvr_t = current_mvr.unwrap_or(ag54.mvr);
            rila::ag54_interim_value(
                rila_spec.strategy,
                *term_start_av,
                *initial_beta,
                *current_index_level,
                *term_start_level,
                *term_elapsed_months,
                term_months,
                mvr_0,
                mvr_t,
                rila::Ag54Params { mvr: mvr_t, ..ag54 },
            )
        } else {
            state.account_value
        };

        // 5. Elective withdrawals: term-end only under Book AV; any month under AG 54.
        let wd_allowed = is_term_end || ag54_active;
        let (w, wd_charge) =
            if wd_allowed && self.withdrawal_utilization > 0.0 && settlement_basis > 0.0 {
                let requested = self.withdrawal_utilization * state.free_wd_remaining;
                let w = requested.min(settlement_basis).max(0.0);
                let excess = (w - state.free_wd_remaining).max(0.0);
                let wd_charge = spec.surrender_charge_rate(year) * excess;
                if w > 0.0 {
                    let scale = (1.0 - w / settlement_basis).max(0.0);
                    *term_start_av *= scale;
                    *rop_base *= scale;
                    let av_before_wd = state.account_value;
                    if is_term_end || !ag54_active {
                        state.account_value = (av_before_wd - w).max(0.0);
                    } else {
                        // Mid-term AG 54 withdrawal: remaining Book AV tracks
                        // scaled IA; the difference between cash paid and Book AV
                        // reduction flows through `fund_growth` as realized
                        // interim market gain/loss so ledger accounts balance.
                        state.account_value = *term_start_av;
                        fund_growth += w - (av_before_wd - state.account_value);
                    }
                    state.free_wd_remaining = (state.free_wd_remaining - w).max(0.0);
                }
                (w, wd_charge)
            } else {
                (0.0, 0.0)
            };

        if floor_active {
            state.mgsv = mgsv_take(state.mgsv, w);
            state.mgsv = mgsv_roll(state.mgsv, *nonforfeiture_rate_monthly);
        }

        // 6. Death benefit and surrender value on post-withdrawal settlement basis.
        let settlement_after = (settlement_basis - w).max(0.0);
        let floor_opt = floor_active.then_some(state.mgsv);
        let rop_active = rila_spec.rop_death && spec.issue_age <= rila_spec.rop_max_age;
        let mut death_benefit = if rop_active {
            settlement_after.max(*rop_base)
        } else {
            settlement_after
        };
        if let Some(floor) = floor_opt {
            death_benefit = death_benefit.max(floor);
        }
        let (surrender_charge, surrender_value) = surrender(
            spec,
            year,
            settlement_after,
            state.free_wd_remaining,
            floor_opt,
        );

        // 7. Reset term accumulators at term-end.
        if is_term_end {
            *term_start_av = state.account_value;
            *term_start_level = *current_index_level;
            *term_elapsed_months = 0;
            *term_index += 1;
            if let Some(ag54) = rila_spec.ag54 {
                let next_mvr_0 = current_mvr.unwrap_or(ag54.mvr);
                *term_start_mvr = Some(next_mvr_0);
                let (beta, _) = rila::derivative_proxy(
                    rila_spec.strategy,
                    *term_start_level,
                    *term_start_level,
                    f64::from(rila_spec.term_years),
                    rila::Ag54Params {
                        mvr: next_mvr_0,
                        ..ag54
                    },
                );
                *initial_beta = beta;
            }
        }

        // 8. Exhaustion check.
        let av = state.account_value;
        let exhausted = av <= 0.0 && *rop_base <= 0.0;
        let ending = if !exhausted {
            None
        } else if floor_active && state.mgsv > 0.0 {
            Some(Ending::Matures {
                benefit: state.mgsv,
            })
        } else {
            Some(Ending::Expires)
        };

        Ok(Some(ContractMonth {
            premium_payable,
            death_benefit,
            surrender_value,
            annual_lapse: base_annual_lapse,
            ending,
            unit: DeferredAnnuityMonth {
                bom_account_value,
                withdrawal: w,
                withdrawal_surrender_charge: wd_charge,
                fund_growth,
                surrender_charge,
                eom_account_value: av,
                ..Default::default()
            },
        }))
    }
}
