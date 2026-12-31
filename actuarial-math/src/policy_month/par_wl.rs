//! Participating whole life on the driver (`spec/par-wl`, phase 3 of ADR-005).
//!
//! A regular whole-life contract (fixed premium, level face, a guaranteed cash
//! value schedule) that earns a dividend each policy year by the contribution
//! formula ([`super::dividend`]). The dividend is paid at the anniversary that
//! ends the year and applied under the policy's election, split across five
//! options (REQ-402): cash, premium reduction, accumulate, paid-up additions
//! (PUA) and one-year term (OYT). The contract stays in force on the WL
//! schedule whatever the dividends do.
//!
//! Amounts are per policy in force, as the driver's are for whole life.
//! Rates and reserves in the dividend are per unit of face.

use std::sync::Arc;

use crate::error::{ActuarialError, ActuarialResult};
use crate::fixed::WholeLifeValues;
use crate::mortality::{MortalityAssumptionSet, UnderwritingAdjustments};

use super::conventions::annual_mortality;
use super::deposit::{Deposit, deposit_rate_monthly};
use super::dividend::{DividendComponents, DividendScale, YearRates};
use super::schedule::{LIMITING_AGE, cash_value};
use super::{ContractFamily, ContractMonth, Decrements, Ending, PolicyClock, PremiumDue};

/// How much of each dividend goes to each option (REQ-402, Q-14). The shares
/// are between 0 and 1 and sum to 1; a single option is a share of 1. Held
/// at its extract value for the projection.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Election {
    pub cash: f64,
    pub premium_reduction: f64,
    pub accumulate: f64,
    pub pua: f64,
    pub oyt: f64,
}

impl Election {
    /// The tolerance on the shares' sum.
    pub const SUM_TOLERANCE: f64 = 1e-9;

    fn shares(&self) -> [(&'static str, f64); 5] {
        [
            ("cash", self.cash),
            ("premium_reduction", self.premium_reduction),
            ("accumulate", self.accumulate),
            ("pua", self.pua),
            ("oyt", self.oyt),
        ]
    }

    /// `Err` naming what is wrong: a share outside 0..=1, or a sum other
    /// than 1.
    pub fn check(&self) -> Result<(), String> {
        for (name, share) in self.shares() {
            if !(0.0..=1.0).contains(&share) {
                return Err(format!(
                    "dividend election share '{name}' is {share}, not 0 to 1"
                ));
            }
        }
        let sum: f64 = self.shares().iter().map(|(_, s)| s).sum();
        if (sum - 1.0).abs() > Self::SUM_TOLERANCE {
            return Err(format!("dividend election shares sum to {sum}, not 1"));
        }
        Ok(())
    }
}

/// The base contract's statutory reserve per unit of face after
/// `completed_months`: CRVM interpolated linearly between terminals (DEC-6),
/// floored at the GCV of the policy year the last completed month fell in,
/// the rule ISWL's floor reads (`spec/iswl` D-9). The one statement the
/// dividend's `R_t` and the booked base reserve both read (D-4, D-12).
pub fn base_reserve_per_unit(
    crvm_terminal: &[f64],
    cash_value_factors: &[f64],
    completed_months: u32,
) -> f64 {
    let t = (completed_months / 12) as usize;
    let k = (completed_months % 12) as f64;
    let v_t = crvm_terminal.get(t).copied().unwrap_or(0.0);
    let v_next = crvm_terminal.get(t + 1).copied().unwrap_or(0.0);
    let crvm = ((12.0 - k) * v_t + k * v_next) / 12.0;
    let year = completed_months.saturating_sub(1) / 12 + 1;
    crvm.max(cash_value(1.0, Some(cash_value_factors), year))
}

/// One affinity cell's dividend and layer bases, the same for every policy
/// in it, built once (D-3, D-4).
#[derive(Debug, Clone)]
pub struct ParWlCell {
    /// The base contract's statutory reserve per unit at the end of year t,
    /// `R_t`, `t = 0..=n`: CRVM floored at the GCV, read from the reserve
    /// the books carry (D-4, D-12).
    pub base_reserve: Vec<f64>,
    /// The dividend bundle's name, for errors (REQ-106).
    pub dividend_bundle: String,
    /// `i`, the dividend bundle's interest rate (D-8).
    pub expected_interest: f64,
    /// The dividend bundle's mortality for the cell (DQ-1: rated by the
    /// policy's underwriting at the lookup, as the projection's is).
    pub expected_mortality: Arc<MortalityAssumptionSet>,
    /// The guaranteed (nonforfeiture) basis: the PUA and OYT prices (O-8).
    pub guaranteed: WholeLifeValues,
    /// The valuation basis: the PUA's reserve, which its dividend is worked
    /// on (Q-12, Q-15), and the OYT reserve (D-12).
    pub valuation: WholeLifeValues,
}

/// One par WL policy's contract terms.
#[derive(Debug, Clone)]
pub struct ParWlSpec {
    pub product_id: String,
    pub issue_age: u32,
    pub issue_year: Option<u32>,
    pub face_amount: f64,
    pub premium_years: u32,
    /// The GCV per unit of face by policy year, as whole life's. Required.
    pub cash_value_factors: Vec<f64>,
    pub election: Election,
    /// The deposits' minimum rate, annual (O-4).
    pub minimum_accumulation_rate: f64,
    /// The policy's underwriting, applied to the expected mortality as the
    /// driver applies it to the projection's (DQ-1).
    pub underwriting: Option<Arc<UnderwritingAdjustments>>,
    pub cell: Arc<ParWlCell>,
}

/// Borrowed, zero-allocation view of [`ParWlSpec`] for hot-path ALM stepping
/// without cloning `product_id`, `cash_value_factors`, or `Arc`s.
#[derive(Debug, Clone, Copy)]
pub struct ParWlSpecRef<'a> {
    pub product_id: &'a str,
    pub issue_age: u32,
    pub issue_year: Option<u32>,
    pub face_amount: f64,
    pub premium_years: u32,
    pub cash_value_factors: &'a [f64],
    pub election: Election,
    pub minimum_accumulation_rate: f64,
    pub underwriting: Option<&'a UnderwritingAdjustments>,
    pub cell: &'a ParWlCell,
}

impl ParWlSpec {
    #[inline]
    pub fn as_ref(&self) -> ParWlSpecRef<'_> {
        ParWlSpecRef {
            product_id: &self.product_id,
            issue_age: self.issue_age,
            issue_year: self.issue_year,
            face_amount: self.face_amount,
            premium_years: self.premium_years,
            cash_value_factors: &self.cash_value_factors,
            election: self.election,
            minimum_accumulation_rate: self.minimum_accumulation_rate,
            underwriting: self.underwriting.as_deref(),
            cell: &self.cell,
        }
    }
}

/// The dividend for one policy year, worked out at its start (REQ-403 step
/// 2), or carried on the inforce row for the year in force at the extract
/// (D-6).
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DividendYear {
    /// Per unit of base face, unfloored.
    pub base: DividendComponents,
    /// Per unit of PUA face, unfloored.
    pub pua: DividendComponents,
    /// The PUA face in force during the year, which `pua` is paid on.
    pub pua_face: f64,
}

impl DividendYear {
    /// The year's dividend per policy: each component floored (REQ-107),
    /// on the base face and the PUA face.
    pub fn total(&self, face: f64) -> f64 {
        face * self.base.total() + self.pua_face * self.pua.total()
    }

    /// Per policy, by component, before the floors (REQ-507).
    pub fn components(&self, face: f64) -> DividendComponents {
        combine(&self.base, face, &self.pua, self.pua_face)
    }

    /// Per policy, by component, after the floors (REQ-507).
    pub fn components_floored(&self, face: f64) -> DividendComponents {
        combine(
            &self.base.floored(),
            face,
            &self.pua.floored(),
            self.pua_face,
        )
    }
}

fn combine(
    base: &DividendComponents,
    face: f64,
    pua: &DividendComponents,
    pua_face: f64,
) -> DividendComponents {
    DividendComponents {
        interest: face * base.interest + pua_face * pua.interest,
        mortality: face * base.mortality + pua_face * pua.mortality,
        expense: face * base.expense + pua_face * pua.expense,
    }
}

/// What a par WL policy carries between months, per policy in force.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParWlState {
    pub pua_face: f64,
    /// The accumulate share's deposit.
    pub accumulate: Deposit,
    /// The premium-reduction share's deposit, which pays premiums (REQ-304).
    pub premium_reduction: Deposit,
    /// One-year term bought at the last anniversary; expires at the next.
    pub oyt_amount: f64,
    /// The scale taken up at the last anniversary (reported).
    pub scale: DividendScale,
    /// The dividend for the current policy year. `None` only for new
    /// business before its first month.
    pub year: Option<DividendYear>,
    /// The deposit rate last converted: the block's annual rate and its
    /// monthly result (D-5, #226 gap 5).
    pub deposit_rate: Option<(f64, f64)>,
}

/// The month's rates from the block (D-10).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ParWlInputs {
    /// The scale most recently set, which an anniversary takes up.
    pub latest_scale: DividendScale,
    /// The year's earned rate less the accumulation spread, annual.
    pub deposit_rate_annual: f64,
}

/// A dividend's split across the options, in money.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Applied {
    pub cash: f64,
    pub premium_reduction: f64,
    pub accumulate: f64,
    pub pua: f64,
    pub oyt: f64,
}

impl Applied {
    fn scaled(&self, k: f64) -> Self {
        Self {
            cash: self.cash * k,
            premium_reduction: self.premium_reduction * k,
            accumulate: self.accumulate * k,
            pua: self.pua * k,
            oyt: self.oyt * k,
        }
    }
}

/// The par WL month per policy in force, before decrements.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ParWlMonth {
    /// The dividend paid at this anniversary (zero in any other month).
    pub dividend_paid: f64,
    pub applied: Applied,
    /// The dividend paid, by component, before and after the floors.
    pub paid_components: DividendComponents,
    pub paid_components_floored: DividendComponents,
    pub pua_face_bought: f64,
    pub oyt_bought: f64,
    /// The current year's dividend per policy, for a death this month and
    /// for the final dividend at maturity.
    pub year_dividend: f64,
    /// Months of the policy year through this one, 1..=12 (Q-2).
    pub months_of_year: u32,
    pub premium_from_deposit: f64,
    pub deposit_interest: f64,
    /// Both deposits, at the start of the month and after interest.
    pub deposits_bom: f64,
    pub deposits_eom: f64,
    pub pua_face: f64,
    pub pua_cash_value: f64,
    pub oyt_amount: f64,
    pub guaranteed_cash_value: f64,
    pub scale: DividendScale,
    pub matures: bool,
}

/// The par WL month as expected flows: the month times the start-of-month
/// in-force, and what the decrements release.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ParWlFlows {
    pub dividend_paid: f64,
    pub applied: Applied,
    pub paid_components: DividendComponents,
    pub paid_components_floored: DividendComponents,
    pub pua_face_bought: f64,
    pub oyt_bought: f64,
    /// The pro-rata dividend to this month's deaths (REQ-406).
    pub dividend_at_death: f64,
    /// The final dividend to the survivors of the maturity month (REQ-404).
    pub dividend_at_maturity: f64,
    pub premium_from_deposit: f64,
    pub deposit_interest: f64,
    pub deposits_bom: f64,
    pub deposits_eom: f64,
    pub deposits_released_at_death: f64,
    pub deposits_released_at_lapse: f64,
    pub deposits_released_at_maturity: f64,
    /// Per policy, not scaled: rates, as the death benefit is.
    pub pua_face: f64,
    pub pua_cash_value: f64,
    pub oyt_amount: f64,
    pub guaranteed_cash_value: f64,
    pub scale: DividendScale,
}

impl ParWlCell {
    /// `R_t` at every year end, `t = 0..=n`, from the statutory CRVM
    /// terminals and the GCV, by [`base_reserve_per_unit`] (D-4).
    pub fn base_reserve_by_year(crvm_terminal: &[f64], cash_value_factors: &[f64]) -> Vec<f64> {
        (0..crvm_terminal.len() as u32)
            .map(|t| base_reserve_per_unit(crvm_terminal, cash_value_factors, 12 * t))
            .collect()
    }
}

impl ParWlSpecRef<'_> {
    fn fail(&self, what: impl std::fmt::Display) -> ActuarialError {
        ActuarialError::Validation(format!("{}: {what}", self.product_id))
    }

    /// REQ-102 for the policy year the clock starts: the base and the PUA
    /// dividends per unit, on the PUA face now in force.
    fn work_out_year(
        &self,
        clock: &PolicyClock,
        state: &ParWlState,
        annual_mortality_rate: Option<f64>,
    ) -> ActuarialResult<DividendYear> {
        let year = clock.policy_year();
        let t = year as usize;
        let actual_q = annual_mortality_rate.ok_or_else(|| {
            self.fail(format!(
                "projection mortality not available for issue age {} policy year {year}",
                self.issue_age
            ))
        })?;
        let expected_q = annual_mortality(
            &self.cell.expected_mortality,
            self.underwriting,
            self.issue_age,
            clock,
        )
        .ok_or_else(|| {
            self.fail(format!(
                "dividend bundle '{}': mortality rate not available for issue age {} policy year {year}",
                self.cell.dividend_bundle, self.issue_age
            ))
        })?;
        let layer = |v: &[f64], what: &str| -> ActuarialResult<(f64, f64)> {
            match (v.get(t - 1), v.get(t)) {
                (Some(&s), Some(&e)) => Ok((s, e)),
                _ => Err(self.fail(format!("no {what} for policy year {year}"))),
            }
        };
        let (r_start, r_end) = layer(&self.cell.base_reserve, "base reserve")?;
        let (a_start, a_end) = layer(&self.cell.valuation.a, "PUA reserve")?;
        let rates = YearRates {
            expected_interest: self.cell.expected_interest,
            expected_q,
            actual_q,
            scale: state.scale,
        };
        Ok(DividendYear {
            base: rates.base(r_start, r_end),
            pua: rates.pua(a_start, a_end),
            pua_face: state.pua_face,
        })
    }
}

/// Par WL's loan is secured by the GCV, the PUA cash value and the deposits
/// (`spec/policy-loans` O-8). The deposits are paid beside the surrender value
/// and released with it. The dividend reads nothing from the loan: non-direct
/// recognition (O-10).
impl super::loan::Collateral for ParWlSpecRef<'_> {
    fn beside(&self, unit: &ParWlMonth) -> f64 {
        unit.deposits_eom
    }

    fn released(&self, unit: &ParWlMonth) -> f64 {
        unit.deposits_eom
    }
}

impl ContractFamily for ParWlSpecRef<'_> {
    type State = ParWlState;
    type Inputs = ParWlInputs;
    type Unit = ParWlMonth;
    type Flows = ParWlFlows;

    /// The dividend's `q′` is the projection's own rate (REQ-451).
    const SEES_MORTALITY: bool = true;

    fn product_id(&self) -> &str {
        self.product_id
    }

    fn issue_age(&self) -> u32 {
        self.issue_age
    }

    fn validate(&self) -> ActuarialResult<()> {
        if self.face_amount.is_nan() || self.face_amount <= 0.0 {
            return Err(self.fail("face amount must be positive"));
        }
        if self.premium_years == 0 {
            return Err(self.fail("premium years must be at least 1"));
        }
        if self.cash_value_factors.is_empty() {
            return Err(self.fail("par WL needs a guaranteed cash value schedule"));
        }
        if self.issue_age >= LIMITING_AGE {
            return Err(self.fail("issue age is at or past the limiting age"));
        }
        if !self.minimum_accumulation_rate.is_finite() {
            return Err(self.fail("minimum accumulation rate must be a number"));
        }
        // Every vector runs to the limiting age: t = 0..=n.
        let n = (LIMITING_AGE - self.issue_age) as usize;
        for (what, len) in [
            ("base reserve", self.cell.base_reserve.len()),
            ("guaranteed-basis NSP", self.cell.guaranteed.a.len()),
            ("valuation-basis NSP", self.cell.valuation.a.len()),
        ] {
            if len < n + 1 {
                return Err(self.fail(format!(
                    "{what} has {len} durations; issue age {} needs {}",
                    self.issue_age,
                    n + 1
                )));
            }
        }
        self.election.check().map_err(|e| self.fail(e))
    }

    fn contract_month(
        &self,
        clock: &PolicyClock,
        state: &mut ParWlState,
        inputs: &ParWlInputs,
        base_annual_lapse: f64,
        premium: &PremiumDue,
        annual_mortality_rate: Option<f64>,
    ) -> ActuarialResult<Option<ContractMonth<ParWlMonth>>> {
        let year = clock.policy_year();
        let completed = (year - 1) as usize;
        let face = self.face_amount;
        let mut unit = ParWlMonth {
            deposits_bom: state.accumulate.value + state.premium_reduction.value,
            ..ParWlMonth::default()
        };

        // REQ-403 step 1 — at an anniversary after the first, pay the year
        // just ended and apply it; expire the OYT; take up the scale.
        if clock.is_anniversary() {
            if year > 1 {
                let ended = state.year.ok_or_else(|| {
                    self.fail(format!(
                        "no dividend declared for policy year {} to pay at its anniversary",
                        year - 1
                    ))
                })?;
                let paid = ended.total(face);
                let e = &self.election;
                let applied = Applied {
                    cash: paid * e.cash,
                    premium_reduction: paid * e.premium_reduction,
                    accumulate: paid * e.accumulate,
                    pua: paid * e.pua,
                    oyt: paid * e.oyt,
                };
                state.premium_reduction.add(applied.premium_reduction);
                state.accumulate.add(applied.accumulate);
                let price = |v: Option<f64>, what: &str| {
                    v.filter(|p| *p > 0.0).ok_or_else(|| {
                        self.fail(format!("no {what} price at duration {completed}"))
                    })
                };
                if applied.pua > 0.0 {
                    let nsp = price(self.cell.guaranteed.a.get(completed).copied(), "PUA")?;
                    unit.pua_face_bought = applied.pua / nsp;
                    state.pua_face += unit.pua_face_bought;
                }
                state.oyt_amount = 0.0;
                if applied.oyt > 0.0 {
                    let nsp = price(self.cell.guaranteed.one_year_term(completed), "OYT")?;
                    unit.oyt_bought = applied.oyt / nsp;
                    state.oyt_amount = unit.oyt_bought;
                }
                unit.dividend_paid = paid;
                unit.applied = applied;
                unit.paid_components = ended.components(face);
                unit.paid_components_floored = ended.components_floored(face);
            }
            state.scale = inputs.latest_scale;
            // REQ-403 step 2 — the year now starting.
            state.year = Some(self.work_out_year(clock, state, annual_mortality_rate)?);
        }
        let current = state.year.ok_or_else(|| {
            self.fail(format!(
                "no dividend declared for policy year {year} (an inforce policy carries its year's)"
            ))
        })?;

        // REQ-304 — the premium-reduction deposit pays the premium due.
        let premium_payable = year <= self.premium_years;
        if premium_payable && premium.due > 0.0 && self.election.premium_reduction > 0.0 {
            unit.premium_from_deposit = state.premium_reduction.draw(premium.due);
        }

        // REQ-302 — interest on both deposits, at the block's rate floored at
        // the product's minimum, converted only when the block's rate changes.
        let monthly = match state.deposit_rate {
            Some((annual, monthly)) if annual.to_bits() == inputs.deposit_rate_annual.to_bits() => {
                monthly
            }
            _ => {
                let monthly = deposit_rate_monthly(
                    inputs.deposit_rate_annual,
                    self.minimum_accumulation_rate,
                );
                state.deposit_rate = Some((inputs.deposit_rate_annual, monthly));
                monthly
            }
        };
        unit.deposit_interest =
            state.accumulate.credit(monthly) + state.premium_reduction.credit(monthly);
        unit.deposits_eom = state.accumulate.value + state.premium_reduction.value;

        // REQ-407 — the month's terms. The GCV and the PUA cash value step at
        // the anniversary and stay flat in the year (DEC-4).
        let gcv = cash_value(face, Some(self.cash_value_factors), year);
        let pua_cv = state.pua_face * self.cell.guaranteed.a[completed];
        let matures = clock.attained_age_months + 1 >= LIMITING_AGE * 12;

        unit.year_dividend = current.total(face);
        unit.months_of_year = (clock.policy_month - 1) % 12 + 1;
        unit.pua_face = state.pua_face;
        unit.pua_cash_value = pua_cv;
        unit.oyt_amount = state.oyt_amount;
        unit.guaranteed_cash_value = gcv;
        unit.scale = state.scale;
        unit.matures = matures;

        Ok(Some(ContractMonth {
            premium_payable,
            death_benefit: face + state.pua_face + state.oyt_amount,
            surrender_value: gcv + pua_cv,
            annual_lapse: base_annual_lapse,
            ending: matures.then_some(Ending::Matures {
                benefit: face + state.pua_face,
            }),
            unit,
        }))
    }

    fn flows(&self, u: &ParWlMonth, d: &Decrements) -> ParWlFlows {
        let pro_rata = u.months_of_year as f64 / 12.0;
        let scale_c = |c: &DividendComponents| DividendComponents {
            interest: c.interest * d.bom,
            mortality: c.mortality * d.bom,
            expense: c.expense * d.bom,
        };
        ParWlFlows {
            dividend_paid: u.dividend_paid * d.bom,
            applied: u.applied.scaled(d.bom),
            paid_components: scale_c(&u.paid_components),
            paid_components_floored: scale_c(&u.paid_components_floored),
            pua_face_bought: u.pua_face_bought * d.bom,
            oyt_bought: u.oyt_bought * d.bom,
            dividend_at_death: d.deaths * u.year_dividend * pro_rata,
            dividend_at_maturity: if u.matures {
                d.eom * u.year_dividend
            } else {
                0.0
            },
            premium_from_deposit: u.premium_from_deposit * d.bom,
            deposit_interest: u.deposit_interest * d.bom,
            deposits_bom: u.deposits_bom * d.bom,
            deposits_eom: u.deposits_eom * d.bom,
            deposits_released_at_death: d.deaths * u.deposits_eom,
            deposits_released_at_lapse: d.lapses * u.deposits_eom,
            deposits_released_at_maturity: if u.matures {
                d.eom * u.deposits_eom
            } else {
                0.0
            },
            pua_face: u.pua_face,
            pua_cash_value: u.pua_cash_value,
            oyt_amount: u.oyt_amount,
            guaranteed_cash_value: u.guaranteed_cash_value,
            scale: u.scale,
        }
    }
}

impl super::loan::Collateral for ParWlSpec {
    fn beside(&self, unit: &ParWlMonth) -> f64 {
        self.as_ref().beside(unit)
    }

    fn released(&self, unit: &ParWlMonth) -> f64 {
        self.as_ref().released(unit)
    }
}

impl ContractFamily for ParWlSpec {
    type State = ParWlState;
    type Inputs = ParWlInputs;
    type Unit = ParWlMonth;
    type Flows = ParWlFlows;

    /// The dividend's `q′` is the projection's own rate (REQ-451).
    const SEES_MORTALITY: bool = true;

    fn product_id(&self) -> &str {
        &self.product_id
    }

    fn issue_age(&self) -> u32 {
        self.issue_age
    }

    fn validate(&self) -> ActuarialResult<()> {
        self.as_ref().validate()
    }

    fn contract_month(
        &self,
        clock: &PolicyClock,
        state: &mut ParWlState,
        inputs: &ParWlInputs,
        base_annual_lapse: f64,
        premium: &PremiumDue,
        annual_mortality_rate: Option<f64>,
    ) -> ActuarialResult<Option<ContractMonth<ParWlMonth>>> {
        self.as_ref().contract_month(
            clock,
            state,
            inputs,
            base_annual_lapse,
            premium,
            annual_mortality_rate,
        )
    }

    fn flows(&self, u: &ParWlMonth, d: &Decrements) -> ParWlFlows {
        self.as_ref().flows(u, d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
    use crate::fixed::{
        FixedProductSpec, ProjectionAssumptions, WholeLifeProduct, crvm_whole_life_reserves,
        whole_life_values,
    };
    use crate::mortality::{MortalityTable, PrecomputedMortalityTable};
    use crate::policy_month::loan::Loaned;
    use crate::policy_month::{MonthStep, PolicyMonthState, PremiumTerms, step_month};

    fn table(years: u32) -> MortalityAssumptionSet {
        let mut rates = Vec::new();
        for issue_age in 20..=100 {
            for policy_year in 1..=years {
                let attained_age = issue_age + policy_year;
                rates.push((0.001 * (1.05_f64).powi(attained_age as i32 - 30)).min(1.0));
            }
        }
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &MortalityTable::new(rates, 20, 100, years, 0),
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

    fn cash_values() -> Vec<f64> {
        (0..100).map(|y| (0.03 * y as f64).min(0.95)).collect()
    }

    /// A cell whose dividend bundle is the projection's own mortality at 4%.
    fn cell(issue_age: u32, premium_years: u32, expected: MortalityAssumptionSet) -> ParWlCell {
        let stat = table(100);
        let crvm = crvm_whole_life_reserves(issue_age, None, premium_years, &stat, 0.04).unwrap();
        ParWlCell {
            base_reserve: ParWlCell::base_reserve_by_year(&crvm.terminal, &cash_values()),
            dividend_bundle: "div_test".into(),
            expected_interest: 0.04,
            expected_mortality: Arc::new(expected),
            guaranteed: whole_life_values(issue_age, None, &stat, 0.03).unwrap(),
            valuation: whole_life_values(issue_age, None, &stat, 0.04).unwrap(),
        }
    }

    fn spec(issue_age: u32, face: f64, premium_years: u32, election: Election) -> ParWlSpec {
        ParWlSpec {
            product_id: "PAR_WL".into(),
            issue_age,
            issue_year: None,
            face_amount: face,
            premium_years,
            cash_value_factors: cash_values(),
            election,
            minimum_accumulation_rate: 0.03,
            underwriting: None,
            cell: Arc::new(cell(issue_age, premium_years, table(100))),
        }
    }

    fn only(option: &str) -> Election {
        let mut e = Election::default();
        match option {
            "cash" => e.cash = 1.0,
            "premium_reduction" => e.premium_reduction = 1.0,
            "accumulate" => e.accumulate = 1.0,
            "pua" => e.pua = 1.0,
            "oyt" => e.oyt = 1.0,
            _ => unreachable!(),
        }
        e
    }

    /// The scale that makes every component zero: `i′ = i`, `X = 0`.
    fn zero_scale() -> ParWlInputs {
        ParWlInputs {
            latest_scale: DividendScale {
                interest_rate: 0.04,
                expense_per_unit: 0.0,
            },
            deposit_rate_annual: 0.045,
        }
    }

    /// REQ-701, the WL identity: with the dividend basis equal to the
    /// projection's and a zero scale, no dividend is ever paid, and every
    /// driver field equals whole life's, bit for bit, to maturity, under
    /// each option and a split.
    #[test]
    fn par_wl_with_a_zero_dividend_is_whole_life() {
        let mort = table(100);
        let lapse = lapse();
        let split = Election {
            pua: 0.5,
            accumulate: 0.25,
            premium_reduction: 0.25,
            ..Election::default()
        };
        let elections = [
            only("cash"),
            only("premium_reduction"),
            only("accumulate"),
            only("pua"),
            only("oyt"),
            split,
        ];
        let mut months = 0;
        for (issue_age, face, annual, premium_years) in
            [(25, 250_000.0, 3_000.0, 20), (100, 10_000.0, 2_500.0, 100)]
        {
            let wl = FixedProductSpec::WholeLife(
                WholeLifeProduct::new("WL", issue_age, face, annual, premium_years)
                    .with_cash_values(cash_values()),
            );
            for election in elections {
                let par = spec(issue_age, face, premium_years, election);
                for mode in [1u32, 2, 4, 12] {
                    for with_lapse in [false, true] {
                        let a = if with_lapse {
                            ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse)
                        } else {
                            ProjectionAssumptions::new(&mort, 0.04)
                        };
                        let terms = PremiumTerms { annual, mode };
                        let mut s_wl = PolicyMonthState::<()>::at_issue(issue_age);
                        let mut s_par = PolicyMonthState::<ParWlState>::at_issue(issue_age);
                        loop {
                            let w = step_month(&wl, &mut s_wl, &a, terms, &()).unwrap();
                            let p = step_month(&par, &mut s_par, &a, terms, &zero_scale()).unwrap();
                            let (Some(w), Some(p)) = (w, p) else {
                                assert_eq!(s_wl.inforce.to_bits(), s_par.inforce.to_bits());
                                break;
                            };
                            assert_eq!(p.contract.dividend_paid, 0.0);
                            assert_eq!(p.contract.premium_from_deposit, 0.0);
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
                            } = w;
                            assert_eq!(policy_month, p.policy_month);
                            for (name, a, b) in [
                                ("bom_inforce", bom_inforce, p.bom_inforce),
                                ("premium", premium, p.premium),
                                ("death_benefit", death_benefit, p.death_benefit),
                                ("death_claims", death_claims, p.death_claims),
                                ("surrender_value", surrender_value, p.surrender_value),
                                (
                                    "surrender_benefits",
                                    surrender_benefits,
                                    p.surrender_benefits,
                                ),
                                ("maturity_benefit", maturity_benefit, p.maturity_benefit),
                                ("eom_inforce", eom_inforce, p.eom_inforce),
                                ("mortality_rate", mortality_rate, p.mortality_rate),
                                ("lapse_rate", lapse_rate, p.lapse_rate),
                            ] {
                                assert_eq!(
                                    a.to_bits(),
                                    b.to_bits(),
                                    "{name}, issue age {issue_age}, {election:?}, mode {mode}, month {policy_month}"
                                );
                            }
                            months += 1;
                        }
                    }
                }
            }
        }
        // (1,140 + 240) months × 6 elections × 4 modes × 2 lapse settings.
        assert_eq!(months, 66_240);
    }

    fn first_step_error(par: &ParWlSpec, mort: &MortalityAssumptionSet) -> String {
        let a = ProjectionAssumptions::new(mort, 0.04);
        let mut s = PolicyMonthState::<ParWlState>::at_issue(par.issue_age);
        step_month(
            par,
            &mut s,
            &a,
            PremiumTerms {
                annual: 1_000.0,
                mode: 1,
            },
            &zero_scale(),
        )
        .unwrap_err()
        .to_string()
    }

    #[test]
    fn an_election_must_sum_to_one() {
        let mut e = only("pua");
        e.cash = 0.25;
        let err = first_step_error(&spec(40, 100_000.0, 20, e), &table(100));
        assert!(
            err.contains("PAR_WL") && err.contains("sum to 1.25"),
            "{err}"
        );
        let mut e = only("pua");
        e.pua = 1.5;
        e.cash = -0.5;
        let err = first_step_error(&spec(40, 100_000.0, 20, e), &table(100));
        assert!(err.contains("'cash'"), "{err}");
    }

    /// REQ-106: a missing expected rate is an error naming the product, the
    /// bundle and the item; no rate is substituted.
    #[test]
    fn a_missing_expected_rate_names_the_product_the_bundle_and_the_year() {
        let mort = table(100);
        let mut par = spec(40, 100_000.0, 20, only("cash"));
        // The dividend bundle covers thirty policy years.
        par.cell = Arc::new(cell(40, 20, table(30)));
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let mut s = PolicyMonthState::<ParWlState>::at_issue(40);
        let terms = PremiumTerms {
            annual: 2_000.0,
            mode: 1,
        };
        for _ in 0..360 {
            step_month(&par, &mut s, &a, terms, &zero_scale())
                .unwrap()
                .unwrap();
        }
        let err = step_month(&par, &mut s, &a, terms, &zero_scale())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("PAR_WL")
                && err.contains("div_test")
                && err.contains("mortality")
                && err.contains("policy year 31"),
            "{err}"
        );
    }

    /// D-6, the extract convention: an inforce policy whose first projected
    /// month starts a policy year pays the dividend it carries for the year
    /// just ended, then works out the new year's.
    #[test]
    fn an_inforce_policy_pays_its_carried_dividend_at_its_first_anniversary() {
        let mort = table(100);
        let par = spec(40, 100_000.0, 20, only("cash"));
        let carried = DividendYear {
            base: DividendComponents {
                interest: 0.002,
                mortality: 0.0005,
                expense: -0.0001,
            },
            pua: DividendComponents::default(),
            pua_face: 0.0,
        };
        let mut s = PolicyMonthState {
            inforce: 0.9,
            clock: PolicyClock {
                policy_month: 61,
                attained_age_months: 45 * 12,
                issue_year: None,
            },
            rates: Default::default(),
            contract: ParWlState {
                year: Some(carried),
                ..ParWlState::default()
            },
        };
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let step = step_month(
            &par,
            &mut s,
            &a,
            PremiumTerms {
                annual: 2_000.0,
                mode: 1,
            },
            &zero_scale(),
        )
        .unwrap()
        .unwrap();
        // 100,000 × (0.002 + 0.0005), the expense floored to zero.
        let paid = 100_000.0 * (0.002 + 0.0005);
        assert!((step.contract.dividend_paid - 0.9 * paid).abs() < 1e-9);
        assert!((step.contract.applied.cash - 0.9 * paid).abs() < 1e-9);
        assert!(
            (step.contract.paid_components.expense - 0.9 * 100_000.0 * -0.0001).abs() < 1e-9,
            "the unfloored expense is reported"
        );
        assert_eq!(step.contract.paid_components_floored.expense, 0.0);
        // The new year's dividend, on the zero scale, is zero.
        assert_eq!(s.contract.year.unwrap().total(100_000.0), 0.0);
    }

    /// An inforce policy mid-year without its declared dividend fails
    /// rather than pays nothing (REQ-108).
    #[test]
    fn an_inforce_policy_mid_year_needs_its_declared_dividend() {
        let mort = table(100);
        let par = spec(40, 100_000.0, 20, only("cash"));
        let mut s = PolicyMonthState {
            inforce: 0.9,
            clock: PolicyClock {
                policy_month: 65,
                attained_age_months: 45 * 12 + 4,
                issue_year: None,
            },
            rates: Default::default(),
            contract: ParWlState::default(),
        };
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let err = step_month(
            &par,
            &mut s,
            &a,
            PremiumTerms {
                annual: 2_000.0,
                mode: 1,
            },
            &zero_scale(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("policy year 6"), "{err}");
    }

    /// D-4, T-108: `R_t` is the reserve the books carry at each year end,
    /// with the GCV of the year just completed.
    #[test]
    fn r_t_is_the_booked_base_reserve_at_each_year_end() {
        let terminal = [0.0, 0.01, 0.03, 0.06];
        let factors = [0.0, 0.02, 0.05, 0.07];
        let r = ParWlCell::base_reserve_by_year(&terminal, &factors);
        // R_0: CRVM 0 floored at year 1's GCV (0.0); R_1: max(0.01, year 1's
        // 0.0); R_2: max(0.03, year 2's 0.02); R_3: max(0.06, year 3's 0.05).
        assert_eq!(r, vec![0.0, 0.01, 0.03, 0.06]);
        // Where the GCV governs: year 2's GCV above CRVM's terminal 2.
        let factors = [0.0, 0.04, 0.05, 0.07];
        let r = ParWlCell::base_reserve_by_year(&terminal, &factors);
        assert_eq!(r[2], 0.04);
        assert_eq!(r[2], base_reserve_per_unit(&terminal, &factors, 24));
    }

    // ── Hand years (T-107, REQ-702) ──────────────────────────────────
    //
    // The figures are worked from the requirements in a script outside the
    // engine (not committed), on a cell whose vectors are chosen by hand:
    // issue age 60, face 100,000, annual premium 3,000 paid annually;
    // projection q′ = 0.01 and expected q = 0.012, flat; expected i = 0.04;
    //   R_t = 0.02 + 0.015 t, A^val_t = 0.30 + 0.01 t, A^gtd_t = 0.35 + 0.01 t
    //   (each capped at 1), q^gtd = 0.01 at 3%, GCV factor 0.03 (y − 1).
    // Year 1 at i′ = 0.05, X = 0.0004, per unit:
    //   interest 0.02 × 0.01 = 0.0002; mortality 0.002 × (1 − 0.035) = 0.00193;
    //   expense 0.0004; per policy 253.

    fn flat(q: f64) -> MortalityAssumptionSet {
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &MortalityTable::new(vec![q; 81 * 100], 20, 100, 100, 0),
            &[],
        ))
    }

    fn hand_spec(election: Election) -> ParWlSpec {
        let n = 61;
        let by = |f: &dyn Fn(f64) -> f64| (0..n).map(|t| f(t as f64).min(1.0)).collect::<Vec<_>>();
        ParWlSpec {
            product_id: "PAR_HAND".into(),
            issue_age: 60,
            issue_year: None,
            face_amount: 100_000.0,
            premium_years: 100,
            cash_value_factors: (0..100).map(|y| (0.03 * y as f64).min(0.95)).collect(),
            election,
            minimum_accumulation_rate: 0.03,
            underwriting: None,
            cell: Arc::new(ParWlCell {
                base_reserve: by(&|t| 0.02 + 0.015 * t),
                dividend_bundle: "div_hand".into(),
                expected_interest: 0.04,
                expected_mortality: Arc::new(flat(0.012)),
                guaranteed: WholeLifeValues {
                    q: vec![0.01; n - 1],
                    a: by(&|t| 0.35 + 0.01 * t),
                    interest: 0.03,
                },
                valuation: WholeLifeValues {
                    q: vec![0.01; n - 1],
                    a: by(&|t| 0.30 + 0.01 * t),
                    interest: 0.04,
                },
            }),
        }
    }

    fn scale(i_prime: f64) -> ParWlInputs {
        ParWlInputs {
            latest_scale: DividendScale {
                interest_rate: i_prime,
                expense_per_unit: 0.0004,
            },
            deposit_rate_annual: 0.045,
        }
    }

    /// March from issue, `inputs(month)` each month, premium `annual`;
    /// the steps and the final state.
    fn march(
        spec: &ParWlSpec,
        annual: f64,
        months: u32,
        inputs: impl Fn(u32) -> ParWlInputs,
    ) -> (Vec<MonthStep<ParWlFlows>>, PolicyMonthState<ParWlState>) {
        let mort = flat(0.01);
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let mut s = PolicyMonthState::<ParWlState>::at_issue(spec.issue_age);
        let mut steps = Vec::new();
        for m in 1..=months {
            let Some(step) = step_month(
                spec,
                &mut s,
                &a,
                PremiumTerms { annual, mode: 1 },
                &inputs(m),
            )
            .unwrap() else {
                break;
            };
            steps.push(step);
        }
        (steps, s)
    }

    /// `a` per policy in force (`flow / bom`) equals the hand figure `b`.
    fn per_policy(flow: f64, step: &MonthStep<ParWlFlows>, b: f64) {
        let a = flow / step.bom_inforce;
        assert!(
            (a - b).abs() <= 1e-9 * b.abs().max(1.0),
            "{a} vs {b}, month {}",
            step.policy_month
        );
    }

    fn near(a: f64, b: f64) {
        assert!((a - b).abs() <= 1e-9 * b.abs().max(1.0), "{a} vs {b}");
    }

    #[test]
    fn hand_year_one_dividend_in_cash() {
        let (steps, _) = march(&hand_spec(only("cash")), 3_000.0, 13, |_| scale(0.05));
        for s in &steps[..12] {
            assert_eq!(s.contract.dividend_paid, 0.0, "nothing paid in year 1");
        }
        let m13 = &steps[12];
        per_policy(m13.contract.dividend_paid, m13, 253.0);
        per_policy(m13.contract.applied.cash, m13, 253.0);
        per_policy(m13.contract.paid_components.interest, m13, 20.0);
        per_policy(m13.contract.paid_components.mortality, m13, 193.0);
        per_policy(m13.contract.paid_components.expense, m13, 40.0);
        near(m13.death_benefit, 100_000.0);
        near(m13.surrender_value, 3_000.0);
    }

    /// PUA: 253 buys 253 / 0.36 = 702.78 of face; the death benefit and the
    /// surrender value grow by the face and by its value. The year-2
    /// dividend adds the PUA's own: 702.78 × (0.31 × 0.01 + 0.002 × 0.68).
    #[test]
    fn hand_pua_purchase_and_its_own_dividend() {
        let (steps, _) = march(&hand_spec(only("pua")), 3_000.0, 25, |_| scale(0.05));
        let m13 = &steps[12];
        per_policy(m13.contract.pua_face_bought, m13, 702.777_777_777_777_8);
        near(m13.death_benefit, 100_702.777_777_777_78);
        near(m13.surrender_value, 3_253.0);
        let m25 = &steps[24];
        per_policy(m25.contract.dividend_paid, m25, 268.134_388_888_888_9);
    }

    /// OYT: 253 buys 253 × 1.03 / 0.01 = 26,059 of term for year 2, which
    /// adds to the death benefit, not the surrender value, and expires at
    /// the next anniversary, when year 2's 265 buys 27,295.
    #[test]
    fn hand_oyt_purchase_and_expiry() {
        let (steps, _) = march(&hand_spec(only("oyt")), 3_000.0, 25, |_| scale(0.05));
        let m13 = &steps[12];
        per_policy(m13.contract.oyt_bought, m13, 26_059.0);
        near(m13.death_benefit, 126_059.0);
        near(m13.surrender_value, 3_000.0);
        near(steps[23].death_benefit, 126_059.0);
        let m25 = &steps[24];
        per_policy(m25.contract.dividend_paid, m25, 265.0);
        near(m25.death_benefit, 100_000.0 + 265.0 * 103.0);
    }

    /// Accumulate: 253 on deposit, credited at (1.045)^(1/12) − 1 the same
    /// month: 253.929_726_778_310_5.
    #[test]
    fn hand_accumulate() {
        let (steps, _) = march(&hand_spec(only("accumulate")), 3_000.0, 13, |_| scale(0.05));
        let m13 = &steps[12];
        per_policy(m13.contract.applied.accumulate, m13, 253.0);
        per_policy(m13.contract.deposits_eom, m13, 253.929_726_778_310_5);
        near(m13.death_benefit, 100_000.0);
    }

    /// Premium reduction: 253 on deposit pays 253 of the 3,000 premium; cash
    /// pays 2,747; nothing is left. With a premium of 100 instead, 100 is
    /// drawn and 153 stays on deposit, earning interest.
    #[test]
    fn hand_premium_reduction_short_and_excess() {
        let (steps, s) = march(&hand_spec(only("premium_reduction")), 3_000.0, 13, |_| {
            scale(0.05)
        });
        let m13 = &steps[12];
        per_policy(m13.premium, m13, 3_000.0);
        per_policy(m13.contract.premium_from_deposit, m13, 253.0);
        assert_eq!(s.contract.premium_reduction.value, 0.0);

        let (steps, _) = march(&hand_spec(only("premium_reduction")), 100.0, 13, |_| {
            scale(0.05)
        });
        let m13 = &steps[12];
        per_policy(m13.contract.premium_from_deposit, m13, 100.0);
        per_policy(m13.contract.deposits_eom, m13, 153.562_245_838_266_85);
    }

    /// A split: half PUA, half accumulate. And premium reduction split with
    /// accumulate: the premium draws only its own deposit.
    #[test]
    fn hand_split_elections() {
        let e = Election {
            pua: 0.5,
            accumulate: 0.5,
            ..Election::default()
        };
        let (steps, _) = march(&hand_spec(e), 3_000.0, 13, |_| scale(0.05));
        let m13 = &steps[12];
        per_policy(m13.contract.applied.pua, m13, 126.5);
        per_policy(m13.contract.applied.accumulate, m13, 126.5);
        per_policy(m13.contract.pua_face_bought, m13, 351.388_888_888_888_9);

        let e = Election {
            premium_reduction: 0.5,
            accumulate: 0.5,
            ..Election::default()
        };
        let (steps, s) = march(&hand_spec(e), 3_000.0, 13, |_| scale(0.05));
        let m13 = &steps[12];
        per_policy(m13.contract.premium_from_deposit, m13, 126.5);
        assert_eq!(s.contract.premium_reduction.value, 0.0);
        near(
            s.contract.accumulate.value,
            126.5 * (1.045_f64).powf(1.0 / 12.0),
        );
    }

    /// i′ = 0.03 below i: the interest component, −20 per policy, is floored
    /// to zero and does not reduce the mortality and expense gains: 233.
    #[test]
    fn hand_a_floored_component() {
        let (steps, _) = march(&hand_spec(only("cash")), 3_000.0, 13, |_| scale(0.03));
        let m13 = &steps[12];
        per_policy(m13.contract.dividend_paid, m13, 233.0);
        per_policy(m13.contract.paid_components.interest, m13, -20.0);
        assert_eq!(m13.contract.paid_components_floored.interest, 0.0);
    }

    /// A death in month 5 of year 1 is paid 253 × 5 / 12 (Q-2); the final
    /// dividend at maturity is year 60's: 100,000 × (0.905 × 0.01 + 0.002 ×
    /// 0.08 + 0.0004) = 961, to the survivors of the maturity month.
    #[test]
    fn hand_pro_rata_death_and_final_dividends() {
        let (steps, _) = march(&hand_spec(only("cash")), 3_000.0, 720, |_| scale(0.05));
        let m5 = &steps[4];
        let deaths = m5.death_claims / m5.death_benefit;
        near(m5.contract.dividend_at_death / deaths, 253.0 * 5.0 / 12.0);
        let last = steps.last().unwrap();
        assert_eq!(last.policy_month, 720);
        near(last.contract.dividend_at_maturity / last.eom_inforce, 961.0);
        near(last.maturity_benefit / last.eom_inforce, 100_000.0);
    }

    /// A scale set mid-year (i′ 0.06 from month 7) leaves year 1's dividend
    /// alone and is taken up at the next anniversary: year 2 pays
    /// 100,000 × (0.035 × 0.02 + 0.0019 + 0.0004) = 300. The deposit rate
    /// set the same month applies from that month, whatever the anniversary.
    #[test]
    fn hand_a_scale_takes_effect_at_the_next_anniversary() {
        let inputs = |m: u32| {
            let mut x = scale(if m >= 7 { 0.06 } else { 0.05 });
            if m >= 15 {
                x.deposit_rate_annual = 0.05;
            }
            x
        };
        let (steps, _) = march(&hand_spec(only("accumulate")), 3_000.0, 25, inputs);
        per_policy(steps[12].contract.dividend_paid, &steps[12], 253.0);
        per_policy(steps[24].contract.dividend_paid, &steps[24], 300.0);
        let m15 = &steps[14];
        near(
            m15.contract.deposit_interest / m15.contract.deposits_bom,
            (1.05_f64).powf(1.0 / 12.0) - 1.0,
        );
        let m14 = &steps[13];
        near(
            m14.contract.deposit_interest / m14.contract.deposits_bom,
            (1.045_f64).powf(1.0 / 12.0) - 1.0,
        );
    }

    // ── The pin (spec/policy-loans T-101) ────────────────────────────

    fn fold_bits(h: &mut u64, bits: u64) {
        for byte in bits.to_le_bytes() {
            *h ^= byte as u64;
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    const PIN_ISSUE_AGE: u32 = 40;

    fn pin_elections() -> [Election; 6] {
        let split = Election {
            pua: 0.5,
            accumulate: 0.25,
            premium_reduction: 0.25,
            ..Election::default()
        };
        [
            only("cash"),
            only("premium_reduction"),
            only("accumulate"),
            only("pua"),
            only("oyt"),
            split,
        ]
    }

    /// The scale moves part-way, so take-up at a later anniversary is in the
    /// pin; the deposit rate moves with it.
    fn pin_inputs(m: u32) -> ParWlInputs {
        ParWlInputs {
            latest_scale: DividendScale {
                interest_rate: if m < 36 { 0.05 } else { 0.055 },
                expense_per_unit: 0.0003,
            },
            deposit_rate_annual: if m < 36 { 0.045 } else { 0.05 },
        }
    }

    /// (policy month, attained age months, the state) for new business, an
    /// inforce policy whose first month is an anniversary, and one mid-year
    /// on the prior scale with deposits on hand.
    fn pin_starts() -> [(u32, u32, ParWlState); 3] {
        let carried = DividendYear {
            base: DividendComponents {
                interest: 0.002,
                mortality: 0.0005,
                expense: -0.0001,
            },
            pua: DividendComponents {
                interest: 0.001,
                mortality: 0.0002,
                expense: 0.0,
            },
            pua_face: 5_000.0,
        };
        let issue_age = PIN_ISSUE_AGE;
        [
            (1u32, issue_age * 12, ParWlState::default()),
            (
                61,
                (issue_age + 5) * 12,
                ParWlState {
                    year: Some(carried),
                    pua_face: 5_000.0,
                    ..ParWlState::default()
                },
            ),
            (
                65,
                (issue_age + 5) * 12 + 4,
                ParWlState {
                    year: Some(carried),
                    pua_face: 5_000.0,
                    accumulate: Deposit { value: 1_200.0 },
                    premium_reduction: Deposit { value: 800.0 },
                    oyt_amount: 3_000.0,
                    scale: DividendScale {
                        interest_rate: 0.045,
                        expense_per_unit: 0.0002,
                    },
                    ..ParWlState::default()
                },
            ),
        ]
    }

    /// Every field of every month of a grid of par WL policies, marched to
    /// maturity, folded into one hash. Taken on the code before
    /// `spec/policy-loans` added the loan adaptor; that spec and every later
    /// change must leave the constant where it is (REQ-453).
    #[test]
    fn par_wl_march_is_pinned() {
        let mort = table(100);
        let lapse = lapse();
        let elections = pin_elections();
        let inputs = pin_inputs;
        let issue_age = PIN_ISSUE_AGE;
        let starts = pin_starts();

        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut months = 0u32;
        let mut paying_months = 0u32;
        for election in elections {
            let par = spec(issue_age, 100_000.0, 20, election);
            for (policy_month, attained_age_months, contract) in &starts {
                for mode in [1u32, 12] {
                    for with_lapse in [false, true] {
                        let a = if with_lapse {
                            ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse)
                        } else {
                            ProjectionAssumptions::new(&mort, 0.04)
                        };
                        let terms = PremiumTerms {
                            annual: 2_000.0,
                            mode,
                        };
                        let mut state = PolicyMonthState {
                            inforce: 1.0,
                            clock: PolicyClock {
                                policy_month: *policy_month,
                                attained_age_months: *attained_age_months,
                                issue_year: None,
                            },
                            rates: Default::default(),
                            contract: contract.clone(),
                        };
                        loop {
                            let month_inputs = inputs(state.clock.policy_month);
                            let Some(step) =
                                step_month(&par, &mut state, &a, terms, &month_inputs).unwrap()
                            else {
                                break;
                            };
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
                                contract:
                                    ParWlFlows {
                                        dividend_paid,
                                        applied,
                                        paid_components: pc,
                                        paid_components_floored: pf,
                                        pua_face_bought,
                                        oyt_bought,
                                        dividend_at_death,
                                        dividend_at_maturity,
                                        premium_from_deposit,
                                        deposit_interest,
                                        deposits_bom,
                                        deposits_eom,
                                        deposits_released_at_death,
                                        deposits_released_at_lapse,
                                        deposits_released_at_maturity,
                                        pua_face,
                                        pua_cash_value,
                                        oyt_amount,
                                        guaranteed_cash_value,
                                        scale,
                                    },
                            } = step;
                            if dividend_paid > 0.0 {
                                paying_months += 1;
                            }
                            fold_bits(&mut h, policy_month as u64);
                            let c = &state.contract;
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
                                dividend_paid,
                                applied.cash,
                                applied.premium_reduction,
                                applied.accumulate,
                                applied.pua,
                                applied.oyt,
                                pc.interest,
                                pc.mortality,
                                pc.expense,
                                pf.interest,
                                pf.mortality,
                                pf.expense,
                                pua_face_bought,
                                oyt_bought,
                                dividend_at_death,
                                dividend_at_maturity,
                                premium_from_deposit,
                                deposit_interest,
                                deposits_bom,
                                deposits_eom,
                                deposits_released_at_death,
                                deposits_released_at_lapse,
                                deposits_released_at_maturity,
                                pua_face,
                                pua_cash_value,
                                oyt_amount,
                                guaranteed_cash_value,
                                scale.interest_rate,
                                scale.expense_per_unit,
                                state.inforce,
                                c.pua_face,
                                c.accumulate.value,
                                c.premium_reduction.value,
                                c.oyt_amount,
                                c.year.map_or(0.0, |y| y.total(100_000.0)),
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
        }
        println!("par_wl_march_is_pinned: {months} months, {paying_months} paying, hash {h:#018x}");
        // 6 elections × 3 starts × 2 modes × lapse on and off, each to
        // maturity at 120.
        assert_eq!(months, 66_144);
        assert!(paying_months > 0, "the grid must pay dividends");
        // One constant per platform, as `fixed_march_is_pinned`: `powi` and
        // `powf` round their last bit differently in macOS's libm and glibc.
        // macOS's was taken on master `e590c47c`, before the loan adaptor,
        // and held through it. Linux's is CI's on policy-loans PR-1 (#263),
        // after it: the macOS constant not moving is what shows the adaptor
        // moved no bit.
        let pinned = if cfg!(target_os = "macos") {
            0x2215_beee_27e3_ce07
        } else {
            0x4150_034f_df14_f182
        };
        assert_eq!(h, pinned, "got {h:#018x}");
    }

    // ── Loans on par WL (spec/policy-loans T-104) ────────────────────

    /// REQ-701: par WL as `Loaned` with no loan is par WL, bit for bit, to
    /// maturity, over the pin's grid. Par WL sees the year's mortality
    /// (`SEES_MORTALITY`), and its dividend reads it, so this also shows the
    /// adaptor passes the rate through.
    #[test]
    fn par_wl_with_no_loan_is_par_wl() {
        use crate::policy_month::loan::testing::loaned_with_no_loan_is_bare;
        let mort = table(100);
        let lapse = lapse();
        let mut months = 0;
        for election in pin_elections() {
            let par = spec(PIN_ISSUE_AGE, 100_000.0, 20, election);
            for (policy_month, attained_age_months, contract) in pin_starts() {
                for mode in [1u32, 12] {
                    for with_lapse in [false, true] {
                        let a = if with_lapse {
                            ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse)
                        } else {
                            ProjectionAssumptions::new(&mort, 0.04)
                        };
                        months += loaned_with_no_loan_is_bare(
                            &par,
                            PolicyMonthState {
                                inforce: 1.0,
                                clock: PolicyClock {
                                    policy_month,
                                    attained_age_months,
                                    issue_year: None,
                                },
                                rates: Default::default(),
                                contract: contract.clone(),
                            },
                            &a,
                            PremiumTerms {
                                annual: 2_000.0,
                                mode,
                            },
                            pin_inputs,
                        );
                    }
                }
            }
        }
        assert_eq!(months, 66_144);
        const { assert!(<Loaned<'_, ParWlSpec> as ContractFamily>::SEES_MORTALITY) };
    }

    /// D-3 on par WL: the loan reconciles every month, ending months
    /// included, under each election.
    #[test]
    fn a_par_wl_loan_reconciles_every_month() {
        use crate::policy_month::loan::testing::the_loan_reconciles;
        use crate::policy_month::loan::{Loan, LoanTerms, LoanedInputs, LoanedState};
        let mort = table(100);
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let terms = LoanTerms::new(0.07).unwrap();
        let mut ended = 0;
        for election in pin_elections() {
            let par = spec(PIN_ISSUE_AGE, 100_000.0, 20, election);
            let (policy_month, attained_age_months, contract) = pin_starts()[2].clone();
            for utilization in [0.0, 0.5] {
                for opening in [0.0, 3_000.0] {
                    let steps = the_loan_reconciles(
                        &par,
                        &terms,
                        PolicyMonthState {
                            inforce: 1.0,
                            clock: PolicyClock {
                                policy_month,
                                attained_age_months,
                                issue_year: None,
                            },
                            rates: Default::default(),
                            contract: LoanedState {
                                contract: contract.clone(),
                                loan: Loan {
                                    principal: opening,
                                    ..Loan::default()
                                },
                            },
                        },
                        &a,
                        PremiumTerms {
                            annual: 2_000.0,
                            mode: 12,
                        },
                        |m| LoanedInputs {
                            contract: pin_inputs(m),
                            utilization,
                        },
                    );
                    let last = steps.last().unwrap();
                    if last.contract.1.overloaned || last.contract.1.released_at_maturity > 0.0 {
                        ended += 1;
                    }
                }
            }
        }
        assert!(ended > 0);
    }

    // ── Hand years: par WL's loan (spec/policy-loans T-108) ──────────

    fn loaned_start(
        loan: f64,
    ) -> PolicyMonthState<crate::policy_month::loan::LoanedState<ParWlState>> {
        let (policy_month, attained_age_months, contract) = pin_starts()[2].clone();
        PolicyMonthState {
            inforce: 1.0,
            clock: PolicyClock {
                policy_month,
                attained_age_months,
                issue_year: None,
            },
            rates: Default::default(),
            contract: crate::policy_month::loan::LoanedState {
                contract,
                loan: crate::policy_month::loan::Loan {
                    principal: loan,
                    ..Default::default()
                },
            },
        }
    }

    /// O-8: the security is the GCV, the PUA cash value and both deposits.
    /// An advance at the limit in month 65 (the 5th of year 6, 7 months to
    /// the anniversary) is that sum over (1 + j)^7.
    #[test]
    fn hand_the_par_wl_security_includes_the_pua_and_the_deposits() {
        use crate::policy_month::loan::{LoanTerms, LoanedInputs};
        let mort = table(100);
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let terms = LoanTerms::new(0.08).unwrap();
        let par = spec(PIN_ISSUE_AGE, 100_000.0, 20, pin_elections()[5]);
        let mut s = loaned_start(0.0);
        let step = step_month(
            &Loaned {
                family: &par,
                terms: &terms,
            },
            &mut s,
            &a,
            PremiumTerms {
                annual: 2_000.0,
                mode: 12,
            },
            &LoanedInputs {
                contract: pin_inputs(65),
                utilization: 0.99,
            },
        )
        .unwrap()
        .unwrap();
        let (family, loan) = &step.contract;
        let deposits = family.deposits_eom / step.bom_inforce;
        let security = family.guaranteed_cash_value + family.pua_cash_value + deposits;
        assert!(family.pua_cash_value > 0.0 && deposits > 0.0);
        near(
            step.surrender_value,
            family.guaranteed_cash_value + family.pua_cash_value,
        );
        near(
            loan.loan_value,
            security / (1.0 + terms.monthly_rate).powi(7),
        );
        near(loan.advanced / step.eom_inforce, loan.loan_value);
    }

    /// O-10: non-direct recognition. Three years of a loaned policy pay the
    /// dividends, apply them and buy the face that the same policy with no
    /// loan does, bit for bit.
    #[test]
    fn hand_the_dividend_ignores_the_loan() {
        use crate::policy_month::loan::{LoanTerms, LoanedInputs};
        let mort = table(100);
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let terms = LoanTerms::new(0.08).unwrap();
        for election in pin_elections() {
            let par = spec(PIN_ISSUE_AGE, 100_000.0, 20, election);
            let mut with = loaned_start(3_000.0);
            let mut bare = PolicyMonthState {
                inforce: with.inforce,
                clock: with.clock,
                rates: Default::default(),
                contract: with.contract.contract.clone(),
            };
            let premium = PremiumTerms {
                annual: 2_000.0,
                mode: 12,
            };
            let mut paid = 0;
            for _ in 0..36 {
                let pm = bare.clock.policy_month;
                let b = step_month(&par, &mut bare, &a, premium, &pin_inputs(pm))
                    .unwrap()
                    .unwrap();
                let l = step_month(
                    &Loaned {
                        family: &par,
                        terms: &terms,
                    },
                    &mut with,
                    &a,
                    premium,
                    &LoanedInputs {
                        contract: pin_inputs(pm),
                        utilization: 0.5,
                    },
                )
                .unwrap()
                .unwrap();
                assert!(!l.contract.1.overloaned);
                assert!(l.contract.1.balance > 0.0);
                assert_eq!(
                    format!("{:?}", b.contract),
                    format!("{:?}", l.contract.0),
                    "{election:?}, month {pm}"
                );
                if b.contract.dividend_paid > 0.0 {
                    paid += 1;
                }
            }
            assert_eq!(paid, 3, "{election:?}");
        }
    }

    /// An overloan releases the deposits with the survivors, beside the
    /// gross surrender value (D-4).
    #[test]
    fn hand_a_par_wl_overloan_releases_the_deposits() {
        use crate::policy_month::loan::{LoanTerms, LoanedInputs};
        let mort = table(100);
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let terms = LoanTerms::new(0.08).unwrap();
        let par = spec(PIN_ISSUE_AGE, 100_000.0, 20, only("accumulate"));
        // Far above year 6's security, so the first month overloans.
        let mut s = loaned_start(50_000.0);
        let step = step_month(
            &Loaned {
                family: &par,
                terms: &terms,
            },
            &mut s,
            &a,
            PremiumTerms {
                annual: 2_000.0,
                mode: 12,
            },
            &LoanedInputs {
                contract: pin_inputs(65),
                utilization: 0.0,
            },
        )
        .unwrap()
        .unwrap();
        let (family, loan) = &step.contract;
        assert!(loan.overloaned);
        let deposits = family.deposits_eom / step.bom_inforce;
        near(
            loan.family_released_at_overloan,
            step.eom_inforce * deposits,
        );
        near(
            loan.overloan_surrender_benefit,
            step.eom_inforce * step.surrender_value,
        );
        // The loan exceeds the surrender value and the deposits together, so
        // the survivors are paid nothing and the excess is a loss.
        let settled = 50_000.0 * (1.0 + terms.monthly_rate);
        let survivors_short = settled - step.surrender_value - deposits;
        assert!(survivors_short > 0.0);
        assert!(loan.loss >= step.eom_inforce * survivors_short * (1.0 - 1e-12));
        assert_eq!(s.inforce, 0.0);
    }
}
