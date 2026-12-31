//! The policy loan (`spec/policy-loans` D-2).
//!
//! A loan on a whole-life contract, secured by its cash surrender value. It is
//! held in three parts (REQ-102): what was advanced and not repaid, the interest
//! capitalised at past anniversaries, and the interest accrued since the last.
//! Interest compounds monthly on the whole balance (Q-4) and is capitalised at
//! each anniversary, none of it paid in cash (O-6). Each month the principal is
//! reset to a target share of the security (O-2, O-2b), an advance stopping at
//! the loan value (REQ-203); an overloan is tested on notice (Q-7).
//!
//! The component names no product: it is given the security, the terms and the
//! utilization, and reports the month (REQ-106). `Loaned` (D-3) is what puts it
//! on a family.

use crate::error::{ActuarialError, ActuarialResult};

use super::{ContractFamily, ContractMonth, Decrements, Ending, PolicyClock, PremiumDue};

/// The loan's terms, resolved at load: the product's, or the policy's
/// wholesale (REQ-105). Rates are converted once, here.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoanTerms {
    pub annual_rate: f64,
    /// `(1 + annual_rate)^(1/12) − 1` (Q-4).
    pub monthly_rate: f64,
    /// ISWL only: the monthly rate the loaned part of the fund earns,
    /// `max(annual_rate − loaned_fund_spread, guaranteed)` converted (O-9).
    pub loaned_fund_monthly_rate: Option<f64>,
}

impl LoanTerms {
    /// Terms at a fixed annual loan rate in [0, 1) (O-5).
    pub fn new(annual_rate: f64) -> ActuarialResult<Self> {
        if !(0.0..1.0).contains(&annual_rate) {
            return Err(ActuarialError::Validation(format!(
                "loan rate {annual_rate} is outside [0, 1)"
            )));
        }
        Ok(Self {
            annual_rate,
            monthly_rate: monthly(annual_rate),
            loaned_fund_monthly_rate: None,
        })
    }

    /// ISWL's loaned-fund rate: the loan rate less `spread`, floored at the
    /// fund's guaranteed annual rate (O-9).
    pub fn with_loaned_fund_spread(
        mut self,
        spread: f64,
        guaranteed_annual: f64,
    ) -> ActuarialResult<Self> {
        if spread.is_nan() || spread < 0.0 {
            return Err(ActuarialError::Validation(format!(
                "loaned fund spread {spread} must not be negative"
            )));
        }
        let annual = (self.annual_rate - spread).max(guaranteed_annual);
        self.loaned_fund_monthly_rate = Some(monthly(annual));
        Ok(self)
    }
}

/// The parameter that offers loans (REQ-502).
pub const LOAN_RATE: &str = "loan_rate";
/// ISWL's spread of the loaned fund's rate under the loan rate (O-9).
pub const LOANED_FUND_SPREAD: &str = "loaned_fund_spread";

/// The loan terms a `[products.<CODE>]` section declares, or `None` when it
/// declares no `loan_rate` and so offers no loans (REQ-502). `fund_guarantee`
/// is ISWL's guaranteed annual rate: given, the section must also declare
/// `loaned_fund_spread`; not given, it must not. Errors name the product and
/// the parameter.
pub fn terms_from_section(
    kind: &str,
    code: &str,
    section: &crate::product::mappings::ProductSection,
    fund_guarantee: Option<f64>,
) -> ActuarialResult<Option<LoanTerms>> {
    let p = super::params::Params {
        kind,
        code,
        section,
    };
    let spread = p.number(LOANED_FUND_SPREAD)?;
    let Some(rate) = p.number(LOAN_RATE)? else {
        if spread.is_some() {
            return Err(p.invalid(LOANED_FUND_SPREAD, "is declared without 'loan_rate'"));
        }
        return Ok(None);
    };
    let terms =
        LoanTerms::new(rate).map_err(|_| p.invalid(LOAN_RATE, "must be a rate in [0, 1)"))?;
    match (fund_guarantee, spread) {
        (None, None) => Ok(Some(terms)),
        (None, Some(_)) => Err(p.invalid(
            LOANED_FUND_SPREAD,
            "is read only by an ISWL product; this kind has no loaned fund",
        )),
        (Some(_), None) => Err(p.missing(LOANED_FUND_SPREAD)),
        (Some(g), Some(s)) => terms
            .with_loaned_fund_spread(s, g)
            .map(Some)
            .map_err(|_| p.invalid(LOANED_FUND_SPREAD, "must not be negative")),
    }
}

#[inline]
fn monthly(annual: f64) -> f64 {
    crate::interest::monthly_equivalent(annual)
}

/// The loan per policy in force (REQ-102).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Loan {
    /// Advanced and not repaid.
    pub principal: f64,
    /// Interest added to the loan at past anniversaries.
    pub capitalised: f64,
    /// Interest since the last anniversary, not yet capitalised.
    pub accrued: f64,
}

/// One month of the loan, per policy in force.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LoanMonth {
    /// The balance at the start of the month.
    pub bom: f64,
    /// Moved from accrued to capitalised at this anniversary.
    pub capitalised: f64,
    /// Interest accrued this month.
    pub interest: f64,
    /// The balance a death, surrender, maturity or overloan this month
    /// releases: the start-of-month balance plus the month's interest.
    pub settled: f64,
    pub advanced: f64,
    pub repaid: f64,
    /// The target principal, `utilization × security` (zero with no reset).
    pub target: f64,
    /// The most the balance may be after an advance (REQ-203).
    pub loan_value: f64,
    /// The balance the month's survivors carry.
    pub eom: f64,
    pub overloaned: bool,
}

impl Loan {
    /// The loan balance: principal, capitalised and accrued interest.
    #[inline]
    pub fn balance(&self) -> f64 {
        self.principal + self.capitalised + self.accrued
    }

    /// The loan's month (D-2), after the family's own month has set
    /// `security`, the cash surrender value the loan is secured by.
    /// `utilization` at or below zero means no reset (REQ-206). A `maturing`
    /// month settles the loan against the maturity benefit: no test, no reset.
    pub fn month(
        &mut self,
        terms: &LoanTerms,
        clock: &PolicyClock,
        security: f64,
        utilization: f64,
        maturing: bool,
    ) -> LoanMonth {
        let bom = self.balance();
        // 1. Capitalise the year now ending, before this month's interest
        //    (DQ-5). Compounding is on the whole balance, so this changes the
        //    label, not the interest.
        let capitalised = if clock.is_anniversary() && clock.policy_month > 1 {
            std::mem::take(&mut self.accrued)
        } else {
            0.0
        };
        self.capitalised += capitalised;
        // 2. Accrue (REQ-103, Q-4).
        let interest = bom * terms.monthly_rate;
        self.accrued += interest;
        let settled = self.balance();

        let mut month = LoanMonth {
            bom,
            capitalised,
            interest,
            settled,
            eom: settled,
            ..LoanMonth::default()
        };
        // 3. Maturity settles the loan as it stands.
        if maturing {
            return month;
        }
        // 4. Overloan on notice: one more month's interest would take the
        //    balance past the security (Q-7).
        if settled > 0.0 && settled * (1.0 + terms.monthly_rate) > security {
            month.overloaned = true;
            return month;
        }
        // 5. The reset (REQ-202 … 206), on the principal only (O-2b).
        if utilization > 0.0 {
            let m = (clock.policy_month - 1) % 12 + 1;
            // Interest to the next anniversary, at least three months, so an
            // advance to the limit leaves a whole month's interest before the
            // notice test (DQ-3, amended 2026-11-06: at two months the
            // advance lands exactly on the threshold and rounding decides).
            let n = (12 - m as i32).max(3);
            let target = utilization * security.max(0.0);
            let loan_value = security.max(0.0) / (1.0 + terms.monthly_rate).powi(n);
            month.target = target;
            month.loan_value = loan_value;
            if self.principal < target {
                let room = (loan_value - settled).max(0.0);
                month.advanced = (target - self.principal).min(room);
                self.principal += month.advanced;
            } else if self.principal > target {
                month.repaid = self.principal - target;
                self.principal = target;
            }
        }
        // 6.
        month.eom = self.balance();
        month
    }
}

// ── The adaptor (D-3, D-4) ─────────────────────────────────────────────

/// What a family tells the loan it secures (D-4). The defaults are plain
/// whole life's: the security is the surrender value and nothing else is
/// paid or released beside it.
pub trait Collateral: ContractFamily {
    /// Paid beside `surrender_value` (and the death and maturity benefits) on
    /// a surrender, per policy: par WL's deposits. The loan's security is
    /// `surrender_value + beside`.
    fn beside(&self, _unit: &Self::Unit) -> f64 {
        0.0
    }

    /// The family's own balance a surrender releases, per policy: ISWL's
    /// fund, par WL's deposits. Reported at an overloan, which is a
    /// surrender (Q-3).
    fn released(&self, _unit: &Self::Unit) -> f64 {
        0.0
    }

    /// The family's month given the start-of-month loan. ISWL credits the
    /// loaned part of its fund (D-5); the others ignore the loan.
    #[allow(clippy::too_many_arguments)]
    fn secured_month(
        &self,
        clock: &PolicyClock,
        state: &mut Self::State,
        inputs: &Self::Inputs,
        base_annual_lapse: f64,
        premium: &PremiumDue,
        annual_mortality: Option<f64>,
        _loan_bom: f64,
        _terms: &LoanTerms,
    ) -> ActuarialResult<Option<ContractMonth<Self::Unit>>> {
        self.contract_month(
            clock,
            state,
            inputs,
            base_annual_lapse,
            premium,
            annual_mortality,
        )
    }
}

/// A family with a policy loan (D-3). A product that offers no loan is
/// stepped by its bare family, never by this.
#[derive(Debug, Clone, Copy)]
pub struct Loaned<'a, F> {
    pub family: &'a F,
    pub terms: &'a LoanTerms,
}

/// The family's state and the loan, per policy in force.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoanedState<S> {
    pub contract: S,
    pub loan: Loan,
}

/// The family's inputs and the month's utilization (REQ-504).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LoanedInputs<I> {
    pub contract: I,
    pub utilization: f64,
}

/// The month per policy in force: the family's, the loan's, and what the
/// flows need to settle the loan against each benefit.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LoanedUnit<U> {
    pub contract: U,
    pub loan: LoanMonth,
    pub loan_state: Loan,
    pub beside: f64,
    pub released: f64,
    pub death_benefit: f64,
    pub surrender_value: f64,
    /// The maturity benefit, in a maturing month.
    pub maturity_benefit: Option<f64>,
}

/// The loan's expected flows: the month times the decrements (D-3).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LoanFlows {
    /// The start-of-month balance on the start-of-month in-force.
    pub bom: f64,
    pub interest: f64,
    pub advanced: f64,
    pub repaid: f64,
    pub released_at_death: f64,
    /// Lapses, and the survivors of an overloan month (DQ-2).
    pub released_at_surrender: f64,
    pub released_at_maturity: f64,
    /// The gross surrender value paid to an overloan month's survivors,
    /// inside surrender benefits (Q-3, DQ-2).
    pub overloan_surrender_benefit: f64,
    /// The family's balance an overloan releases (D-4).
    pub family_released_at_overloan: f64,
    /// A released loan above what its benefit paid (REQ-301a).
    pub loss: f64,
    /// The balance the survivors carry; zero in a month the contract ends.
    pub balance: f64,
    /// Per policy, not scaled: the end-of-month state, as the death benefit is.
    pub principal: f64,
    pub capitalised: f64,
    pub accrued: f64,
    pub loan_value: f64,
    pub target: f64,
    pub overloaned: bool,
}

impl<F: Collateral> ContractFamily for Loaned<'_, F> {
    type State = LoanedState<F::State>;
    type Inputs = LoanedInputs<F::Inputs>;
    type Unit = LoanedUnit<F::Unit>;
    type Flows = (F::Flows, LoanFlows);

    const SEES_MORTALITY: bool = F::SEES_MORTALITY;

    fn product_id(&self) -> &str {
        self.family.product_id()
    }

    fn issue_age(&self) -> u32 {
        self.family.issue_age()
    }

    fn validate(&self) -> ActuarialResult<()> {
        self.family.validate()
    }

    fn contract_month(
        &self,
        clock: &PolicyClock,
        state: &mut Self::State,
        inputs: &Self::Inputs,
        base_annual_lapse: f64,
        premium: &PremiumDue,
        annual_mortality: Option<f64>,
    ) -> ActuarialResult<Option<ContractMonth<Self::Unit>>> {
        let loan_bom = state.loan.balance();
        let Some(month) = self.family.secured_month(
            clock,
            &mut state.contract,
            &inputs.contract,
            base_annual_lapse,
            premium,
            annual_mortality,
            loan_bom,
            self.terms,
        )?
        else {
            return Ok(None);
        };
        let beside = self.family.beside(&month.unit);
        let released = self.family.released(&month.unit);
        let maturity_benefit = match month.ending {
            Some(Ending::Matures { benefit }) => Some(benefit),
            _ => None,
        };
        let loan = state.loan.month(
            self.terms,
            clock,
            month.surrender_value + beside,
            inputs.utilization,
            maturity_benefit.is_some(),
        );
        // An overloan ends the contract (D-6): the driver retires it, paying
        // nothing itself; the flows pay the survivors.
        let ending = if loan.overloaned {
            Some(Ending::Expires)
        } else {
            month.ending
        };
        Ok(Some(ContractMonth {
            premium_payable: month.premium_payable,
            death_benefit: month.death_benefit,
            surrender_value: month.surrender_value,
            annual_lapse: month.annual_lapse,
            ending,
            unit: LoanedUnit {
                contract: month.unit,
                loan,
                loan_state: state.loan,
                beside,
                released,
                death_benefit: month.death_benefit,
                surrender_value: month.surrender_value,
                maturity_benefit,
            },
        }))
    }

    fn flows(&self, u: &Self::Unit, d: &Decrements) -> Self::Flows {
        let l = &u.loan;
        let b = l.settled;
        let short = |paid: f64| (b - paid - u.beside).max(0.0);
        let ends_matured = u.maturity_benefit.is_some();
        let ends_overloaned = l.overloaned;
        let mut f = LoanFlows {
            bom: d.bom * l.bom,
            interest: d.bom * l.interest,
            released_at_death: d.deaths * b,
            released_at_surrender: d.lapses * b,
            loss: d.deaths * short(u.death_benefit) + d.lapses * short(u.surrender_value),
            principal: u.loan_state.principal,
            capitalised: u.loan_state.capitalised,
            accrued: u.loan_state.accrued,
            loan_value: l.loan_value,
            target: l.target,
            overloaned: ends_overloaned,
            ..LoanFlows::default()
        };
        if let Some(benefit) = u.maturity_benefit {
            f.released_at_maturity = d.eom * b;
            f.loss += d.eom * short(benefit);
        } else if ends_overloaned {
            f.released_at_surrender += d.eom * b;
            f.overloan_surrender_benefit = d.eom * u.surrender_value;
            f.family_released_at_overloan = d.eom * u.released;
            f.loss += d.eom * short(u.surrender_value);
        } else {
            f.advanced = d.eom * l.advanced;
            f.repaid = d.eom * l.repaid;
            f.balance = d.eom * l.eom;
        }
        debug_assert!(!(ends_matured && ends_overloaned));
        (self.family.flows(&u.contract, d), f)
    }
}

/// Test helpers the families' own tests call with their own fixtures (T-104).
#[cfg(test)]
pub(crate) mod testing {
    use std::fmt::Debug;

    use super::*;
    use crate::fixed::ProjectionAssumptions;
    use crate::policy_month::{MonthStep, PolicyMonthState, PremiumTerms, step_month};

    fn scalars<F>(s: &MonthStep<F>) -> [(&'static str, f64); 10] {
        [
            ("bom_inforce", s.bom_inforce),
            ("premium", s.premium),
            ("death_benefit", s.death_benefit),
            ("death_claims", s.death_claims),
            ("surrender_value", s.surrender_value),
            ("surrender_benefits", s.surrender_benefits),
            ("maturity_benefit", s.maturity_benefit),
            ("eom_inforce", s.eom_inforce),
            ("mortality_rate", s.mortality_rate),
            ("lapse_rate", s.lapse_rate),
        ]
    }

    /// REQ-701 through the adaptor: `family` as `Loaned` with a zero loan and
    /// zero utilization is the bare family, bit for bit, every month to the
    /// end: every driver field by `f64::to_bits`, the family's flows and
    /// state by their `Debug` rendering (which tells `-0.0` from `0.0`), and
    /// every loan flow zero. Returns the months compared.
    pub(crate) fn loaned_with_no_loan_is_bare<F>(
        family: &F,
        start: PolicyMonthState<F::State>,
        a: &ProjectionAssumptions,
        premium: PremiumTerms,
        inputs: impl Fn(u32) -> F::Inputs,
    ) -> u32
    where
        F: Collateral,
        F::State: Clone + Debug,
        F::Flows: Debug,
    {
        let terms = LoanTerms::new(0.08).unwrap();
        let loaned = Loaned {
            family,
            terms: &terms,
        };
        let mut bare = start.clone();
        let mut with = PolicyMonthState {
            inforce: start.inforce,
            clock: start.clock,
            rates: Default::default(),
            contract: LoanedState {
                contract: start.contract,
                loan: Loan::default(),
            },
        };
        let mut months = 0;
        loop {
            let pm = bare.clock.policy_month;
            let b = step_month(family, &mut bare, a, premium, &inputs(pm)).unwrap();
            let l = step_month(
                &loaned,
                &mut with,
                a,
                premium,
                &LoanedInputs {
                    contract: inputs(pm),
                    utilization: 0.0,
                },
            )
            .unwrap();
            let (Some(b), Some(l)) = (b, l) else {
                assert_eq!(bare.inforce.to_bits(), with.inforce.to_bits(), "retired");
                return months;
            };
            assert_eq!(b.policy_month, l.policy_month);
            for ((name, x), (_, y)) in scalars(&b).into_iter().zip(scalars(&l)) {
                assert_eq!(x.to_bits(), y.to_bits(), "{name}, month {pm}");
            }
            assert_eq!(
                format!("{:?}", b.contract),
                format!("{:?}", l.contract.0),
                "family flows, month {pm}"
            );
            assert_eq!(l.contract.1, LoanFlows::default(), "loan flows, month {pm}");
            assert_eq!(
                format!("{:?}", bare.contract),
                format!("{:?}", with.contract.contract),
                "state, month {pm}"
            );
            assert_eq!(bare.inforce.to_bits(), with.inforce.to_bits());
            months += 1;
        }
    }

    /// D-3's reconciliation, every month to the end, ending months included:
    /// the start-of-month loan in force, plus interest, less every release,
    /// plus the net advance, is the balance the survivors carry. Returns the
    /// steps, for the caller's own checks.
    pub(crate) fn the_loan_reconciles<F>(
        family: &F,
        terms: &LoanTerms,
        start: PolicyMonthState<LoanedState<F::State>>,
        a: &ProjectionAssumptions,
        premium: PremiumTerms,
        inputs: impl Fn(u32) -> LoanedInputs<F::Inputs>,
    ) -> Vec<MonthStep<(F::Flows, LoanFlows)>>
    where
        F: Collateral,
    {
        let loaned = Loaned { family, terms };
        let mut state = start;
        let mut steps = Vec::new();
        let mut carried = state.inforce * state.contract.loan.balance();
        loop {
            let pm = state.clock.policy_month;
            let Some(step) = step_month(&loaned, &mut state, a, premium, &inputs(pm)).unwrap()
            else {
                return steps;
            };
            let f = &step.contract.1;
            let close = |x: f64, y: f64| (x - y).abs() <= 1e-9 * x.abs().max(y.abs()).max(1.0);
            assert!(
                close(f.bom, carried),
                "bom {} vs carried {carried}, month {pm}",
                f.bom
            );
            let rolled = f.bom + f.interest
                - f.released_at_death
                - f.released_at_surrender
                - f.released_at_maturity
                + f.advanced
                - f.repaid;
            assert!(
                close(rolled, f.balance),
                "{rolled} vs {}, month {pm}",
                f.balance
            );
            // The balance carried is what the next month starts from, unless
            // the policy retired.
            carried = if state.inforce > 0.0 { f.balance } else { 0.0 };
            if state.inforce > 0.0 {
                assert!(close(
                    state.inforce * state.contract.loan.balance(),
                    f.balance
                ));
            }
            steps.push(step);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clock(policy_month: u32) -> PolicyClock {
        PolicyClock {
            policy_month,
            attained_age_months: 45 * 12 + (policy_month - 1) % 12,
            issue_year: None,
        }
    }

    fn near(a: f64, b: f64) {
        assert!((a - b).abs() <= 1e-9 * b.abs().max(1.0), "{a} vs {b}");
    }

    fn terms() -> LoanTerms {
        LoanTerms::new(0.08).unwrap()
    }

    fn section(kind: &str, params: &str) -> crate::product::mappings::ProductSection {
        let mut s: crate::product::mappings::ProductSection =
            toml::from_str(&format!("kind = \"{kind}\"")).unwrap();
        s.params = toml::from_str(params).unwrap();
        s
    }

    const ISWL: &str = r#"
        premium_years = 100
        cash_value_factors = [0.0, 0.02, 0.04]
        guaranteed_rate = 0.03
        coi_rates = "iswl_coi"
        coi_rate_basis = "annual"
        coi_mode = "modal"
        load_design = "net_premium"
        net_premium_per_unit = "iswl_npu"
    "#;

    fn iswl(extra: &str) -> ActuarialResult<Option<LoanTerms>> {
        super::super::iswl_template::IswlTemplate::from_section(
            "ISWL_X",
            &section("iswl", &format!("{ISWL}\n{extra}")),
        )
        .map(|t| t.unwrap().loan)
    }

    fn whole_life(extra: &str) -> ActuarialResult<Option<LoanTerms>> {
        let t = crate::fixed::FixedProductTemplate::from_section(
            "WL_X",
            &section("whole_life", &format!("premium_years = 20\n{extra}")),
        )?;
        match t.unwrap() {
            crate::fixed::FixedProductTemplate::WholeLife { loan, .. } => Ok(loan),
            other => panic!("expected whole life, got {other:?}"),
        }
    }

    fn err(r: ActuarialResult<Option<LoanTerms>>) -> String {
        r.expect_err("the load should fail").to_string()
    }

    /// T-202: a product without `loan_rate` offers none; with it, the terms
    /// are converted once; a bad rate fails naming the product and the
    /// parameter.
    #[test]
    fn a_whole_life_section_offers_loans_only_by_declaring_a_rate() {
        assert_eq!(whole_life("").unwrap(), None);
        assert_eq!(
            whole_life("loan_rate = 0.08").unwrap(),
            Some(LoanTerms::new(0.08).unwrap())
        );
        for bad in ["loan_rate = 1.0", "loan_rate = -0.01", "loan_rate = \"x\""] {
            let e = err(whole_life(bad));
            assert!(e.contains("WL_X") && e.contains("loan_rate"), "{bad}: {e}");
        }
        let e = err(whole_life("loan_rate = 0.08\nloaned_fund_spread = 0.02"));
        assert!(
            e.contains("WL_X") && e.contains("loaned_fund_spread"),
            "{e}"
        );
    }

    /// T-202: ISWL needs the spread with the rate, and the loaned fund's rate
    /// is floored at the fund's guarantee.
    #[test]
    fn an_iswl_section_needs_the_spread_with_the_rate() {
        assert_eq!(iswl("").unwrap(), None);
        let e = err(iswl("loan_rate = 0.06"));
        assert!(
            e.contains("ISWL_X") && e.contains("loaned_fund_spread"),
            "{e}"
        );
        let e = err(iswl("loaned_fund_spread = 0.02"));
        assert!(
            e.contains("ISWL_X") && e.contains("loaned_fund_spread"),
            "{e}"
        );
        let e = err(iswl("loan_rate = 0.06\nloaned_fund_spread = -0.02"));
        assert!(
            e.contains("ISWL_X") && e.contains("loaned_fund_spread"),
            "{e}"
        );
        let t = iswl("loan_rate = 0.06\nloaned_fund_spread = 0.02")
            .unwrap()
            .unwrap();
        assert_eq!(
            t,
            LoanTerms::new(0.06)
                .unwrap()
                .with_loaned_fund_spread(0.02, 0.03)
                .unwrap()
        );
    }

    /// T-202: par WL reads the rate as plain WL does.
    #[test]
    fn a_par_wl_section_reads_the_rate() {
        let base = r#"
            premium_years = 20
            cash_value_factors = [0.0, 0.02]
            minimum_accumulation_rate = 0.03
        "#;
        let mut s = section("par_wl", &format!("{base}\nloan_rate = 0.07"));
        for b in super::super::par_wl_template::REQUIRED_BASES {
            s.valuation_bases
                .push(toml::from_str(&format!("name = \"{b}\"\nassumption_set = \"x\"")).unwrap());
        }
        let t = super::super::par_wl_template::ParWlTemplate::from_section("PAR_X", &s)
            .unwrap()
            .unwrap();
        assert_eq!(t.loan, Some(LoanTerms::new(0.07).unwrap()));
    }

    /// T-202: a term product has no cash value to lend against.
    #[test]
    fn loan_rate_on_a_term_product_fails() {
        let e = crate::fixed::FixedProductTemplate::from_section(
            "TERM_X",
            &section("term_life", "term_years = 20\nloan_rate = 0.08"),
        )
        .expect_err("a term product offers no loans")
        .to_string();
        assert!(e.contains("TERM_X") && e.contains("loan_rate"), "{e}");
    }

    #[test]
    fn the_rate_is_refused_outside_zero_to_one() {
        assert!(LoanTerms::new(-0.01).is_err());
        assert!(LoanTerms::new(1.0).is_err());
        assert!(LoanTerms::new(f64::NAN).is_err());
        assert!(LoanTerms::new(0.0).is_ok());
        assert!(terms().with_loaned_fund_spread(-0.01, 0.03).is_err());
    }

    #[test]
    fn the_loaned_fund_rate_is_the_loan_rate_less_the_spread_floored_at_the_guarantee() {
        let t = terms().with_loaned_fund_spread(0.02, 0.03).unwrap();
        near(
            t.loaned_fund_monthly_rate.unwrap(),
            1.06_f64.powf(1.0 / 12.0) - 1.0,
        );
        let floored = terms().with_loaned_fund_spread(0.06, 0.03).unwrap();
        near(
            floored.loaned_fund_monthly_rate.unwrap(),
            1.03_f64.powf(1.0 / 12.0) - 1.0,
        );
    }

    /// Q-4: a level balance accrues exactly the annual rate over a policy
    /// year, compounding monthly on the accrued interest.
    #[test]
    fn a_level_balance_accrues_the_annual_rate_in_a_year() {
        let mut loan = Loan {
            principal: 10_000.0,
            ..Loan::default()
        };
        for m in 1..=12 {
            loan.month(&terms(), &clock(m), 1e9, 0.0, false);
        }
        near(loan.accrued, 800.0);
        assert_eq!(loan.capitalised, 0.0);
    }

    /// REQ-104, DQ-5: at the anniversary the year's accrued interest is
    /// capitalised first, then the month's interest accrues on the whole.
    #[test]
    fn the_anniversary_capitalises_before_the_months_interest() {
        let mut loan = Loan {
            principal: 10_000.0,
            ..Loan::default()
        };
        for m in 1..=12 {
            loan.month(&terms(), &clock(m), 1e9, 0.0, false);
        }
        let m13 = loan.month(&terms(), &clock(13), 1e9, 0.0, false);
        near(m13.capitalised, 800.0);
        near(loan.capitalised, 800.0);
        near(m13.interest, 10_800.0 * terms().monthly_rate);
        near(loan.accrued, m13.interest);
        // Month 1 is issue, not an anniversary that ends a year.
        let mut fresh = Loan {
            principal: 1.0,
            accrued: 5.0,
            ..Loan::default()
        };
        assert_eq!(
            fresh
                .month(&terms(), &clock(1), 1e9, 0.0, false)
                .capitalised,
            0.0
        );
    }

    /// O-2b: the reset moves the principal only; interest grows the loan
    /// past the target.
    #[test]
    fn the_reset_moves_principal_only() {
        let mut loan = Loan {
            principal: 5_000.0,
            capitalised: 300.0,
            accrued: 100.0,
        };
        let m = loan.month(&terms(), &clock(5), 20_000.0, 0.2, false);
        near(m.target, 4_000.0);
        near(m.repaid, 1_000.0);
        assert_eq!(loan.principal, 4_000.0);
        assert_eq!(loan.capitalised, 300.0);
        near(loan.accrued, 100.0 + m.interest);
        near(m.eom, 4_000.0 + 300.0 + 100.0 + m.interest);
    }

    /// REQ-203, DQ-3: an advance stops at the loan value, discounted for
    /// interest to the next anniversary and at least three months.
    #[test]
    fn an_advance_stops_at_the_loan_value() {
        let j = terms().monthly_rate;
        // Month 4 of the year: eight months to the anniversary.
        let mut loan = Loan::default();
        let m = loan.month(&terms(), &clock(4), 10_000.0, 1.0, false);
        near(m.loan_value, 10_000.0 / (1.0 + j).powi(8));
        near(m.advanced, m.loan_value);
        // Months 10 to 12: the horizon floors at three months.
        for pm in [10, 11, 12] {
            let mut loan = Loan::default();
            let m = loan.month(&terms(), &clock(pm), 10_000.0, 1.0, false);
            near(m.loan_value, 10_000.0 / (1.0 + j).powi(3));
        }
    }

    /// REQ-203: a balance above the loan value is not repaid down to it;
    /// the loan value limits advances only.
    #[test]
    fn the_loan_value_never_forces_a_repayment() {
        let mut loan = Loan {
            principal: 9_000.0,
            capitalised: 500.0,
            ..Loan::default()
        };
        // Target 9,500 is above the principal, but there is no room.
        let m = loan.month(&terms(), &clock(4), 10_000.0, 0.95, false);
        assert!(m.settled > m.loan_value);
        assert_eq!(m.advanced, 0.0);
        assert_eq!(m.repaid, 0.0);
        assert_eq!(loan.principal, 9_000.0);
    }

    /// REQ-204: a zero security, as in a first policy year with a zero GCV
    /// factor, gives a zero target and a zero loan value.
    #[test]
    fn a_zero_security_lends_nothing() {
        let mut loan = Loan::default();
        let m = loan.month(&terms(), &clock(3), 0.0, 0.5, false);
        assert_eq!(
            (m.target, m.loan_value, m.advanced, m.eom),
            (0.0, 0.0, 0.0, 0.0)
        );
        assert!(!m.overloaned);
    }

    /// REQ-206: zero utilization, and none, skip the reset but the loan
    /// still accrues.
    #[test]
    fn no_utilization_means_no_reset_but_interest_accrues() {
        for u in [0.0, -1.0] {
            let mut loan = Loan {
                principal: 2_000.0,
                ..Loan::default()
            };
            let m = loan.month(&terms(), &clock(2), 50_000.0, u, false);
            assert_eq!((m.advanced, m.repaid, m.target), (0.0, 0.0, 0.0));
            assert_eq!(loan.principal, 2_000.0);
            near(m.interest, 2_000.0 * terms().monthly_rate);
        }
    }

    /// Q-7: the notice test fires when one more month's interest would take
    /// the balance past the security, and not on equality.
    #[test]
    fn overloan_fires_on_notice_and_not_on_equality() {
        let j = terms().monthly_rate;
        let principal = 1_000.0;
        let settled = principal * (1.0 + j);
        let at_equality = settled * (1.0 + j);
        let mut loan = Loan {
            principal,
            ..Loan::default()
        };
        let m = loan.month(&terms(), &clock(2), at_equality, 0.5, false);
        assert!(!m.overloaned);
        let mut loan = Loan {
            principal,
            ..Loan::default()
        };
        let m = loan.month(&terms(), &clock(2), at_equality * (1.0 - 1e-12), 0.5, false);
        assert!(m.overloaned);
        // No reset on an overloaned month.
        assert_eq!((m.advanced, m.repaid), (0.0, 0.0));
        near(m.eom, settled);
        // No loan, no overloan, whatever the security.
        let mut none = Loan::default();
        assert!(!none.month(&terms(), &clock(2), 0.0, 0.0, false).overloaned);
    }

    /// A maturing month runs neither the test nor the reset.
    #[test]
    fn a_maturing_month_settles_as_it_stands() {
        let mut loan = Loan {
            principal: 9_999.0,
            ..Loan::default()
        };
        let m = loan.month(&terms(), &clock(7), 10_000.0, 0.1, true);
        assert!(!m.overloaned);
        assert_eq!((m.advanced, m.repaid), (0.0, 0.0));
        near(m.settled, 9_999.0 * (1.0 + terms().monthly_rate));
    }

    /// DQ-3's arithmetic: an advance to the limit on a flat security does
    /// not trip notice the next month, in any month of the year, at any rate
    /// or size. At a two-month floor it tripped 42 of these 960 cases on
    /// rounding alone, which is why the floor is three.
    #[test]
    fn an_advance_at_the_limit_does_not_trip_notice_next_month() {
        let mut tripped = Vec::new();
        for rate in [0.0, 0.03, 0.05, 0.06, 0.074, 0.08, 0.1, 0.15] {
            let t = LoanTerms::new(rate).unwrap();
            for security in [1.0, 777.77, 10_000.0, 123_456.78, 2_500_000.0] {
                for pm in 1..=24 {
                    let mut loan = Loan::default();
                    let first = loan.month(&t, &clock(pm), security, 1.0, false);
                    assert!(first.advanced > 0.0, "month {pm}");
                    let next = loan.month(&t, &clock(pm + 1), security, 1.0, false);
                    if next.overloaned {
                        tripped.push((rate, security, pm));
                    }
                }
            }
        }
        assert!(tripped.is_empty(), "{} tripped: {tripped:?}", tripped.len());
    }
}
