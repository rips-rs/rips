//! The schedule-based family: term life and whole life on the driver
//! (`spec/policy-month-driver` D-7).
//!
//! A schedule-based contract's amounts come from its terms and the policy
//! year: face, cash value and whether a premium is payable step at the
//! anniversary and are flat within the year (DEC-3, DEC-4). Term and whole
//! life carry no state of their own, take nothing from the ALM, and have no
//! flows beyond the ones every family has — `()` for all four.

use crate::error::ActuarialResult;
use crate::fixed::{FixedProductRef, FixedProductSpec};

use super::{ContractFamily, ContractMonth, Decrements, Ending, PolicyClock, PremiumDue};

/// Whole life endows at this attained age (DEC-5), as in the annual engine.
/// A contract term of the family, not a mortality rule: the mortality tail is
/// applied before any engine sees a rate.
pub const LIMITING_AGE: u32 = 120;

/// The guaranteed cash value in `policy_year`: the face times that year's
/// factor, flat within the year (DEC-4), and zero beyond the schedule or
/// without one. Whole life and ISWL both read their cash value here
/// (`spec/iswl` D-4), and so does ISWL's reserve floor (D-9).
#[inline]
pub fn cash_value(face_amount: f64, factors: Option<&[f64]>, policy_year: u32) -> f64 {
    factors
        .and_then(|cvs| cvs.get((policy_year - 1) as usize))
        .map(|factor| face_amount * factor)
        .unwrap_or(0.0)
}

/// Plain whole life's loan is secured by its GCV alone (`spec/policy-loans`
/// D-4). Term is a `FixedProductSpec` too, but no load wraps it in `Loaned`.
impl super::loan::Collateral for FixedProductRef<'_> {}

impl ContractFamily for FixedProductRef<'_> {
    type State = ();
    type Inputs = ();
    type Unit = ();
    type Flows = ();

    fn product_id(&self) -> &str {
        FixedProductRef::product_id(self)
    }

    fn issue_age(&self) -> u32 {
        FixedProductRef::issue_age(self)
    }

    fn validate(&self) -> ActuarialResult<()> {
        FixedProductRef::validate(self)
    }

    fn contract_month(
        &self,
        clock: &PolicyClock,
        _state: &mut (),
        _inputs: &(),
        base_annual_lapse: f64,
        _premium: &PremiumDue,
        _annual_mortality: Option<f64>,
    ) -> ActuarialResult<Option<ContractMonth<()>>> {
        let month = clock.policy_month;
        let year = clock.policy_year();
        let month = match *self {
            FixedProductRef::Term {
                term,
                face_amount,
                premium_term,
                is_decreasing,
                ..
            } => {
                // DEC-5 — a term policy is off the books after policy month
                // 12 × term, with no payment.
                if month > term * 12 {
                    return Ok(None);
                }
                // DEC-3 — the annual engine's own decreasing schedule,
                // unchanged. Note it reaches zero in the final policy year;
                // recorded in the spec's findings, not corrected here.
                let face = if is_decreasing {
                    face_amount * (1.0 - (year as f64 / term as f64))
                } else {
                    face_amount
                };
                let premium_term = premium_term.unwrap_or(term);
                ContractMonth {
                    premium_payable: year <= premium_term,
                    death_benefit: face,
                    surrender_value: 0.0,
                    annual_lapse: base_annual_lapse,
                    ending: (month == term * 12).then_some(Ending::Expires),
                    unit: (),
                }
            }
            FixedProductRef::WholeLife {
                face_amount,
                premium_years,
                cash_value_factors,
                ..
            } => {
                // DEC-4 — the year's cash value from the schedule; zero
                // beyond it or without one.
                let cv = cash_value(face_amount, cash_value_factors, year);
                // DEC-5 — whole life endows in the month attained age reaches
                // the limiting age: face to the survivors of that month.
                let matures = clock.attained_age_months + 1 >= LIMITING_AGE * 12;
                ContractMonth {
                    premium_payable: year <= premium_years,
                    death_benefit: face_amount,
                    surrender_value: cv,
                    annual_lapse: base_annual_lapse,
                    ending: matures.then_some(Ending::Matures {
                        benefit: face_amount,
                    }),
                    unit: (),
                }
            }
        };
        Ok(Some(month))
    }

    fn flows(&self, _unit: &(), _decrements: &Decrements) {}
}

impl super::loan::Collateral for FixedProductSpec {}

impl ContractFamily for FixedProductSpec {
    type State = ();
    type Inputs = ();
    type Unit = ();
    type Flows = ();

    fn product_id(&self) -> &str {
        FixedProductSpec::product_id(self)
    }

    fn issue_age(&self) -> u32 {
        FixedProductSpec::issue_age(self)
    }

    fn validate(&self) -> ActuarialResult<()> {
        FixedProductSpec::validate(self)
    }

    fn contract_month(
        &self,
        clock: &PolicyClock,
        state: &mut (),
        inputs: &(),
        base_annual_lapse: f64,
        premium: &PremiumDue,
        annual_mortality: Option<f64>,
    ) -> ActuarialResult<Option<ContractMonth<()>>> {
        self.as_ref().contract_month(
            clock,
            state,
            inputs,
            base_annual_lapse,
            premium,
            annual_mortality,
        )
    }

    fn flows(&self, _unit: &(), _decrements: &Decrements) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decrement::StaticAssumption;
    use crate::decrement::lapse::{LapseBasis, LapseLookupParams, LapseMetadata, LapseTable};
    use crate::fixed::{CashFlowPeriod, ProjectionAssumptions, TermLifeProduct, WholeLifeProduct};
    use crate::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        get_effective_mortality_rate,
    };
    use crate::policy_month::{MonthStep, PolicyMonthState, PremiumTerms, step_month};

    type State = PolicyMonthState<()>;

    /// Same shape as the parent module's test table: Gompertz-like, issue
    /// ages 20..=85, fifty policy years.
    fn mortality() -> MortalityAssumptionSet {
        let mut rates = Vec::new();
        for issue_age in 20..=85 {
            for policy_year in 1..=50 {
                let attained_age = issue_age + policy_year;
                rates.push((0.001 * (1.05_f64).powi(attained_age - 30)).min(1.0));
            }
        }
        let table = MortalityTable::new(rates, 20, 85, 50, 0);
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &table,
            &[],
        ))
    }

    fn lapse() -> LapseTable {
        let mut rates = vec![0.10, 0.08, 0.06, 0.05];
        rates.resize(50, 0.04);
        // No lapse from year 51, tabulated rather than left to the end of the
        // table: a table now holds its last rate flat past its end (#742),
        // and the pinned marches were taken with zero lapse there.
        rates.resize(120, 0.0);
        LapseTable::new_simple(
            rates,
            LapseMetadata::new(
                "Test_Lapse".into(),
                "Unit Test".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            120,
        )
        .unwrap()
    }

    /// One step on the driver with the premium terms a test names.
    fn step(
        spec: &FixedProductSpec,
        state: &mut State,
        assumptions: &ProjectionAssumptions,
        annual: f64,
        mode: u32,
    ) -> ActuarialResult<Option<MonthStep<()>>> {
        step_month(spec, state, assumptions, PremiumTerms { annual, mode }, &())
    }

    /// Twelve steps of the monthly march folded into the annual engine's
    /// period shape, for comparison. `None` if the policy retired first.
    fn march_year(
        spec: &FixedProductSpec,
        state: &mut State,
        assumptions: &ProjectionAssumptions,
        annual_premium: f64,
    ) -> Option<CashFlowPeriod> {
        let mut period = CashFlowPeriod {
            period: (state.clock.policy_month - 1) / 12 + 1,
            bop_inforce: state.inforce,
            ..Default::default()
        };
        for _ in 0..12 {
            let step = step(spec, state, assumptions, annual_premium, 1).unwrap()?;
            period.premium += step.premium;
            period.death_benefit += step.death_claims;
            period.surrender_benefit += step.surrender_benefits;
            period.maturity_benefit += step.maturity_benefit;
            period.eop_inforce = step.eom_inforce;
        }
        Some(period)
    }

    fn close(a: f64, b: f64, rel: f64) -> bool {
        (a - b).abs() <= rel * a.abs().max(b.abs()).max(1e-300)
    }

    // The tests below are ported from `fixed/monthly.rs` with their
    // assertions unchanged (REQ-303). A test that passed a premium due of P
    // a month now passes the monthly-mode annual premium 12·P.

    // ── The ends of a policy (DEC-5) ─────────────────────────────────

    #[test]
    fn term_retires_at_the_end_of_its_term_with_no_payment() {
        let mort = mortality();
        let assumptions = ProjectionAssumptions::new(&mort, 0.04);
        let spec = FixedProductSpec::Term(TermLifeProduct::new("T", 40, 20, 100_000.0, 1_200.0));
        let mut state = State::at_issue(40);

        let mut last = None;
        for _ in 0..240 {
            last = step(&spec, &mut state, &assumptions, 1_200.0, 12).unwrap();
            assert!(last.is_some());
        }
        let last = last.unwrap();
        assert_eq!(last.policy_month, 240);
        assert_eq!(last.maturity_benefit, 0.0);
        assert!(last.eom_inforce > 0.5, "survivors remain at end of term");
        assert_eq!(state.inforce, 0.0, "retired");
        assert!(
            step(&spec, &mut state, &assumptions, 1_200.0, 12)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn whole_life_endows_in_the_month_attained_age_reaches_120() {
        let mort = mortality();
        let assumptions = ProjectionAssumptions::new(&mort, 0.04);
        let face = 50_000.0;
        let spec = FixedProductSpec::WholeLife(WholeLifeProduct::new("W", 85, face, 3_000.0, 100));
        let mut state = State::at_issue(85);

        let months_to_120 = (LIMITING_AGE - 85) * 12;
        for m in 1..months_to_120 {
            let step = step(&spec, &mut state, &assumptions, 3_000.0, 12)
                .unwrap()
                .unwrap();
            assert_eq!(step.policy_month, m);
            assert_eq!(
                step.maturity_benefit, 0.0,
                "no endowment before the limiting age"
            );
        }
        let last = step(&spec, &mut state, &assumptions, 3_000.0, 12)
            .unwrap()
            .unwrap();
        assert_eq!(last.policy_month, months_to_120);
        assert!(last.eom_inforce > 0.0);
        assert!(close(last.maturity_benefit, last.eom_inforce * face, 1e-12));
        assert_eq!(state.inforce, 0.0);
        assert_eq!(state.clock.attained_age_months, LIMITING_AGE * 12);
        assert!(
            step(&spec, &mut state, &assumptions, 3_000.0, 12)
                .unwrap()
                .is_none()
        );
    }

    // ── Exact against closed-form annual identities without lapse (REQ-301) ──

    #[test]
    fn twelve_steps_reproduce_annual_identities_without_lapse() {
        let mort = mortality();
        let assumptions = ProjectionAssumptions::new(&mort, 0.04);

        for &issue_age in &[25u32, 35, 45, 60] {
            for &term in &[10u32, 20, 30] {
                for &face in &[100_000.0, 1_000_000.0] {
                    let premium = face / 500.0;
                    let product = TermLifeProduct::new("T", issue_age, term, face, premium);
                    let spec = FixedProductSpec::Term(product);
                    let mut state = State::at_issue(issue_age);
                    let mut expected_inforce = 1.0_f64;

                    for year in 1..=term {
                        let q = get_effective_mortality_rate(&mort, None, issue_age, year, None)
                            .unwrap();
                        let expected_prem = expected_inforce * premium;
                        let expected_db = expected_inforce * q * face;
                        let expected_eop = expected_inforce * (1.0 - q);

                        let got = march_year(&spec, &mut state, &assumptions, premium)
                            .expect("policy still on the books");
                        let ctx = format!("age {issue_age} term {term} year {year}");
                        assert!(close(got.premium, expected_prem, 1e-9), "premium {ctx}");
                        assert!(
                            close(got.death_benefit, expected_db, 1e-9),
                            "claims {ctx}: {} vs {}",
                            got.death_benefit,
                            expected_db
                        );
                        assert!(
                            close(got.eop_inforce, expected_eop, 1e-9),
                            "eop_inforce {ctx}"
                        );
                        expected_inforce = expected_eop;
                    }
                }
            }
        }
    }

    #[test]
    fn whole_life_reproduces_annual_identities_without_lapse() {
        let mort = mortality();
        let assumptions = ProjectionAssumptions::new(&mort, 0.04).with_max_years(50);
        let cvs: Vec<f64> = (0..50).map(|y| 0.01 * y as f64).collect();

        for &issue_age in &[30u32, 50, 70] {
            let face = 250_000.0;
            let product = WholeLifeProduct::new("W", issue_age, face, 4_000.0, 20)
                .with_cash_values(cvs.clone());
            let spec = FixedProductSpec::WholeLife(product);
            let mut state = State::at_issue(issue_age);
            let mut expected_inforce = 1.0_f64;
            let max_years = 50.min(LIMITING_AGE.saturating_sub(issue_age));

            for year in 1..=max_years {
                let q = get_effective_mortality_rate(&mort, None, issue_age, year, None).unwrap();
                let expected_prem = if year <= 20 {
                    expected_inforce * 4_000.0
                } else {
                    0.0
                };
                let expected_db = expected_inforce * q * face;
                let expected_eop = expected_inforce * (1.0 - q);
                let expected_mat = if issue_age + year >= LIMITING_AGE {
                    expected_eop * face
                } else {
                    0.0
                };

                let got = march_year(&spec, &mut state, &assumptions, 4_000.0)
                    .expect("policy still on the books");
                let ctx = format!("age {issue_age} year {year}");
                assert!(close(got.premium, expected_prem, 1e-9), "premium {ctx}");
                assert!(close(got.death_benefit, expected_db, 1e-9), "claims {ctx}");
                assert!(
                    close(got.maturity_benefit, expected_mat, 1e-9),
                    "maturity {ctx}"
                );
                assert!(close(got.eop_inforce, expected_eop, 1e-9), "eop {ctx}");
                expected_inforce = expected_eop;
            }
        }
    }

    // ── Bounded against closed-form annual decrements with lapse (REQ-302) ──

    #[test]
    fn with_lapse_the_claims_difference_is_within_l_q_w_and_inforce_is_exact() {
        let mort = mortality();
        let lapse = lapse();
        let assumptions = ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse);
        let mut worst_relative = 0.0f64;

        for &issue_age in &[25u32, 45, 60] {
            for &term in &[10u32, 20, 30] {
                let face = 100_000.0;
                let product = TermLifeProduct::new("T", issue_age, term, face, 300.0);
                let spec = FixedProductSpec::Term(product);
                let mut state = State::at_issue(issue_age);
                let mut expected_inforce = 1.0_f64;

                for year in 1..=term {
                    let bom = state.inforce;
                    let q =
                        get_effective_mortality_rate(&mort, None, issue_age, year, None).unwrap();
                    let w = <LapseTable as StaticAssumption>::base_rate(
                        &lapse,
                        &LapseLookupParams {
                            issue_age,
                            policy_year: year,
                        },
                    )
                    .unwrap();
                    let expected_prem = expected_inforce * 300.0;
                    let expected_db = expected_inforce * q * face;
                    let expected_eop = expected_inforce * (1.0 - q) * (1.0 - w);

                    let got = march_year(&spec, &mut state, &assumptions, 300.0)
                        .expect("policy still on the books");

                    // Premium is paid at the start of the year by the same
                    // in-force, so it is exact; so is the year-end in-force,
                    // because monthly decrements compound to (1−q)(1−w) over the year.
                    assert!(close(got.premium, expected_prem, 1e-9));
                    assert!(close(got.eop_inforce, expected_eop, 1e-9));

                    // Claims differ only in the ordering of deaths and lapses
                    // within the year: interleaving pays fewer claims than
                    // deaths-first by at most l·q·w·face.
                    let diff = expected_db - got.death_benefit;
                    assert!(diff >= -1e-9 * face, "monthly never exceeds deaths-first");
                    assert!(
                        diff <= bom * q * w * face + 1e-9 * face,
                        "age {issue_age} term {term} year {year}: diff {diff} > bound {}",
                        bom * q * w * face
                    );
                    worst_relative = worst_relative.max(diff / expected_db);
                    expected_inforce = expected_eop;
                }
            }
        }
        // On record, per REQ-204: the largest relative claims shortfall seen.
        println!("largest relative claims difference with lapse: {worst_relative:.4}");
        assert!(
            worst_relative < 0.06,
            "the first-year lapse rate is 10%, so under w/2 + noise"
        );
    }

    // ── Premium (DEC-2) ──────────────────────────────────────────────

    #[test]
    fn no_premium_past_the_premium_paying_term() {
        let mort = mortality();
        let assumptions = ProjectionAssumptions::new(&mort, 0.04);
        let spec =
            FixedProductSpec::WholeLife(WholeLifeProduct::new("W", 40, 100_000.0, 2_400.0, 1));
        let mut state = State::at_issue(40);
        for m in 1..=24 {
            let step = step(&spec, &mut state, &assumptions, 2_400.0, 12)
                .unwrap()
                .unwrap();
            if m <= 12 {
                assert!(
                    step.premium > 0.0,
                    "month {m} is within the 1-year premium term"
                );
            } else {
                assert_eq!(step.premium, 0.0, "month {m} is past it");
            }
        }
    }

    // ── Face and cash value step at anniversaries (DEC-3, DEC-4) ─────

    #[test]
    fn decreasing_face_steps_only_at_anniversaries_on_the_annual_formula() {
        let mort = mortality();
        let assumptions = ProjectionAssumptions::new(&mort, 0.04);
        let face = 120_000.0;
        let term = 10;
        let spec = FixedProductSpec::Term(
            TermLifeProduct::new("D", 35, term, face, 600.0).with_decreasing(),
        );
        let mut state = State::at_issue(35);
        for m in 1..=(term * 12) {
            let step = step(&spec, &mut state, &assumptions, 600.0, 12)
                .unwrap()
                .unwrap();
            let year = (m - 1) / 12 + 1;
            let expected = face * (1.0 - year as f64 / term as f64);
            assert!(close(step.death_benefit, expected, 1e-12), "month {m}");
        }
        // The spec's recorded finding: the annual formula insures nothing in
        // the final year. Pinned so a change to it is deliberate.
        assert_eq!(state.clock.policy_month, term * 12 + 1);
    }

    #[test]
    fn cash_value_is_flat_within_a_year_and_zero_without_a_schedule() {
        let mort = mortality();
        let lapse = lapse();
        let assumptions = ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse);
        let face = 100_000.0;

        let with = FixedProductSpec::WholeLife(
            WholeLifeProduct::new("W", 40, face, 2_000.0, 20)
                .with_cash_values(vec![0.0, 0.05, 0.10]),
        );
        let mut state = State::at_issue(40);
        for m in 1..=36 {
            let step = step(&with, &mut state, &assumptions, 0.0, 12)
                .unwrap()
                .unwrap();
            let expected_cv = match (m - 1) / 12 {
                0 => 0.0,
                1 => 0.05 * face,
                _ => 0.10 * face,
            };
            assert_eq!(step.surrender_value, expected_cv, "month {m}");
            let survivors = step.bom_inforce * (1.0 - step.mortality_rate);
            assert!(close(
                step.surrender_benefits,
                survivors * step.lapse_rate * expected_cv,
                1e-12
            ));
        }
        // Beyond the schedule: zero, as in the annual engine.
        let step_ = step(&with, &mut state, &assumptions, 0.0, 12)
            .unwrap()
            .unwrap();
        assert_eq!(step_.surrender_value, 0.0);

        let without =
            FixedProductSpec::WholeLife(WholeLifeProduct::new("W", 40, face, 2_000.0, 20));
        let mut state = State::at_issue(40);
        for _ in 1..=24 {
            let step = step(&without, &mut state, &assumptions, 0.0, 12)
                .unwrap()
                .unwrap();
            assert_eq!(step.surrender_benefits, 0.0);
            assert!(step.lapse_rate > 0.0, "lapses still decrement in-force");
        }

        let term = FixedProductSpec::Term(TermLifeProduct::new("T", 40, 20, face, 600.0));
        let mut state = State::at_issue(40);
        let step = step(&term, &mut state, &assumptions, 600.0, 12)
            .unwrap()
            .unwrap();
        assert_eq!(step.surrender_value, 0.0);
        assert_eq!(step.surrender_benefits, 0.0);
    }

    #[test]
    fn a_bad_product_fails_on_the_first_step() {
        let mort = mortality();
        let assumptions = ProjectionAssumptions::new(&mort, 0.04);
        let spec = FixedProductSpec::Term(TermLifeProduct::new("T", 40, 20, -1.0, 600.0));
        let mut state = State::at_issue(40);
        assert!(step(&spec, &mut state, &assumptions, 600.0, 12).is_err());
    }

    // ── The driver's own error (REQ-109, D-6) ────────────────────────

    /// `spec/par-wl` D-2 moved the lookup before the contract's month, so
    /// the family can see the rate. A contract that has already ended must
    /// still retire without an error, though the table has no rate for the
    /// year it would have been in.
    #[test]
    fn an_ended_contract_retires_without_asking_for_a_missing_rate() {
        let mort = mortality();
        let assumptions = ProjectionAssumptions::new(&mort, 0.04);
        // The table covers fifty policy years; a fifty-year term ends with
        // month 600, and year 51 has no rate.
        let spec = FixedProductSpec::Term(TermLifeProduct::new("T_50", 30, 50, 1_000.0, 10.0));
        let mut state = State {
            inforce: 0.5,
            clock: PolicyClock {
                policy_month: 601,
                attained_age_months: 30 * 12 + 600,
                issue_year: None,
            },
            rates: Default::default(),
            contract: (),
        };
        assert!(
            step(&spec, &mut state, &assumptions, 10.0, 1)
                .unwrap()
                .is_none()
        );
        assert_eq!(state.inforce, 0.0, "retired");
    }

    #[test]
    fn a_missing_mortality_rate_is_an_error_naming_the_product_age_and_year() {
        let mort = mortality();
        let assumptions = ProjectionAssumptions::new(&mort, 0.04);
        // The table covers fifty policy years; year 51 has no rate.
        let spec =
            FixedProductSpec::WholeLife(WholeLifeProduct::new("WL_X", 30, 1_000.0, 10.0, 20));
        let mut state = State::at_issue(30);
        for _ in 0..600 {
            step(&spec, &mut state, &assumptions, 10.0, 1)
                .unwrap()
                .unwrap();
        }
        let err = step(&spec, &mut state, &assumptions, 10.0, 1)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("WL_X") && err.contains("issue age 30") && err.contains("policy year 51"),
            "{err}"
        );
    }

    // ── The pin (spec/iswl T-101) ────────────────────────────────────

    fn fold_bits(h: &mut u64, bits: u64) {
        for byte in bits.to_le_bytes() {
            *h ^= byte as u64;
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    /// Every field of every month of a grid of term and whole-life policies,
    /// marched to the end, folded into one hash. Taken on the code before
    /// `spec/iswl` D-2 changed the driver's family interface; D-2 and every
    /// later change must leave the constant where it is. Phase 1's
    /// bit-equality test went with the old step, so this is the only pin term
    /// and whole life have.
    #[test]
    fn fixed_march_is_pinned() {
        // Wide enough that whole life issued at 25 reaches 120 without a
        // missing rate: issue ages 20..=100, a hundred policy years.
        let mut rates = Vec::new();
        for issue_age in 20..=100 {
            for policy_year in 1..=100 {
                let attained_age = issue_age + policy_year;
                rates.push((0.001 * (1.05_f64).powi(attained_age - 30)).min(1.0));
            }
        }
        let mort =
            MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
                &MortalityTable::new(rates, 20, 100, 100, 0),
                &[],
            ));
        let lapse = lapse();
        let cash_values: Vec<f64> = (0..100).map(|y| (0.03 * y as f64).min(0.95)).collect();

        let products: Vec<(FixedProductSpec, f64)> = vec![
            (
                FixedProductSpec::Term(TermLifeProduct::new("T_LEVEL", 40, 20, 100_000.0, 1_200.0)),
                1_200.0,
            ),
            (
                FixedProductSpec::Term(
                    TermLifeProduct::new("T_DECR", 40, 20, 100_000.0, 900.0).with_decreasing(),
                ),
                900.0,
            ),
            (
                FixedProductSpec::Term(
                    TermLifeProduct::new("T_SHORT", 40, 20, 100_000.0, 2_000.0)
                        .with_premium_term(10),
                ),
                2_000.0,
            ),
            (
                FixedProductSpec::WholeLife(
                    WholeLifeProduct::new("WL_25", 25, 250_000.0, 3_000.0, 20)
                        .with_cash_values(cash_values.clone()),
                ),
                3_000.0,
            ),
            (
                FixedProductSpec::WholeLife(
                    WholeLifeProduct::new("WL_100", 100, 10_000.0, 2_500.0, 100)
                        .with_cash_values(cash_values.clone()),
                ),
                2_500.0,
            ),
        ];

        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut months = 0u32;
        for (spec, annual) in &products {
            for mode in [1u32, 2, 4, 12] {
                for with_lapse in [false, true] {
                    let assumptions = if with_lapse {
                        ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse)
                    } else {
                        ProjectionAssumptions::new(&mort, 0.04)
                    };
                    let mut state = State::at_issue(spec.issue_age());
                    while let Some(step) =
                        step(spec, &mut state, &assumptions, *annual, mode).unwrap()
                    {
                        let MonthStep {
                            policy_month,
                            bom_inforce,
                            premium,
                            death_benefit,
                            death_claims,
                            surrender_value,
                            surrender_benefits,
                            maturity_benefit,
                            eom_inforce,
                            mortality_rate,
                            lapse_rate,
                            realized_decrement: _,
                            contract: (),
                        } = step;
                        fold_bits(&mut h, policy_month as u64);
                        for v in [
                            bom_inforce,
                            premium,
                            death_benefit,
                            death_claims,
                            surrender_value,
                            surrender_benefits,
                            maturity_benefit,
                            eom_inforce,
                            mortality_rate,
                            lapse_rate,
                            state.inforce,
                        ] {
                            fold_bits(&mut h, v.to_bits());
                        }
                        fold_bits(&mut h, state.clock.policy_month as u64);
                        fold_bits(&mut h, state.clock.attained_age_months as u64);
                        months += 1;
                    }
                }
            }
        }
        println!("fixed_march_is_pinned: {months} months, hash {h:#018x}");
        // 3 term × 240 + WL from 25 × 1,140 + WL from 100 × 240, each in four
        // modes, with and without lapse: every policy runs to its end.
        assert_eq!(months, 16_800);
        // One constant per platform. The mortality table and the monthly
        // conversion go through `powi` and `powf`, whose last bit differs
        // between macOS's libm and glibc; every other operation is exact
        // IEEE-754. Both constants pin the same code: macOS's was taken on
        // master `172706fe` and held through PR-1, Linux's comes from CI on
        // PR-1, whose term and whole-life arithmetic is unchanged.
        let pinned = if cfg!(target_os = "macos") {
            0xc183_0378_ba8e_a0b1
        } else {
            0x0efc_0f14_a2d6_6327
        };
        assert_eq!(h, pinned, "got {h:#018x}");
    }

    // ── Loans on whole life (spec/policy-loans T-104) ─────────────────

    fn wide_mortality() -> MortalityAssumptionSet {
        let mut rates = Vec::new();
        for issue_age in 20..=100 {
            for policy_year in 1..=100 {
                let attained_age = issue_age + policy_year;
                rates.push((0.001 * (1.05_f64).powi(attained_age - 30)).min(1.0));
            }
        }
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &MortalityTable::new(rates, 20, 100, 100, 0),
            &[],
        ))
    }

    fn loan_wl(issue_age: u32, face: f64, annual: f64, premium_years: u32) -> FixedProductSpec {
        FixedProductSpec::WholeLife(
            WholeLifeProduct::new("WL_LOAN", issue_age, face, annual, premium_years)
                .with_cash_values((0..100).map(|y| (0.03 * y as f64).min(0.95)).collect()),
        )
    }

    /// REQ-701: whole life as `Loaned` with no loan is whole life, bit for
    /// bit, to maturity, over the pin's whole-life grid.
    #[test]
    fn whole_life_with_no_loan_is_whole_life() {
        use crate::policy_month::loan::testing::loaned_with_no_loan_is_bare;
        let mort = wide_mortality();
        let lapse = lapse();
        let mut months = 0;
        for (issue_age, face, annual, premium_years) in
            [(25, 250_000.0, 3_000.0, 20), (100, 10_000.0, 2_500.0, 100)]
        {
            let wl = loan_wl(issue_age, face, annual, premium_years);
            for mode in [1u32, 2, 4, 12] {
                for with_lapse in [false, true] {
                    let a = if with_lapse {
                        ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse)
                    } else {
                        ProjectionAssumptions::new(&mort, 0.04)
                    };
                    months += loaned_with_no_loan_is_bare(
                        &wl,
                        State::at_issue(issue_age),
                        &a,
                        PremiumTerms { annual, mode },
                        |_| (),
                    );
                }
            }
        }
        // (1,140 + 240) months × 4 modes × 2 lapse settings.
        assert_eq!(months, 11_040);
    }

    /// D-3: with loans and a utilization, the loan reconciles every month,
    /// ending months included: some loaned policies overloan and some mature
    /// with their loan (at a zero rate), and the resets both advance and
    /// repay (an opening loan above its target).
    #[test]
    fn a_whole_life_loan_reconciles_every_month() {
        use crate::policy_month::loan::testing::the_loan_reconciles;
        use crate::policy_month::loan::{Loan, LoanTerms, LoanedInputs, LoanedState};
        let mort = wide_mortality();
        let lapse = lapse();
        let lapsing = ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse);
        let level = ProjectionAssumptions::new(&mort, 0.04);
        let (mut overloaned, mut matured, mut advanced, mut repaid) = (0, 0, 0, 0);
        for (rate, a) in [
            (0.0, &level),
            (0.05, &level),
            (0.08, &level),
            (0.08, &lapsing),
        ] {
            let terms = LoanTerms::new(rate).unwrap();
            for utilization in [0.0, 0.3, 0.9] {
                for opening in [0.0, 4_000.0, 10_000.0, 60_000.0] {
                    let wl = loan_wl(40, 100_000.0, 2_000.0, 20);
                    let start = PolicyMonthState {
                        inforce: 0.8,
                        clock: PolicyClock {
                            policy_month: 61,
                            attained_age_months: 45 * 12,
                            issue_year: None,
                        },
                        rates: Default::default(),
                        contract: LoanedState {
                            contract: (),
                            loan: Loan {
                                principal: opening,
                                accrued: opening * 0.01,
                                ..Loan::default()
                            },
                        },
                    };
                    let steps = the_loan_reconciles(
                        &wl,
                        &terms,
                        start,
                        a,
                        PremiumTerms {
                            annual: 2_000.0,
                            mode: 12,
                        },
                        |_| LoanedInputs {
                            contract: (),
                            utilization,
                        },
                    );
                    let last = steps.last().unwrap();
                    if last.contract.1.overloaned {
                        overloaned += 1;
                    }
                    if last.contract.1.released_at_maturity > 0.0 {
                        matured += 1;
                    }
                    advanced += steps.iter().filter(|s| s.contract.1.advanced > 0.0).count();
                    repaid += steps.iter().filter(|s| s.contract.1.repaid > 0.0).count();
                }
            }
        }
        assert!(overloaned > 0, "some policy must overloan");
        assert!(matured > 0, "some policy must mature");
        assert!(advanced > 0 && repaid > 0);
    }

    // ── Hand years: the loan on whole life (spec/policy-loans T-105, T-106) ──
    //
    // Figures worked outside the engine from the requirements' rules
    // (REQ-103, 104, 202, 203, Q-4, DQ-3 as amended, DQ-5), in a script that is
    // not committed: 8% a year is j = 1.08^(1/12) − 1 = 0.00643403011000343;
    // q = 1% a year is q_m = 1 − 0.99^(1/12) = 0.0008371773591205889 (DEC-1).
    // The policy is issued at 40 for 100,000, GCV factor 0.03 a year, so
    // year 6 (months 61–72) has a GCV of 15,000 and year 7 of 18,000.

    mod hand {
        use super::*;
        use crate::policy_month::loan::{
            Loan, LoanFlows, LoanTerms, Loaned, LoanedInputs, LoanedState,
        };

        pub const J: f64 = 0.006_434_030_110_003_43;
        pub const QM: f64 = 0.000_837_177_359_120_588_9;

        pub fn flat(q: f64) -> MortalityAssumptionSet {
            MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
                &MortalityTable::new(vec![q; 81 * 100], 20, 100, 100, 0),
                &[],
            ))
        }

        pub fn flat_lapse(w: f64) -> LapseTable {
            LapseTable::new_simple(
                vec![w; 100],
                LapseMetadata::new(
                    "Flat".into(),
                    "Unit Test".into(),
                    "1.0".into(),
                    LapseBasis::HealthyLife,
                ),
                1,
                100,
            )
            .unwrap()
        }

        pub fn wl(factors: Vec<f64>, issue_age: u32) -> FixedProductSpec {
            FixedProductSpec::WholeLife(
                WholeLifeProduct::new("WL_HAND", issue_age, 100_000.0, 2_000.0, 20)
                    .with_cash_values(factors),
            )
        }

        pub fn factors() -> Vec<f64> {
            (0..100).map(|y| (0.03 * y as f64).min(0.95)).collect()
        }

        pub fn start(policy_month: u32, loan: Loan) -> PolicyMonthState<LoanedState<()>> {
            PolicyMonthState {
                inforce: 1.0,
                clock: PolicyClock {
                    policy_month,
                    attained_age_months: 40 * 12 + policy_month - 1,
                    issue_year: None,
                },
                rates: Default::default(),
                contract: LoanedState { contract: (), loan },
            }
        }

        /// One month of `wl` as `Loaned` at 8%; the step's loan flows.
        pub fn step(
            wl: &FixedProductSpec,
            state: &mut PolicyMonthState<LoanedState<()>>,
            a: &ProjectionAssumptions,
            utilization: f64,
        ) -> MonthStep<((), LoanFlows)> {
            let terms = LoanTerms::new(0.08).unwrap();
            step_month(
                &Loaned {
                    family: wl,
                    terms: &terms,
                },
                state,
                a,
                PremiumTerms {
                    annual: 2_000.0,
                    mode: 1,
                },
                &LoanedInputs {
                    contract: (),
                    utilization,
                },
            )
            .unwrap()
            .unwrap()
        }

        /// `flow / bom` equals the hand figure.
        pub fn per_policy(flow: f64, bom: f64, want: f64) {
            let got = flow / bom;
            assert!(
                (got - want).abs() <= 1e-9 * want.abs().max(1.0),
                "{got} vs {want}"
            );
        }

        pub fn near(a: f64, b: f64) {
            assert!((a - b).abs() <= 1e-9 * b.abs().max(1.0), "{a} vs {b}");
        }
    }

    /// A year's accrual and its capitalisation, with the resets at both
    /// anniversaries: 5,000 principal and 250 accrued at month 61, 40% of the
    /// GCV targeted.
    #[test]
    fn hand_whole_life_loan_year() {
        use hand::*;
        let mort = flat(0.01);
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let wl = wl(factors(), 40);
        let mut s = start(
            61,
            crate::policy_month::loan::Loan {
                principal: 5_000.0,
                accrued: 250.0,
                ..Default::default()
            },
        );
        // Month 61: the anniversary capitalises the 250 first, then
        // 5,250 × j accrues, and the principal rises to 0.4 × 15,000.
        let m61 = step(&wl, &mut s, &a, 0.4);
        let f = &m61.contract.1;
        per_policy(f.interest, m61.bom_inforce, 33.778_658_077_518_01);
        per_policy(f.advanced, m61.eom_inforce, 1_000.0);
        assert_eq!((f.principal, f.capitalised), (6_000.0, 250.0));
        // A death this month releases the loan after the month's interest.
        per_policy(
            f.released_at_death,
            m61.bom_inforce,
            QM * 5_283.778_658_077_518,
        );
        assert_eq!(f.released_at_surrender, 0.0);
        // Months 62–72: no change to the target; interest compounds.
        let mut last = m61;
        for _ in 62..=72 {
            last = step(&wl, &mut s, &a, 0.4);
            assert_eq!(
                (last.contract.1.advanced, last.contract.1.repaid),
                (0.0, 0.0)
            );
        }
        per_policy(
            last.contract.1.balance,
            last.eom_inforce,
            6_743.095_670_147_356,
        );
        // Month 73: the year's interest is capitalised, 493.0957 (33.78 in
        // month 61 and 6,283.78 × ((1 + j)^11 − 1) after), and the principal
        // rises to 0.4 × 18,000.
        let m73 = step(&wl, &mut s, &a, 0.4);
        let f = &m73.contract.1;
        near(f.capitalised, 250.0 + 493.095_670_147_355_63);
        per_policy(f.advanced, m73.eom_inforce, 1_200.0);
        near(f.principal, 7_200.0);
        near(f.accrued, 43.385_280_576_361_85);
        per_policy(f.balance, m73.eom_inforce, 7_986.480_950_723_717);
    }

    /// O-2a: the first month resets an opening loan to the target, down and
    /// up.
    #[test]
    fn hand_the_first_month_resets_an_opening_loan_both_ways() {
        use hand::*;
        let mort = flat(0.01);
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let wl = wl(factors(), 40);
        for (opening, advanced, repaid) in [(9_000.0, 0.0, 3_000.0), (2_000.0, 4_000.0, 0.0)] {
            let mut s = start(
                62,
                crate::policy_month::loan::Loan {
                    principal: opening,
                    ..Default::default()
                },
            );
            let m = step(&wl, &mut s, &a, 0.4);
            let f = &m.contract.1;
            per_policy(f.interest, m.bom_inforce, opening * J);
            per_policy(f.advanced, m.eom_inforce, advanced);
            per_policy(f.repaid, m.eom_inforce, repaid);
            assert_eq!(f.principal, 6_000.0);
        }
    }

    /// REQ-203: an advance stops at the loan value: in month 64 (the 4th of
    /// the year, 8 months to the anniversary), 15,000 / (1 + j)^8 =
    /// 14,249.80, below the 99% target of 14,850.
    #[test]
    fn hand_an_advance_stops_at_the_loan_value() {
        use hand::*;
        let mort = flat(0.01);
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let wl = wl(factors(), 40);
        let mut s = start(64, crate::policy_month::loan::Loan::default());
        let m = step(&wl, &mut s, &a, 0.99);
        near(m.contract.1.loan_value, 14_249.799_555_639_145);
        per_policy(m.contract.1.advanced, m.eom_inforce, 14_249.799_555_639_145);
        assert!(m.contract.1.target > m.contract.1.loan_value);
    }

    /// A repayment when the GCV falls: a schedule whose year-7 factor drops
    /// to 0.12, so the target at month 73 falls from 6,000 to 4,800.
    #[test]
    fn hand_a_repayment_when_the_gcv_falls() {
        use hand::*;
        let mort = flat(0.01);
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let mut falling = factors();
        falling[6] = 0.12;
        let wl = wl(falling, 40);
        let mut s = start(
            73,
            crate::policy_month::loan::Loan {
                principal: 6_000.0,
                ..Default::default()
            },
        );
        let m = step(&wl, &mut s, &a, 0.4);
        per_policy(m.contract.1.repaid, m.eom_inforce, 1_200.0);
        assert_eq!(m.contract.1.principal, 4_800.0);
    }

    /// Q-2: death, surrender and maturity are reported gross, the loan
    /// released beside each, so the cash paid is the difference.
    #[test]
    fn hand_death_surrender_and_maturity_net_of_the_loan() {
        use hand::*;
        let mort = flat(0.01);
        let lapse = flat_lapse(0.05);
        let a = ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse);
        let wm = 1.0 - 0.95_f64.powf(1.0 / 12.0);
        let wl = wl(factors(), 40);
        let loan = crate::policy_month::loan::Loan {
            principal: 6_000.0,
            ..Default::default()
        };
        let mut s = start(62, loan);
        let m = step(&wl, &mut s, &a, 0.4);
        let f = &m.contract.1;
        let settled = 6_000.0 * (1.0 + J);
        let deaths = QM;
        let lapses = (1.0 - QM) * wm;
        near(m.death_claims, deaths * 100_000.0);
        near(f.released_at_death, deaths * settled);
        near(m.surrender_benefits, lapses * 15_000.0);
        near(f.released_at_surrender, lapses * settled);
        assert_eq!(f.loss, 0.0);
        // The cash a death pays is the face less the loan.
        near(
            m.death_claims - f.released_at_death,
            deaths * (100_000.0 - settled),
        );

        // Maturity: issued at 100, the last month of age 119. The survivors
        // are paid the face gross, and the loan is released against it.
        let old = hand::wl(factors(), 100);
        let mut s = PolicyMonthState {
            inforce: 1.0,
            clock: PolicyClock {
                policy_month: 240,
                attained_age_months: 120 * 12 - 1,
                issue_year: None,
            },
            rates: Default::default(),
            contract: crate::policy_month::loan::LoanedState {
                contract: (),
                loan: crate::policy_month::loan::Loan {
                    principal: 3_000.0,
                    ..Default::default()
                },
            },
        };
        let mort = flat(0.01);
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let m = step(&old, &mut s, &a, 0.4);
        let f = &m.contract.1;
        near(m.maturity_benefit, m.eom_inforce * 100_000.0);
        near(f.released_at_maturity, m.eom_inforce * 3_000.0 * (1.0 + J));
        assert_eq!((f.advanced, f.repaid, f.balance), (0.0, 0.0, 0.0));
        assert_eq!(s.inforce, 0.0);
    }

    /// REQ-702a, on notice: 14,700 principal and 200 accrued at month 62
    /// settle at 14,995.87, and one more month's interest passes the 15,000
    /// GCV. The survivors are paid 15,000 gross, the loan released, 4.13
    /// each in cash, no loss; the policy is off the books.
    #[test]
    fn hand_an_overloan_on_notice() {
        use hand::*;
        let mort = flat(0.01);
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let wl = wl(factors(), 40);
        let mut s = start(
            62,
            crate::policy_month::loan::Loan {
                principal: 14_700.0,
                accrued: 200.0,
                ..Default::default()
            },
        );
        let m = step(&wl, &mut s, &a, 0.4);
        let f = &m.contract.1;
        assert!(f.overloaned);
        let survivors = m.eom_inforce;
        near(f.overloan_surrender_benefit, survivors * 15_000.0);
        near(f.released_at_surrender, survivors * 14_995.867_048_639_051);
        near(
            f.overloan_surrender_benefit - survivors * 14_995.867_048_639_051,
            survivors * 4.132_951_360_948_937,
        );
        assert_eq!((f.loss, f.balance, f.advanced), (0.0, 0.0, 0.0));
        assert_eq!(s.inforce, 0.0);
    }

    /// REQ-702a, REQ-301a: a GCV that falls past the balance. 14,000
    /// principal at month 73, where the GCV drops to 12,000: the balance
    /// settles at 14,090.08 and the excess, 2,090.08 a policy, is a loss.
    #[test]
    fn hand_an_overloan_with_a_loss() {
        use hand::*;
        let mort = flat(0.01);
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let mut falling = factors();
        falling[6] = 0.12;
        let wl = wl(falling, 40);
        let mut s = start(
            73,
            crate::policy_month::loan::Loan {
                principal: 14_000.0,
                ..Default::default()
            },
        );
        let m = step(&wl, &mut s, &a, 0.4);
        let f = &m.contract.1;
        assert!(f.overloaned);
        // The month's deaths are paid the face, which covers their loan; the
        // survivors' 12,000 does not.
        near(f.loss, m.eom_inforce * 2_090.076_421_540_048_6);
        near(f.overloan_surrender_benefit, m.eom_inforce * 12_000.0);
    }
}
