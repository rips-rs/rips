//! The policy-month driver (ADR-005, `spec/policy-month-driver`).
//!
//! One function advances one policy one month for every product family that
//! is built on it. The driver owns the part of the month every product has —
//! the clock, the premium-due rule, the monthly conversion, the decrement
//! order, maturity and retirement, the in-force floor — and states each once
//! ([`conventions`]). A product family owns its contract mechanics behind
//! [`ContractFamily`]: it says what the month's death benefit, surrender value
//! and annual lapse rate are, and whether the contract ends. It cannot change
//! the conversion or the decrement order.
//!
//! Dispatch is static: `step_month::<FixedProductSpec>` compiles to its own
//! function with `()` for everything term and whole life do not have.
//!
//! UL keeps its own cycle in `flexible-engine` (issue #226).

pub mod conventions;
pub mod deferred_annuity;
pub mod deposit;
pub mod dividend;
pub mod fund;
pub mod iswl;
pub mod iswl_template;
pub mod loan;
pub mod par_wl;
pub mod par_wl_template;
mod params;
mod rila;
pub mod schedule;

use crate::error::{ActuarialError, ActuarialResult};
use crate::fixed::ProjectionAssumptions;

pub use conventions::{
    DecrementMode, DecrementStream, DiscreteDecrementDraws, INFORCE_FLOOR, RateMemo,
    RealizedDecrement, annual_lapse, annual_mortality, decrement, decrement_stochastic,
    discrete_uniform, modal_premium_due, monthly_rate_memo,
};

/// Where a policy is in its life.
///
/// `policy_month` is the month about to be stepped, 1 at issue, and
/// `attained_age_months` is the age at the start of that month — so month 1 is
/// exactly the issue age. The driver advances both (REQ-105).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PolicyClock {
    /// The policy month about to be stepped (1-indexed).
    pub policy_month: u32,
    /// Attained age in months at the start of `policy_month`.
    pub attained_age_months: u32,
    /// The policy's issue year, for a generational mortality table
    /// (`spec/generational-mortality-improvement`); `None` when unknown.
    pub issue_year: Option<u32>,
}

impl PolicyClock {
    /// A policy at issue: month 1, at its issue age.
    pub fn at_issue(issue_age: u32, issue_year: Option<u32>) -> Self {
        Self {
            policy_month: 1,
            attained_age_months: issue_age * 12,
            issue_year,
        }
    }

    /// The policy year `policy_month` falls in (1-indexed).
    #[inline]
    pub fn policy_year(&self) -> u32 {
        self.policy_month.saturating_sub(1) / 12 + 1
    }

    /// Whether `policy_month` is the first month of a policy year.
    #[inline]
    pub fn is_anniversary(&self) -> bool {
        self.policy_month.saturating_sub(1).is_multiple_of(12)
    }

    /// The calendar year of the policy year, when the issue year is known.
    #[inline]
    pub fn calendar_year(&self) -> Option<u32> {
        self.issue_year.map(|iy| iy + self.policy_year() - 1)
    }
}

/// Everything a policy carries between months: survivorship, the clock, and
/// the family's own state (`()` for term and whole life).
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyMonthState<S> {
    /// Survivorship: 1.0 at issue, the expected fraction still in force.
    pub inforce: f64,
    pub clock: PolicyClock,
    /// The month's rate conversions, remembered (`spec/ul-driver` D-5). A
    /// caller that rebuilds this state each month carries the memo across
    /// months itself, or it never hits.
    pub rates: RateMemo,
    pub contract: S,
}

impl<S: Default> PolicyMonthState<S> {
    /// A policy at issue: month 1, fully in force, at its issue age.
    pub fn at_issue(issue_age: u32) -> Self {
        Self {
            inforce: 1.0,
            clock: PolicyClock::at_issue(issue_age, None),
            rates: RateMemo::default(),
            contract: S::default(),
        }
    }
}

impl<S> PolicyMonthState<S> {
    #[inline]
    pub fn is_inforce(&self) -> bool {
        self.inforce >= INFORCE_FLOOR
    }
}

/// The policy's premium terms: the annual premium and the payment mode
/// (payments per year). The driver applies the premium-due rule.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PremiumTerms {
    pub annual: f64,
    pub mode: u32,
}

/// The month's premium as the driver states it, before the family says whether
/// one is payable: the terms, and the amount the premium-due rule makes due
/// this month (zero in a month the mode skips). A family with a fund needs it
/// inside its month to credit the premium and to charge modal COI
/// (`spec/iswl` D-2). The driver still decides the reported premium.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PremiumDue {
    pub terms: PremiumTerms,
    /// Due this month by `conventions::modal_premium_due`, per policy in force.
    pub due: f64,
}

/// A product family: the few things a month asks of any contract.
pub trait ContractFamily {
    /// What the contract carries between months, per unit in force.
    /// `()` for term and whole life.
    type State;
    /// The month's rates from the ALM (REQ-604). `()` for term and whole life.
    type Inputs;
    /// The family's own per-unit amounts for the month, beyond the ones every
    /// family has. `()` for term and whole life.
    type Unit;
    /// Those amounts as expected flows, once the driver has decremented.
    type Flows;

    fn product_id(&self) -> &str;
    fn issue_age(&self) -> u32;
    /// Called on the first month only (REQ-108).
    fn validate(&self) -> ActuarialResult<()>;

    /// Whether `contract_month` needs the month's mortality rate
    /// (`spec/par-wl` D-2). A family that does not gets `None` and keeps the
    /// driver's original order, the lookup after its month; the constant is
    /// resolved at compile time, so that path is the one it always had.
    const SEES_MORTALITY: bool = false;

    /// The contract's month, per unit in force, before decrements.
    /// `None` when the contract has already ended: the driver retires the
    /// policy and returns no step.
    ///
    /// `annual_mortality` is, WHERE [`Self::SEES_MORTALITY`], the annual rate
    /// the driver will apply this month, for the clock's policy year, after
    /// the policy's underwriting (`spec/par-wl` D-2); `None` when the table
    /// has none, and the driver raises that error itself only if the
    /// contract has a month. Always `None` for any other family.
    fn contract_month(
        &self,
        clock: &PolicyClock,
        state: &mut Self::State,
        inputs: &Self::Inputs,
        base_annual_lapse: f64,
        premium: &PremiumDue,
        annual_mortality: Option<f64>,
    ) -> ActuarialResult<Option<ContractMonth<Self::Unit>>>;

    /// The family's own amounts as expected flows (REQ-104 for the extras).
    fn flows(&self, unit: &Self::Unit, decrements: &Decrements) -> Self::Flows;
}

/// What the contract says about one month, per unit in force.
#[derive(Debug, Clone, PartialEq)]
pub struct ContractMonth<U> {
    pub premium_payable: bool,
    pub death_benefit: f64,
    pub surrender_value: f64,
    /// The annual lapse rate after the family's adjustment (REQ-603). The
    /// driver converts it; the family cannot.
    pub annual_lapse: f64,
    pub ending: Option<Ending>,
    pub unit: U,
}

/// How a contract ends this month.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Ending {
    /// Off the books at the end of this month with no payment (end of term).
    Expires,
    /// Pays `benefit` per unit to this month's survivors, then off the books.
    Matures { benefit: f64 },
}

/// The month's decrements, as expected counts on the in-force.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decrements {
    pub bom: f64,
    pub deaths: f64,
    pub lapses: f64,
    pub eom: f64,
}

/// What one month produced. Every flow is an expected amount — survivorship
/// times the contractual amount — as in the annual engine's `CashFlowPeriod`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MonthStep<F> {
    /// The policy month this step covered (1-indexed).
    pub policy_month: u32,
    /// In force at the start of the month.
    pub bom_inforce: f64,
    /// Expected premium: in force at the start of the month × premium due.
    pub premium: f64,
    /// Death benefit this month, per unit.
    pub death_benefit: f64,
    /// Expected death claims: `bom_inforce × q_m × death_benefit`.
    pub death_claims: f64,
    /// Surrender value this month, per unit.
    pub surrender_value: f64,
    /// Expected surrender benefits: survivors of death × `w_m` × surrender value.
    pub surrender_benefits: f64,
    /// At maturity: the benefit to the survivors of the month.
    pub maturity_benefit: f64,
    /// In force at the end of the month, before any retirement.
    pub eom_inforce: f64,
    /// The monthly mortality rate applied.
    pub mortality_rate: f64,
    /// The monthly lapse rate applied.
    pub lapse_rate: f64,
    /// Realized discrete decrement outcome (`ExpectedFractional` unless stepped stochastically).
    pub realized_decrement: RealizedDecrement,
    /// The family's own flows.
    pub contract: F,
}

impl<F> MonthStep<F> {
    /// Realized (or expected fractional) death and lapse counts for this month.
    ///
    /// Preserves exact `bom * (1.0 - q_m) * w_m` left-to-right multiplication order
    /// for `ExpectedFractional` so downstream DA AV releases and Par WL expenses
    /// remain 0-ULP bit-identical (`spec/discrete-stochastic-decrements` REQ-201).
    #[inline]
    pub fn realized_deaths_and_lapses(&self) -> (f64, f64) {
        match self.realized_decrement {
            RealizedDecrement::ExpectedFractional => (
                self.bom_inforce * self.mortality_rate,
                (self.bom_inforce * (1.0 - self.mortality_rate)) * self.lapse_rate,
            ),
            RealizedDecrement::Died => (self.bom_inforce, 0.0),
            RealizedDecrement::Lapsed => (0.0, self.bom_inforce),
            RealizedDecrement::Survived => (0.0, 0.0),
        }
    }
}

impl<A, B> MonthStep<(A, B)> {
    /// A month of a wrapped family as the bare family's month and the
    /// wrapper's own flows, so the bare family's readers serve it unchanged
    /// (`spec/policy-loans` D-7).
    pub fn split(self) -> (MonthStep<A>, B) {
        let (a, b) = self.contract;
        (
            MonthStep {
                policy_month: self.policy_month,
                bom_inforce: self.bom_inforce,
                premium: self.premium,
                death_benefit: self.death_benefit,
                death_claims: self.death_claims,
                surrender_value: self.surrender_value,
                surrender_benefits: self.surrender_benefits,
                maturity_benefit: self.maturity_benefit,
                eom_inforce: self.eom_inforce,
                mortality_rate: self.mortality_rate,
                lapse_rate: self.lapse_rate,
                realized_decrement: self.realized_decrement,
                contract: a,
            },
            b,
        )
    }
}

/// Advance one policy one month using deterministic fractional survivorship.
///
/// Returns `None` once the policy is off the books — its contract ended, or it
/// decremented below the in-force floor — and leaves the state with
/// `inforce = 0` so the caller drops it. Validation runs on the first step
/// only, as the annual engine validates once per projection.
#[inline]
pub fn step_month<C: ContractFamily>(
    contract: &C,
    state: &mut PolicyMonthState<C::State>,
    assumptions: &ProjectionAssumptions,
    premium: PremiumTerms,
    inputs: &C::Inputs,
) -> ActuarialResult<Option<MonthStep<C::Flows>>> {
    step_month_inner(contract, state, assumptions, premium, inputs, None)
}

/// Advance one policy one month with optional discrete stochastic decrement draws (`#451`).
///
/// When `draws` is `None`, executes the exact `ExpectedFractional` arithmetic unchanged with
/// zero state cloning. When `draws` is `Some(d)`, validates finiteness of `state.inforce`,
/// rates, draws, and kernel outputs and rolls back `state` atomically on any error (including
/// rate-memo updates and family state mutations performed during `contract_month`).
pub fn step_month_with_decrement<C: ContractFamily>(
    contract: &C,
    state: &mut PolicyMonthState<C::State>,
    assumptions: &ProjectionAssumptions,
    premium: PremiumTerms,
    inputs: &C::Inputs,
    draws: Option<DiscreteDecrementDraws>,
) -> ActuarialResult<Option<MonthStep<C::Flows>>>
where
    C::State: Clone,
{
    let Some(d) = draws else {
        return step_month_inner(contract, state, assumptions, premium, inputs, None);
    };
    let saved = state.clone();
    let res = step_month_inner(contract, state, assumptions, premium, inputs, Some(d));
    if res.is_err() {
        *state = saved;
    }
    res
}

fn step_month_inner<C: ContractFamily>(
    contract: &C,
    state: &mut PolicyMonthState<C::State>,
    assumptions: &ProjectionAssumptions,
    premium: PremiumTerms,
    inputs: &C::Inputs,
    draws: Option<DiscreteDecrementDraws>,
) -> ActuarialResult<Option<MonthStep<C::Flows>>> {
    let clock = state.clock;
    if clock.policy_month == 0 {
        return Err(ActuarialError::Validation(format!(
            "{}: policy_month must be >= 1 (1-indexed), got 0",
            contract.product_id()
        )));
    }
    if clock.policy_month == 1 {
        contract.validate()?;
    }
    if let Some(d) = draws
        && (!state.inforce.is_finite() || !d.mortality.is_finite() || !d.lapse.is_finite())
    {
        return Err(ActuarialError::Validation(format!(
            "{}: non-finite inforce ({}) or decrement draws ({}, {}) at month {}",
            contract.product_id(),
            state.inforce,
            d.mortality,
            d.lapse,
            clock.policy_month
        )));
    }
    // REQ-107 — below the floor the policy is off the books.
    if !state.is_inforce() {
        state.inforce = 0.0;
        return Ok(None);
    }

    let issue_age = contract.issue_age();
    let year = clock.policy_year();
    let base_annual_lapse = annual_lapse(assumptions.lapse, issue_age, year);
    // DEC-2 — the premium-due rule, stated here once and shown to the family.
    let premium = PremiumDue {
        terms: premium,
        due: modal_premium_due(premium.annual, premium.mode, clock.policy_month),
    };

    // The contract's month comes before the mortality lookup, so a contract
    // that has already ended retires without asking for a rate it will not
    // use — the order the fixed step had before it moved here. A family that
    // sees the rate (`spec/par-wl` D-2) has it looked up first; a missing one
    // is still an error only for a contract that has a month.
    let lookup = || {
        annual_mortality(
            assumptions.mortality,
            assumptions.underwriting,
            issue_age,
            &clock,
        )
    };
    let seen = if C::SEES_MORTALITY { lookup() } else { None };
    let Some(month) = contract.contract_month(
        &clock,
        &mut state.contract,
        inputs,
        base_annual_lapse,
        &premium,
        seen,
    )?
    else {
        state.inforce = 0.0;
        return Ok(None);
    };

    // REQ-109 — no substitute rate.
    let annual_qx = if C::SEES_MORTALITY { seen } else { lookup() };
    let annual_qx = annual_qx.ok_or_else(|| {
        ActuarialError::Validation(format!(
            "{}: mortality rate not available for issue age {} policy year {}",
            contract.product_id(),
            issue_age,
            year
        ))
    })?;
    if draws.is_some() && (!annual_qx.is_finite() || !month.annual_lapse.is_finite()) {
        return Err(ActuarialError::Validation(format!(
            "{}: non-finite annual decrement rate (qx={annual_qx}, lapse={}) at month {}",
            contract.product_id(),
            month.annual_lapse,
            clock.policy_month
        )));
    }
    // DEC-1 — both rates to the month.
    let q_m = monthly_rate_memo(&mut state.rates.mortality, annual_qx);
    let w_m = monthly_rate_memo(&mut state.rates.lapse, month.annual_lapse);

    let bom = state.inforce;
    // DEC-2 — premium paid by the in-force at the start of the month, while
    // the contract says one is payable.
    let premium = if month.premium_payable {
        bom * premium.due
    } else {
        0.0
    };
    let (deaths, lapses, eom, realized_decrement) = match draws {
        None => {
            // DEC-3 — deaths on the start-of-month in-force, at the month's death
            // benefit. Each decrement through the kernel's primitive (`spec/ul-driver` D-15).
            let (deaths, survivors_of_death) = decrement(bom, q_m);
            // DEC-4 — lapses among the survivors of death, at the surrender value.
            let (lapses, eom) = decrement(survivors_of_death, w_m);
            (deaths, lapses, eom, RealizedDecrement::ExpectedFractional)
        }
        Some(d) => {
            if !q_m.is_finite() || !w_m.is_finite() {
                return Err(ActuarialError::Validation(format!(
                    "{}: non-finite monthly decrement rate (q_m={q_m}, w_m={w_m}) at month {}",
                    contract.product_id(),
                    clock.policy_month
                )));
            }
            let (deaths, survivors_of_death) = decrement_stochastic(bom, q_m, d.mortality);
            if !deaths.is_finite() || !survivors_of_death.is_finite() {
                return Err(ActuarialError::Validation(format!(
                    "{}: non-finite mortality decrement outcome at month {}",
                    contract.product_id(),
                    clock.policy_month
                )));
            }
            if deaths > 0.0 {
                (deaths, 0.0, 0.0, RealizedDecrement::Died)
            } else {
                let (lapses, eom) = decrement_stochastic(survivors_of_death, w_m, d.lapse);
                if !lapses.is_finite() || !eom.is_finite() {
                    return Err(ActuarialError::Validation(format!(
                        "{}: non-finite lapse decrement outcome at month {}",
                        contract.product_id(),
                        clock.policy_month
                    )));
                }
                let realized = if lapses > 0.0 {
                    RealizedDecrement::Lapsed
                } else {
                    RealizedDecrement::Survived
                };
                (0.0, lapses, eom, realized)
            }
        }
    };
    let death_claims = deaths * month.death_benefit;
    let surrender_benefits = lapses * month.surrender_value;

    // DEC-5 — a maturing contract pays its survivors of the month.
    let maturity_benefit = match month.ending {
        Some(Ending::Matures { benefit }) => eom * benefit,
        _ => 0.0,
    };

    let decrements = Decrements {
        bom,
        deaths,
        lapses,
        eom,
    };
    let flows = contract.flows(&month.unit, &decrements);

    let step = MonthStep {
        policy_month: clock.policy_month,
        bom_inforce: bom,
        premium,
        death_benefit: month.death_benefit,
        death_claims,
        surrender_value: month.surrender_value,
        surrender_benefits,
        maturity_benefit,
        eom_inforce: eom,
        mortality_rate: q_m,
        lapse_rate: w_m,
        realized_decrement,
        contract: flows,
    };

    state.clock.policy_month = clock.policy_month + 1;
    state.clock.attained_age_months = clock.attained_age_months + 1;
    // REQ-106, REQ-107 — an ended contract or a sub-floor in-force retires.
    state.inforce = if month.ending.is_some() || eom < INFORCE_FLOOR {
        0.0
    } else {
        eom
    };

    Ok(Some(step))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_knows_its_year_and_its_anniversaries() {
        let at = |m| PolicyClock {
            policy_month: m,
            attained_age_months: 480,
            issue_year: Some(2020),
        };
        for (month, year, anniversary) in [
            (1, 1, true),
            (12, 1, false),
            (13, 2, true),
            (240, 20, false),
        ] {
            let c = at(month);
            assert_eq!(c.policy_year(), year, "month {month}");
            assert_eq!(c.is_anniversary(), anniversary, "month {month}");
            assert_eq!(c.calendar_year(), Some(2020 + year - 1), "month {month}");
        }
        assert_eq!(PolicyClock::at_issue(40, None).calendar_year(), None);
        assert_eq!(PolicyClock::at_issue(40, None).attained_age_months, 480);

        // Zero policy_month must not underflow on PolicyClock helpers.
        let zero = at(0);
        assert_eq!(zero.policy_year(), 1);
        assert!(zero.is_anniversary());
    }

    #[derive(Clone, Copy)]
    struct TestContract {
        end_mature: bool,
        lapse: f64,
    }
    impl ContractFamily for TestContract {
        type State = ();
        type Inputs = ();
        type Unit = ();
        type Flows = ();
        fn product_id(&self) -> &str {
            "T"
        }
        fn issue_age(&self) -> u32 {
            40
        }
        fn validate(&self) -> ActuarialResult<()> {
            Ok(())
        }
        fn contract_month(
            &self,
            _: &PolicyClock,
            _: &mut (),
            _: &(),
            base: f64,
            _: &PremiumDue,
            _: Option<f64>,
        ) -> ActuarialResult<Option<ContractMonth<()>>> {
            Ok(Some(ContractMonth {
                premium_payable: false,
                death_benefit: 100_000.0,
                surrender_value: 20_000.0,
                annual_lapse: if self.lapse == 0.0 { base } else { self.lapse },
                ending: self
                    .end_mature
                    .then_some(Ending::Matures { benefit: 50_000.0 }),
                unit: (),
            }))
        }
        fn flows(&self, _: &(), _: &Decrements) {}
    }

    fn mort_set(q: f64) -> crate::mortality::MortalityAssumptionSet {
        let tbl = crate::mortality::MortalityTable::new(vec![q; 25], 40, 44, 5, 0);
        crate::mortality::MortalityAssumptionSet::new(
            crate::mortality::PrecomputedMortalityTable::from_base_and_adjustments(&tbl, &[]),
        )
    }

    #[test]
    fn realized_deaths_and_lapses_matches_93_month_fractional_bits() {
        let (q_m, w_m) = (0.001_f64, 0.01_f64);
        let mut bom = 1.0_f64;
        for _ in 0..92 {
            let (_, surv) = decrement(bom, q_m);
            let (_, eom) = decrement(surv, w_m);
            bom = eom;
        }
        let step: MonthStep<()> = MonthStep {
            bom_inforce: bom,
            mortality_rate: q_m,
            lapse_rate: w_m,
            realized_decrement: RealizedDecrement::ExpectedFractional,
            ..Default::default()
        };
        let (d, l) = step.realized_deaths_and_lapses();
        assert_eq!(d.to_bits(), (bom * q_m).to_bits());
        assert_eq!(l.to_bits(), ((bom * (1.0 - q_m)) * w_m).to_bits());
        let da_rel = l * 10_000.0;
        let prod_rel = (bom * (1.0 - q_m)) * w_m * 10_000.0;
        assert_eq!(da_rel.to_bits(), prod_rel.to_bits());
        let wrapped = MonthStep {
            realized_decrement: RealizedDecrement::Lapsed,
            contract: ((), 7u8),
            ..Default::default()
        };
        let (inner, tag) = wrapped.split();
        assert_eq!(
            (inner.realized_decrement, tag),
            (RealizedDecrement::Lapsed, 7)
        );
    }

    #[test]
    fn step_month_with_decrement_validates_non_finite_and_preserves_fractional_bits() {
        let ms = mort_set(0.2);
        let a = ProjectionAssumptions::new(&ms, 0.04);
        let c = TestContract {
            end_mature: true,
            lapse: 0.3,
        };
        let prem = PremiumTerms {
            annual: 0.0,
            mode: 12,
        };
        let (mut s1, mut s2) = (
            PolicyMonthState::<()>::at_issue(40),
            PolicyMonthState::<()>::at_issue(40),
        );
        let r1 = step_month(&c, &mut s1, &a, prem, &()).unwrap().unwrap();
        let r2 = step_month_with_decrement(&c, &mut s2, &a, prem, &(), None)
            .unwrap()
            .unwrap();
        assert_eq!(r1, r2);
        assert_eq!(r1.realized_decrement, RealizedDecrement::ExpectedFractional);
        assert!(r1.maturity_benefit > 0.0 && r1.maturity_benefit < 50_000.0);
        // Non-finite inputs/rates rejected before mutating state.
        let bad_cases = [
            (
                f64::NAN,
                0.2,
                0.3,
                DiscreteDecrementDraws {
                    mortality: 0.1,
                    lapse: 0.1,
                },
            ),
            (
                1.0,
                0.2,
                0.3,
                DiscreteDecrementDraws {
                    mortality: f64::NAN,
                    lapse: 0.1,
                },
            ),
            (
                1.0,
                0.2,
                f64::NAN,
                DiscreteDecrementDraws {
                    mortality: 0.1,
                    lapse: 0.1,
                },
            ),
            (
                1.0,
                0.2,
                f64::INFINITY,
                DiscreteDecrementDraws {
                    mortality: 0.1,
                    lapse: 0.1,
                },
            ),
            // annual_lapse > 1.0 causes monthly_rate(annual_lapse) = 1 - (1 - w)^(1/12) -> NaN
            (
                1.0,
                0.2,
                1.5,
                DiscreteDecrementDraws {
                    mortality: 0.1,
                    lapse: 0.1,
                },
            ),
        ];
        for (inf, q, w, d) in bad_cases {
            let m = mort_set(q);
            let aa = ProjectionAssumptions::new(&m, 0.04);
            let cc = TestContract {
                end_mature: false,
                lapse: w,
            };
            let mut st = PolicyMonthState::<()>::at_issue(40);
            st.inforce = inf;
            let before = st.clone();
            let err = step_month_with_decrement(&cc, &mut st, &aa, prem, &(), Some(d));
            assert!(matches!(err, Err(ActuarialError::Validation(_))));
            assert_eq!(st.clock, before.clock);
            assert_eq!(st.rates, before.rates);
            if before.inforce.is_finite() {
                assert_eq!(st.inforce, before.inforce);
            } else {
                assert!(st.inforce.is_nan());
            }
        }
        // F2: missing mortality lookup after contract_month rolls back ISWL fund postings.
        let tbl_41 = crate::mortality::MortalityTable::new(vec![0.01; 25], 41, 45, 5, 0);
        let ms_41 = crate::mortality::MortalityAssumptionSet::new(
            crate::mortality::PrecomputedMortalityTable::from_base_and_adjustments(&tbl_41, &[]),
        );
        let a_41 = ProjectionAssumptions::new(&ms_41, 0.04);
        let iswl = crate::policy_month::iswl::IswlSpec {
            product_id: "ISWL_SP".into(),
            issue_age: 40,
            issue_year: None,
            face_amount: 10_000.0,
            premium_years: 1,
            cash_value_factors: vec![0.0; 100],
            fund: crate::policy_month::fund::FundTerms {
                face_amount: 10_000.0,
                units: 10.0,
                guaranteed_rate_monthly: 0.0,
                coi_rates_monthly_per_1000: vec![0.1; 80],
                coi_mode: crate::policy_month::fund::CoiMode::Modal,
                loads: crate::policy_month::fund::Loads::NetPremium {
                    net_premium_annual: 5_000.0,
                },
                offset_elected: false,
            },
        };
        let mut st_iswl = PolicyMonthState::<crate::policy_month::fund::Fund>::at_issue(40);
        let before_iswl = st_iswl.clone();
        let err_iswl = step_month_with_decrement(
            &iswl,
            &mut st_iswl,
            &a_41,
            PremiumTerms {
                annual: 5_000.0,
                mode: 1,
            },
            &0.0,
            Some(DiscreteDecrementDraws {
                mortality: 0.1,
                lapse: 0.1,
            }),
        );
        assert!(matches!(err_iswl, Err(ActuarialError::Validation(_))));
        assert_eq!(st_iswl, before_iswl);
        // Maturity pays only on survival.
        let surv = step_month_with_decrement(
            &c,
            &mut PolicyMonthState::at_issue(40),
            &a,
            prem,
            &(),
            Some(DiscreteDecrementDraws {
                mortality: 0.99,
                lapse: 0.99,
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            (
                surv.realized_decrement,
                surv.eom_inforce,
                surv.maturity_benefit
            ),
            (RealizedDecrement::Survived, 1.0, 50_000.0)
        );
        let died = step_month_with_decrement(
            &c,
            &mut PolicyMonthState::at_issue(40),
            &a,
            prem,
            &(),
            Some(DiscreteDecrementDraws {
                mortality: 0.0,
                lapse: 0.0,
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            (
                died.realized_decrement,
                died.eom_inforce,
                died.maturity_benefit,
                died.death_claims
            ),
            (RealizedDecrement::Died, 0.0, 0.0, 100_000.0)
        );
        // RunManifest & ExecutionSettingsRecord omit decrement_mode when None and tag DiscreteStochastic.
        let m_none = crate::common::RunManifest::new_completed(
            "r1".into(),
            chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            ".".into(),
        );
        assert!(
            serde_json::to_value(&m_none)
                .unwrap()
                .get("decrement_mode")
                .is_none()
        );
        let e_none = crate::common::ExecutionSettingsRecord::default();
        assert!(
            serde_json::to_value(&e_none)
                .unwrap()
                .get("decrement_mode")
                .is_none()
        );
        let mut m_some = m_none;
        m_some.decrement_mode = Some(DecrementMode::DiscreteStochastic { seed: 42 });
        let mut e_some = e_none;
        e_some.decrement_mode = Some(DecrementMode::DiscreteStochastic { seed: 42 });
        let want = serde_json::json!({"mode": "discrete_stochastic", "seed": 42});
        assert_eq!(
            serde_json::to_value(&m_some).unwrap().get("decrement_mode"),
            Some(&want)
        );
        assert_eq!(
            serde_json::to_value(&e_some).unwrap().get("decrement_mode"),
            Some(&want)
        );
    }

    #[test]
    fn discrete_stochastic_lln_and_concentration_variance_match_closed_form() {
        let q_ann = 0.30;
        let w_ann = 0.40;
        let q_m = conventions::monthly_rate(q_ann);
        let w_m = conventions::monthly_rate(w_ann);
        let ms = mort_set(q_ann);
        let a = ProjectionAssumptions::new(&ms, 0.04);
        let c = TestContract {
            end_mature: false,
            lapse: w_ann,
        };
        let prem = PremiumTerms {
            annual: 0.0,
            mode: 12,
        };
        let (mut died, mut lapsed, mut survived) = (0usize, 0usize, 0usize);
        let n_big = 20_000usize;
        let (mut sum_small, mut sum_big) = (0.0_f64, 0.0_f64);
        let n_small = 2_000usize;
        for s in 0..n_big as u32 {
            let d = DiscreteDecrementDraws::from_key(12345, s, "P0", 1);
            let step = step_month_with_decrement(
                &c,
                &mut PolicyMonthState::at_issue(40),
                &a,
                prem,
                &(),
                Some(d),
            )
            .unwrap()
            .unwrap();
            match step.realized_decrement {
                RealizedDecrement::Died => died += 1,
                RealizedDecrement::Lapsed => lapsed += 1,
                RealizedDecrement::Survived => survived += 1,
                RealizedDecrement::ExpectedFractional => unreachable!(),
            }
            if (s as usize) < n_small {
                sum_small += step.death_claims;
            }
            sum_big += step.death_claims;
        }
        let p_d = q_m;
        let p_l = (1.0 - q_m) * w_m;
        let p_s = (1.0 - q_m) * (1.0 - w_m);
        for (cnt, p) in [(died, p_d), (lapsed, p_l), (survived, p_s)] {
            let se = (p * (1.0 - p) / n_big as f64).sqrt();
            assert!(((cnt as f64 / n_big as f64) - p).abs() <= 4.0 * se);
        }
        let e_claim = 100_000.0 * p_d;
        let sigma = 100_000.0 * (p_d * (1.0 - p_d)).sqrt();
        assert!(
            (sum_small / n_small as f64 - e_claim).abs() <= 4.0 * sigma / (n_small as f64).sqrt()
        );
        assert!((sum_big / n_big as f64 - e_claim).abs() <= 4.0 * sigma / (n_big as f64).sqrt());
        // Herfindahl variance scaling: homogeneous (10 x 100k) vs top-heavy (9 x 10k + 1 x 910k).
        let hom = [100_000.0; 10];
        let top = [
            10_000.0, 10_000.0, 10_000.0, 10_000.0, 10_000.0, 10_000.0, 10_000.0, 10_000.0,
            10_000.0, 910_000.0,
        ];
        let exact_var = |fs: &[f64]| fs.iter().map(|f| f * f * p_d * (1.0 - p_d)).sum::<f64>();
        let sample_var = |fs: &[f64]| {
            let n = 4_000usize;
            let xs: Vec<f64> = (0..n as u32)
                .map(|s| {
                    fs.iter()
                        .enumerate()
                        .map(|(i, &f)| {
                            let u = discrete_uniform(
                                777,
                                s,
                                &format!("H{i}"),
                                1,
                                DecrementStream::Mortality,
                            );
                            decrement_stochastic(1.0, p_d, u).0 * f
                        })
                        .sum()
                })
                .collect();
            let mean = xs.iter().sum::<f64>() / n as f64;
            xs.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>() / (n - 1) as f64
        };
        let (vh_e, vt_e) = (exact_var(&hom), exact_var(&top));
        let (vh_s, vt_s) = (sample_var(&hom), sample_var(&top));
        assert!(vt_e > 8.0 * vh_e && vt_s > 6.0 * vh_s);
        assert!((vh_s / vh_e - 1.0).abs() < 0.15);
        assert!((vt_s / vt_e - 1.0).abs() < 0.25);
    }
}
