//! The whole-life policy loan in the block (`spec/policy-loans` D-7, D-9).
//!
//! A policy whose contract carries a [`PolicyLoan`] is stepped as
//! `Loaned { family, terms }`; one without is stepped as the bare family, so a
//! product that offers no loans runs exactly the code it ran before. The
//! loan's month then overlays the family's period.

use actuarial_math::error::ActuarialResult;
use actuarial_math::fixed::ProjectionAssumptions;
use actuarial_math::policy_month::loan::{
    Collateral, LoanFlows, Loaned, LoanedInputs, LoanedState,
};
use actuarial_math::policy_month::{
    DiscreteDecrementDraws, MonthStep, PolicyMonthState, PremiumTerms, step_month_with_decrement,
};
use flexible_engine::MonthlyPeriod;
use flexible_engine::output::LoanPeriodDetail;

use super::types::PolicyLoan;

/// A family's month and, when the policy carries one, its loan's.
pub(super) type SteppedMonth<F> = (MonthStep<F>, Option<LoanFlows>);

/// One month of `family` on the driver, wrapped in the policy's loan when it
/// carries one. The loan is written back into `loan`; the family's state into
/// `state`, as the bare step writes it.
#[expect(clippy::too_many_arguments)]
pub(super) fn step_family<F>(
    family: &F,
    state: &mut PolicyMonthState<F::State>,
    loan: Option<&mut PolicyLoan>,
    utilization: f64,
    assumptions: &ProjectionAssumptions,
    premium: PremiumTerms,
    inputs: &F::Inputs,
    draws: Option<DiscreteDecrementDraws>,
) -> ActuarialResult<Option<SteppedMonth<F::Flows>>>
where
    F: Collateral,
    F::State: Clone,
    F::Inputs: Clone,
{
    let Some(pl) = loan else {
        return Ok(
            step_month_with_decrement(family, state, assumptions, premium, inputs, draws)?
                .map(|s| (s, None)),
        );
    };
    let mut loaned = PolicyMonthState {
        inforce: state.inforce,
        clock: state.clock,
        rates: state.rates,
        contract: LoanedState {
            contract: state.contract.clone(),
            loan: pl.loan,
        },
    };
    let wrapped = Loaned {
        family,
        terms: &pl.terms,
    };
    let step = step_month_with_decrement(
        &wrapped,
        &mut loaned,
        assumptions,
        premium,
        &LoanedInputs {
            contract: inputs.clone(),
            utilization,
        },
        draws,
    )?;
    state.inforce = loaned.inforce;
    state.clock = loaned.clock;
    state.rates = loaned.rates;
    state.contract = loaned.contract.contract;
    pl.loan = loaned.contract.loan;
    Ok(step.map(|s| {
        let (s, l) = s.split();
        (s, Some(l))
    }))
}

/// Where a family's own balance goes when an overloan surrenders it (DQ-2):
/// into the at-lapse field its surrenders already use.
#[derive(Debug, Clone, Copy)]
pub(super) enum Release {
    /// Plain whole life releases nothing beside the surrender value.
    None,
    /// ISWL's fund, into `av_released_at_lapse`, a negative fund into the
    /// uncollected charges as a lapsing negative fund is.
    Fund,
    /// Par WL's deposits, paid in cash with the surrender (`deposit_paid`).
    Deposits,
}

/// Overlay the loan's month on the family's period (D-9). At an overloan the
/// driver paid nothing (it ended through `Expires`), so the surrender the loan
/// paid is folded into the surrender fields here, and the family's closing
/// balance is zero because nobody is left holding it.
pub(super) fn apply_loan(period: &mut MonthlyPeriod, l: &LoanFlows, release: Release) {
    period.loan_interest = l.interest;
    period.loan_balance = l.balance;
    period.overloan = l.overloaned;
    period.loan_advanced = l.advanced;
    period.loan_repaid = l.repaid;
    period.loan_released_at_death = l.released_at_death;
    period.loan_released_at_surrender = l.released_at_surrender;
    period.loan_released_at_maturity = l.released_at_maturity;
    period.loan_loss = l.loss;
    if l.overloaned {
        period.surrender_benefits += l.overloan_surrender_benefit;
        period.eom_account_value = 0.0;
        let r = l.family_released_at_overloan;
        match release {
            Release::None => {}
            Release::Fund => {
                period.av_released_at_lapse += r.max(0.0);
                period.uncollected_fund_charges += r.min(0.0);
            }
            Release::Deposits => {
                period.deposit_paid += r;
                if let Some(d) = period.par_wl.as_deref_mut() {
                    d.deposit_paid_at_lapse += r;
                }
            }
        }
    }
    period.policy_loan = Some(Box::new(LoanPeriodDetail {
        principal: l.principal,
        capitalised_interest: l.capitalised,
        accrued_interest: l.accrued,
        value: l.loan_value,
        target: l.target,
        overloan_surrender_benefit: l.overloan_surrender_benefit,
    }));
}
