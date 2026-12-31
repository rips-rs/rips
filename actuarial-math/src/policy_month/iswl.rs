//! Excess-interest ISWL on the driver (`spec/iswl`, phase 2 of ADR-005).
//!
//! A fixed-premium whole-life contract with a UL-like fund on the side. The
//! guaranteed cash value (GCV) is a regular whole-life schedule, read by the
//! same lookup whole life uses. The fund rolls each month ([`Fund::roll`]),
//! and only shows through the surrender value, `max(GCV, fund)`, and the
//! maturity benefit, `max(face, fund)`. Death pays the face. The contract
//! stays in force on the GCV and the fixed premium whatever the fund does.
//!
//! Amounts are per policy in force, as the driver's are for whole life.

use crate::error::{ActuarialError, ActuarialResult};
use crate::mortality::UnderwritingAdjustments;

use super::conventions::monthly_rate;
use super::fund::{Fund, FundMonth, FundMonthInputs, FundTerms, FundTermsRef, LoanedPool};
use super::schedule::{LIMITING_AGE, cash_value};
use super::{ContractFamily, ContractMonth, Decrements, Ending, PolicyClock, PremiumDue};

/// One ISWL policy's contract terms.
#[derive(Debug, Clone, PartialEq)]
pub struct IswlSpec {
    pub product_id: String,
    pub issue_age: u32,
    pub issue_year: Option<u32>,
    pub face_amount: f64,
    pub premium_years: u32,
    /// The GCV per unit of face by policy year, as whole life's
    /// `cash_value_factors`. Required: the GCV is the contract.
    pub cash_value_factors: Vec<f64>,
    pub fund: FundTerms,
}

/// Borrowed, zero-allocation view of [`IswlSpec`] for hot-path ALM stepping
/// without cloning `product_id`, `cash_value_factors`, or COI rates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IswlSpecRef<'a> {
    pub product_id: &'a str,
    pub issue_age: u32,
    pub issue_year: Option<u32>,
    pub face_amount: f64,
    pub premium_years: u32,
    pub cash_value_factors: &'a [f64],
    pub fund: FundTermsRef<'a>,
}

impl IswlSpec {
    #[inline]
    pub fn as_ref(&self) -> IswlSpecRef<'_> {
        IswlSpecRef {
            product_id: &self.product_id,
            issue_age: self.issue_age,
            issue_year: self.issue_year,
            face_amount: self.face_amount,
            premium_years: self.premium_years,
            cash_value_factors: &self.cash_value_factors,
            fund: self.fund.as_ref(),
        }
    }
}

/// How a product states its COI rates per 1,000 (DQ-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoiRateBasis {
    Monthly,
    /// Annual rates, converted by `1 − (1 − q)^(1/12)`.
    Annual,
}

/// Whether the policy's underwriting rates the COI (O-5, R-4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoiRating {
    /// The net-premium design: the substandard extra is in the premium.
    Unrated,
    /// The UL-like design: the substandard multiple and flat extras apply.
    Rated,
}

/// The policy's monthly COI rates per 1,000, by policy year from 1 to the
/// limiting age, rated and converted once (D-5).
///
/// `rates_per_1000[t]` is the product's rate in policy year `t + 1` for the
/// policy's issue age. Rating comes first, on the stated rate: the multiple
/// (tapered by attained age where the policy says so), then a flat extra per
/// 1,000 in its years — monthly when the rates are monthly, as stated when they
/// are annual. Then annual rates convert. A missing year is an error naming the
/// issue age and the policy year (REQ-210); there is no fallback to mortality.
pub fn monthly_coi_rates(
    product_id: &str,
    issue_age: u32,
    rates_per_1000: &[f64],
    basis: CoiRateBasis,
    rating: CoiRating,
    underwriting: Option<&UnderwritingAdjustments>,
) -> ActuarialResult<Vec<f64>> {
    let years = LIMITING_AGE.saturating_sub(issue_age);
    (1..=years)
        .map(|year| {
            let stated = *rates_per_1000.get((year - 1) as usize).ok_or_else(|| {
                ActuarialError::Validation(format!(
                    "{product_id}: no COI rate for issue age {issue_age} policy year {year}"
                ))
            })?;
            let rated = match (rating, underwriting) {
                (CoiRating::Rated, Some(uw)) => {
                    let attained_age = issue_age + year - 1;
                    let multiple = uw.tapering.as_ref().map_or(uw.substandard_multiple, |t| {
                        t.effective_multiple(uw.substandard_multiple, attained_age)
                    });
                    let flat_annual: f64 = uw
                        .flat_extras
                        .iter()
                        .filter(|fe| fe.applies_in_year(year))
                        .map(|fe| fe.amount_per_thousand)
                        .sum();
                    let flat = match basis {
                        CoiRateBasis::Monthly => flat_annual / 12.0,
                        CoiRateBasis::Annual => flat_annual,
                    };
                    stated * multiple + flat
                }
                _ => stated,
            };
            Ok(match basis {
                CoiRateBasis::Monthly => rated,
                CoiRateBasis::Annual => monthly_rate((rated / 1000.0).min(1.0)) * 1000.0,
            })
        })
        .collect()
}

/// The ISWL month per policy in force, before decrements.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct IswlMonth {
    pub fund: FundMonth,
    pub guaranteed_cash_value: f64,
}

/// The ISWL month as expected flows: the fund's month times the start-of-month
/// in-force, and the fund the decrements release.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct IswlFlows {
    pub fund: FundMonth,
    /// The GCV per policy, not scaled: a rate, as the death benefit is.
    pub guaranteed_cash_value: f64,
    pub fund_released_at_death: f64,
    pub fund_released_at_lapse: f64,
}

impl IswlSpecRef<'_> {
    /// The ISWL month, with the loaned part of the fund if the policy has a
    /// loan (`spec/policy-loans` D-5). `None` is the month as it was before
    /// loans existed.
    #[inline]
    fn month_with(
        &self,
        clock: &PolicyClock,
        fund: &mut Fund,
        current_rate_monthly: f64,
        base_annual_lapse: f64,
        premium: &PremiumDue,
        loaned: Option<LoanedPool>,
    ) -> ActuarialResult<Option<ContractMonth<IswlMonth>>> {
        let year = clock.policy_year();
        let gcv = cash_value(self.face_amount, Some(self.cash_value_factors), year);
        let premium_payable = year <= self.premium_years;
        let month = fund.roll_with_ref(
            &self.fund,
            &FundMonthInputs {
                policy_month: clock.policy_month,
                policy_year: year,
                premium_due: if premium_payable { premium.due } else { 0.0 },
                premium_mode: premium.terms.mode,
                paid_up: !premium_payable,
                guaranteed_cash_value: gcv,
                current_rate_monthly,
            },
            loaned,
        );
        // Whole life's maturity rule (DEC-5), paying max(face, fund) (O-6).
        let matures = clock.attained_age_months + 1 >= LIMITING_AGE * 12;
        Ok(Some(ContractMonth {
            premium_payable,
            death_benefit: self.face_amount,
            surrender_value: gcv.max(month.eom),
            annual_lapse: base_annual_lapse,
            ending: matures.then_some(Ending::Matures {
                benefit: self.face_amount.max(month.eom),
            }),
            unit: IswlMonth {
                fund: month,
                guaranteed_cash_value: gcv,
            },
        }))
    }
}

/// ISWL's loan is secured by `max(GCV, fund)`, its surrender value. A
/// surrender releases the fund, and the loaned part of the fund earns the
/// loaned rate (`spec/policy-loans` D-4, D-5).
impl super::loan::Collateral for IswlSpecRef<'_> {
    fn released(&self, unit: &IswlMonth) -> f64 {
        unit.fund.eom
    }

    fn secured_month(
        &self,
        clock: &PolicyClock,
        fund: &mut Fund,
        current_rate_monthly: &f64,
        base_annual_lapse: f64,
        premium: &PremiumDue,
        _annual_mortality: Option<f64>,
        loan_bom: f64,
        terms: &super::loan::LoanTerms,
    ) -> ActuarialResult<Option<ContractMonth<IswlMonth>>> {
        let loaned = match terms.loaned_fund_monthly_rate {
            Some(monthly_rate) if loan_bom > 0.0 => Some(LoanedPool {
                balance: loan_bom,
                monthly_rate,
            }),
            _ => None,
        };
        self.month_with(
            clock,
            fund,
            *current_rate_monthly,
            base_annual_lapse,
            premium,
            loaned,
        )
    }
}

impl ContractFamily for IswlSpecRef<'_> {
    type State = Fund;
    /// The month's current credited rate, monthly (D-3, REQ-211).
    type Inputs = f64;
    type Unit = IswlMonth;
    type Flows = IswlFlows;

    fn product_id(&self) -> &str {
        self.product_id
    }

    fn issue_age(&self) -> u32 {
        self.issue_age
    }

    fn validate(&self) -> ActuarialResult<()> {
        let fail = |what: &str| {
            Err(ActuarialError::Validation(format!(
                "{}: {what}",
                self.product_id
            )))
        };
        if self.face_amount.is_nan() || self.face_amount <= 0.0 {
            return fail("face amount must be positive");
        }
        if self.premium_years == 0 {
            return fail("premium years must be at least 1");
        }
        if self.cash_value_factors.is_empty() {
            return fail("ISWL needs a guaranteed cash value schedule");
        }
        if self.issue_age >= LIMITING_AGE {
            return fail("issue age is at or past the limiting age");
        }
        Ok(())
    }

    fn contract_month(
        &self,
        clock: &PolicyClock,
        fund: &mut Fund,
        current_rate_monthly: &f64,
        base_annual_lapse: f64,
        premium: &PremiumDue,
        _annual_mortality: Option<f64>,
    ) -> ActuarialResult<Option<ContractMonth<IswlMonth>>> {
        self.month_with(
            clock,
            fund,
            *current_rate_monthly,
            base_annual_lapse,
            premium,
            None,
        )
    }

    fn flows(&self, unit: &IswlMonth, d: &Decrements) -> IswlFlows {
        let f = &unit.fund;
        IswlFlows {
            fund: FundMonth {
                bom: f.bom * d.bom,
                premium: f.premium * d.bom,
                premium_from_fund: f.premium_from_fund * d.bom,
                loads: f.loads * d.bom,
                coi: f.coi * d.bom,
                load_excess: f.load_excess * d.bom,
                coi_excess: f.coi_excess * d.bom,
                charges_collected: f.charges_collected * d.bom,
                interest: f.interest * d.bom,
                eom: f.eom * d.bom,
            },
            guaranteed_cash_value: unit.guaranteed_cash_value,
            fund_released_at_death: d.deaths * f.eom,
            fund_released_at_lapse: d.lapses * f.eom,
        }
    }
}

impl super::loan::Collateral for IswlSpec {
    fn released(&self, unit: &IswlMonth) -> f64 {
        self.as_ref().released(unit)
    }

    fn secured_month(
        &self,
        clock: &PolicyClock,
        fund: &mut Fund,
        current_rate_monthly: &f64,
        base_annual_lapse: f64,
        premium: &PremiumDue,
        annual_mortality: Option<f64>,
        loan_bom: f64,
        terms: &super::loan::LoanTerms,
    ) -> ActuarialResult<Option<ContractMonth<IswlMonth>>> {
        self.as_ref().secured_month(
            clock,
            fund,
            current_rate_monthly,
            base_annual_lapse,
            premium,
            annual_mortality,
            loan_bom,
            terms,
        )
    }
}

impl ContractFamily for IswlSpec {
    type State = Fund;
    type Inputs = f64;
    type Unit = IswlMonth;
    type Flows = IswlFlows;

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
        fund: &mut Fund,
        current_rate_monthly: &f64,
        base_annual_lapse: f64,
        premium: &PremiumDue,
        annual_mortality: Option<f64>,
    ) -> ActuarialResult<Option<ContractMonth<IswlMonth>>> {
        self.as_ref().contract_month(
            clock,
            fund,
            current_rate_monthly,
            base_annual_lapse,
            premium,
            annual_mortality,
        )
    }

    fn flows(&self, unit: &IswlMonth, d: &Decrements) -> IswlFlows {
        self.as_ref().flows(unit, d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
    use crate::fixed::{FixedProductSpec, ProjectionAssumptions, WholeLifeProduct};
    use crate::mortality::{
        FlatExtra, MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };
    use crate::policy_month::fund::{CoiMode, Loads};
    use crate::policy_month::{MonthStep, PolicyMonthState, PremiumTerms, step_month};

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

    /// The WL identity (REQ-501, D-10): loads of the whole premium (a net
    /// premium of zero) and no election keep the fund at or below zero, so
    /// it never earns interest and never reaches the GCV or the face. Every
    /// driver field then equals whole life's, bit for bit, to maturity.
    #[test]
    fn iswl_whose_fund_stays_below_the_gcv_is_whole_life() {
        let mort = wide_mortality();
        let lapse = lapse();
        let mut months = 0;
        for (issue_age, face, annual, premium_years) in
            [(25, 250_000.0, 3_000.0, 20), (100, 10_000.0, 2_500.0, 100)]
        {
            let wl = FixedProductSpec::WholeLife(
                WholeLifeProduct::new("WL", issue_age, face, annual, premium_years)
                    .with_cash_values(cash_values()),
            );
            let iswl = IswlSpec {
                product_id: "ISWL".into(),
                issue_age,
                issue_year: None,
                face_amount: face,
                premium_years,
                cash_value_factors: cash_values(),
                fund: FundTerms {
                    face_amount: face,
                    units: face / 1000.0,
                    guaranteed_rate_monthly: 0.003,
                    coi_rates_monthly_per_1000: vec![0.08; 120],
                    coi_mode: CoiMode::Monthly,
                    loads: Loads::NetPremium {
                        net_premium_annual: 0.0,
                    },
                    offset_elected: false,
                },
            };
            for mode in [1u32, 2, 4, 12] {
                for with_lapse in [false, true] {
                    let a = if with_lapse {
                        ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse)
                    } else {
                        ProjectionAssumptions::new(&mort, 0.04)
                    };
                    let terms = PremiumTerms { annual, mode };
                    let mut s_wl = PolicyMonthState::<()>::at_issue(issue_age);
                    let mut s_is = PolicyMonthState::<Fund>::at_issue(issue_age);
                    loop {
                        let w = step_month(&wl, &mut s_wl, &a, terms, &()).unwrap();
                        let i = step_month(&iswl, &mut s_is, &a, terms, &0.01).unwrap();
                        let (Some(w), Some(i)) = (w, i) else {
                            assert_eq!(s_wl.inforce.to_bits(), s_is.inforce.to_bits());
                            break;
                        };
                        assert!(
                            i.contract.fund.eom <= 0.0,
                            "the fund stays at or below zero"
                        );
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
                        assert_eq!(policy_month, i.policy_month);
                        for (name, a, b) in [
                            ("bom_inforce", bom_inforce, i.bom_inforce),
                            ("premium", premium, i.premium),
                            ("death_benefit", death_benefit, i.death_benefit),
                            ("death_claims", death_claims, i.death_claims),
                            ("surrender_value", surrender_value, i.surrender_value),
                            (
                                "surrender_benefits",
                                surrender_benefits,
                                i.surrender_benefits,
                            ),
                            ("maturity_benefit", maturity_benefit, i.maturity_benefit),
                            ("eom_inforce", eom_inforce, i.eom_inforce),
                            ("mortality_rate", mortality_rate, i.mortality_rate),
                            ("lapse_rate", lapse_rate, i.lapse_rate),
                        ] {
                            assert_eq!(
                                a.to_bits(),
                                b.to_bits(),
                                "{name}, issue age {issue_age}, mode {mode}, month {policy_month}"
                            );
                        }
                        months += 1;
                    }
                }
            }
        }
        // WL from 25 × 1,140 + from 100 × 240, four modes, lapse or not.
        assert_eq!(months, 11_040);
    }

    #[test]
    fn a_missing_coi_rate_fails_naming_the_issue_age_and_year() {
        let err = monthly_coi_rates(
            "ISWL_X",
            40,
            &[1.0; 30],
            CoiRateBasis::Annual,
            CoiRating::Unrated,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("ISWL_X")
                && err.contains("issue age 40")
                && err.contains("policy year 31"),
            "{err}"
        );
    }

    #[test]
    fn rating_applies_only_to_the_rated_design_and_before_conversion() {
        let uw = UnderwritingAdjustments::new(1.5, vec![FlatExtra::new(2.4, 5)]);
        let rates = vec![1.2; 80];
        let unrated = monthly_coi_rates(
            "P",
            40,
            &rates,
            CoiRateBasis::Annual,
            CoiRating::Unrated,
            Some(&uw),
        )
        .unwrap();
        assert_eq!(unrated[0], monthly_rate(0.0012) * 1000.0);

        let rated = monthly_coi_rates(
            "P",
            40,
            &rates,
            CoiRateBasis::Annual,
            CoiRating::Rated,
            Some(&uw),
        )
        .unwrap();
        assert_eq!(rated[4], monthly_rate((1.2 * 1.5 + 2.4) / 1000.0) * 1000.0);
        assert_eq!(
            rated[5],
            monthly_rate(1.2 * 1.5 / 1000.0) * 1000.0,
            "flat extra ends"
        );

        let monthly = monthly_coi_rates(
            "P",
            40,
            &rates,
            CoiRateBasis::Monthly,
            CoiRating::Rated,
            Some(&uw),
        )
        .unwrap();
        assert_eq!(monthly[0], 1.2 * 1.5 + 2.4 / 12.0);
    }

    // ── Hand-worked years (REQ-502, T-106) ───────────────────────────
    //
    // The expected figures come from an independent statement of the spec's
    // rules — a short Python script written from spec/iswl, not from this
    // code — run on 2026-11-02. Face 100,000; current rate 4.5% a year and
    // guaranteed 3%, both as (1 + i)^(1/12) − 1; COI 1.50 per 1,000 a year in
    // the year, converted by 1 − (1 − q)^(1/12) (0.125086… a month), and for
    // the rated policy 1.5 × 1.50 + a 2.40 flat extra (0.388328… a month).

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-12 * a.abs().max(b.abs()).max(1.0)
    }

    struct Year {
        eom: f64,
        loads: f64,
        coi: f64,
        interest: f64,
        coi_excess: f64,
        from_fund: f64,
    }

    #[allow(clippy::too_many_arguments)]
    fn roll_year(
        start: f64,
        annual: f64,
        mode: u32,
        coi_m: f64,
        loads: Loads,
        coi_mode: CoiMode,
        elected: bool,
        gcv: f64,
        first_month: u32,
    ) -> Year {
        let terms = FundTerms {
            face_amount: 100_000.0,
            units: 100.0,
            guaranteed_rate_monthly: 1.03_f64.powf(1.0 / 12.0) - 1.0,
            coi_rates_monthly_per_1000: vec![coi_m; 20],
            coi_mode,
            loads,
            offset_elected: elected,
        };
        let mut fund = Fund { value: start };
        let mut y = Year {
            eom: 0.0,
            loads: 0.0,
            coi: 0.0,
            interest: 0.0,
            coi_excess: 0.0,
            from_fund: 0.0,
        };
        for pm in first_month..first_month + 12 {
            let r = fund.roll(
                &terms,
                &FundMonthInputs {
                    policy_month: pm,
                    policy_year: (pm - 1) / 12 + 1,
                    premium_due: crate::policy_month::conventions::modal_premium_due(
                        annual, mode, pm,
                    ),
                    premium_mode: mode,
                    paid_up: false,
                    guaranteed_cash_value: gcv,
                    current_rate_monthly: 1.045_f64.powf(1.0 / 12.0) - 1.0,
                },
            );
            y.loads += r.loads;
            y.coi += r.coi;
            y.interest += r.interest;
            y.coi_excess += r.coi_excess;
            y.from_fund += r.premium_from_fund;
            assert_eq!(r.load_excess, 0.0, "loads are always covered");
        }
        y.eom = fund.value;
        y
    }

    fn unrated() -> f64 {
        monthly_coi_rates(
            "P",
            40,
            &[1.5; 80],
            CoiRateBasis::Annual,
            CoiRating::Unrated,
            None,
        )
        .unwrap()[0]
    }

    fn assert_year(
        y: &Year,
        eom: f64,
        loads: f64,
        coi: f64,
        interest: f64,
        coi_excess: f64,
        from_fund: f64,
    ) {
        for (name, got, want) in [
            ("eom", y.eom, eom),
            ("loads", y.loads, loads),
            ("coi", y.coi, coi),
            ("interest", y.interest, interest),
            ("coi_excess", y.coi_excess, coi_excess),
            ("from_fund", y.from_fund, from_fund),
        ] {
            assert!(close(got, want), "{name}: {got} vs {want}");
        }
    }

    const NET: Loads = Loads::NetPremium {
        net_premium_annual: 1_800.0,
    };

    #[test]
    fn hand_year_net_premium_design_monthly_coi() {
        assert!(close(unrated(), 0.12508601994698498));
        let y = roll_year(
            0.0,
            2_400.0,
            1,
            unrated(),
            NET,
            CoiMode::Monthly,
            false,
            0.0,
            1,
        );
        assert_year(
            &y,
            1729.981346178112,
            600.0,
            147.44914097753318,
            77.43048715564505,
            0.0,
            0.0,
        );
    }

    #[test]
    fn hand_year_ul_like_design_rated_monthly_coi() {
        let uw = UnderwritingAdjustments::new(1.5, vec![FlatExtra::new(2.4, 5)]);
        let rated = monthly_coi_rates(
            "P",
            40,
            &[1.5; 80],
            CoiRateBasis::Annual,
            CoiRating::Rated,
            Some(&uw),
        )
        .unwrap()[0];
        assert!(close(rated, 0.38832832121482586));
        let loads = Loads::UlLike {
            percent_of_premium: 0.05,
            per_unit_annual: 1.2,
            flat_fee_annual: 60.0,
        };
        let y = roll_year(
            0.0,
            2_400.0,
            12,
            rated,
            loads,
            CoiMode::Monthly,
            false,
            0.0,
            1,
        );
        assert_year(
            &y,
            1678.0116192886414,
            300.0,
            461.6260857486603,
            39.63770503730176,
            0.0,
            0.0,
        );
    }

    #[test]
    fn hand_year_quarterly_modal_coi() {
        let y = roll_year(
            0.0,
            2_400.0,
            4,
            unrated(),
            NET,
            CoiMode::Modal,
            false,
            0.0,
            1,
        );
        assert_year(
            &y,
            1697.703245439528,
            600.0,
            148.48120580433414,
            46.184451243861936,
            0.0,
            0.0,
        );
    }

    #[test]
    fn hand_year_premium_offset_once_the_fund_reaches_the_gcv() {
        // Year 11, fund 9,600 against a GCV of 10,000: the policyholder pays
        // until the fund reaches the GCV, then the fund pays — eight months.
        let y = roll_year(
            9_600.0,
            2_400.0,
            12,
            unrated(),
            NET,
            CoiMode::Monthly,
            true,
            10_000.0,
            121,
        );
        assert_year(
            &y,
            10106.05110748553,
            600.0,
            135.07106877658788,
            441.12217626211316,
            0.0,
            1_600.0,
        );
    }

    #[test]
    fn hand_year_negative_fund_with_the_cap_binding() {
        // A fund of −20,000 and a 10-a-month premium: no interest, the COI on
        // 120,000, and charge income capped at the premium each month.
        let loads = Loads::UlLike {
            percent_of_premium: 0.05,
            per_unit_annual: 0.0,
            flat_fee_annual: 0.0,
        };
        let y = roll_year(
            -20_000.0,
            120.0,
            12,
            unrated(),
            loads,
            CoiMode::Monthly,
            false,
            0.0,
            121,
        );
        assert_year(
            &y,
            -20066.155109519674,
            6.0,
            180.15510951967278,
            0.0,
            66.1551095196728,
            0.0,
        );
        assert!(
            close(y.loads + y.coi - y.coi_excess, 120.0),
            "income is the premium"
        );
    }

    #[test]
    fn maturity_pays_the_fund_when_it_exceeds_the_face() {
        let mort = wide_mortality();
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let face = 10_000.0;
        let spec = IswlSpec {
            product_id: "ISWL".into(),
            issue_age: 100,
            issue_year: None,
            face_amount: face,
            premium_years: 1,
            cash_value_factors: cash_values(),
            fund: FundTerms {
                face_amount: face,
                units: 10.0,
                guaranteed_rate_monthly: 0.0,
                coi_rates_monthly_per_1000: vec![0.0; 20],
                coi_mode: CoiMode::Monthly,
                loads: Loads::NetPremium {
                    net_premium_annual: 0.0,
                },
                offset_elected: false,
            },
        };
        let mut state = PolicyMonthState::<Fund>::at_issue(100);
        state.contract.value = 12_000.0;
        let terms = PremiumTerms {
            annual: 0.0,
            mode: 1,
        };
        let mut last = None;
        while let Some(step) = step_month(&spec, &mut state, &a, terms, &0.0).unwrap() {
            last = Some(step);
        }
        let last = last.unwrap();
        // No COI, no interest: the fund is still 12,000, above the face.
        assert_eq!(last.contract.fund.eom, 12_000.0 * last.bom_inforce);
        assert!(close(last.maturity_benefit, last.eom_inforce * 12_000.0));
        assert_eq!(last.surrender_value, 12_000.0, "max(GCV, fund)");
    }

    /// A single-premium ISWL with annual modal COI: twelve months of COI with
    /// the premium, none for the rest of year 1, then monthly once paid up.
    #[test]
    fn single_premium_modal_coi_goes_monthly_after_the_premium() {
        let mort = wide_mortality();
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let face = 10_000.0;
        let spec = IswlSpec {
            product_id: "ISWL_SP".into(),
            issue_age: 40,
            issue_year: None,
            face_amount: face,
            premium_years: 1,
            cash_value_factors: cash_values(),
            fund: FundTerms {
                face_amount: face,
                units: 10.0,
                guaranteed_rate_monthly: 0.0,
                coi_rates_monthly_per_1000: vec![0.1; 80],
                coi_mode: CoiMode::Modal,
                loads: Loads::NetPremium {
                    net_premium_annual: 5_000.0,
                },
                offset_elected: false,
            },
        };
        let mut state = PolicyMonthState::<Fund>::at_issue(40);
        let terms = PremiumTerms {
            annual: 5_000.0,
            mode: 1,
        };
        let mut charged = Vec::new();
        for pm in 1..=15 {
            let fund_bom = state.contract.value;
            let step = step_month(&spec, &mut state, &a, terms, &0.0)
                .unwrap()
                .unwrap();
            let f = step.contract.fund;
            if f.coi > 0.0 {
                let per_policy = f.coi / step.bom_inforce;
                let months = if pm == 1 { 12.0 } else { 1.0 };
                let after_premium = fund_bom + (f.premium - f.loads) / step.bom_inforce;
                let want = 0.1 * months * (face - after_premium) / 1000.0;
                assert!(close(per_policy, want), "month {pm}");
                charged.push(pm);
            }
        }
        assert_eq!(charged, vec![1, 13, 14, 15]);
    }

    // ── The pin (spec/par-wl T-101) ──────────────────────────────────

    fn fold_bits(h: &mut u64, bits: u64) {
        for byte in bits.to_le_bytes() {
            *h ^= byte as u64;
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    /// Every field of every month of a grid of ISWL policies, marched to
    /// maturity, folded into one hash. Taken on the code before
    /// `spec/par-wl` D-2 changed the driver's family interface; D-2 and every
    /// later change must leave the constant where it is (REQ-452).
    #[test]
    fn iswl_march_is_pinned() {
        let mort = wide_mortality();
        let lapse = lapse();
        // (issue age, face, annual premium, premium years, COI per 1,000
        // monthly in year 1, its yearly growth). The age-70 policy's COI
        // outruns its fund, so the cap binds (REQ-106).
        let policies = [
            (25u32, 250_000.0, 3_000.0, 20u32, 0.08, 0.004),
            (70, 50_000.0, 2_400.0, 50, 0.9, 0.08),
        ];
        let designs = [
            Loads::NetPremium {
                net_premium_annual: 2_000.0,
            },
            Loads::UlLike {
                percent_of_premium: 0.05,
                per_unit_annual: 1.5,
                flat_fee_annual: 60.0,
            },
        ];

        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut months = 0u32;
        let mut capped_months = 0u32;
        for (issue_age, face, annual, premium_years, coi_1, coi_growth) in policies {
            let years = (LIMITING_AGE - issue_age) as usize;
            let coi: Vec<f64> = (0..years).map(|y| coi_1 + coi_growth * y as f64).collect();
            for loads in designs {
                for coi_mode in [CoiMode::Monthly, CoiMode::Modal] {
                    for offset_elected in [false, true] {
                        let spec = IswlSpec {
                            product_id: "ISWL_PIN".into(),
                            issue_age,
                            issue_year: None,
                            face_amount: face,
                            premium_years,
                            cash_value_factors: cash_values(),
                            fund: FundTerms {
                                face_amount: face,
                                units: face / 1000.0,
                                guaranteed_rate_monthly: 0.002,
                                coi_rates_monthly_per_1000: coi.clone(),
                                coi_mode,
                                loads,
                                offset_elected,
                            },
                        };
                        for mode in [1u32, 4, 12] {
                            for with_lapse in [false, true] {
                                let a = if with_lapse {
                                    ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse)
                                } else {
                                    ProjectionAssumptions::new(&mort, 0.04)
                                };
                                let terms = PremiumTerms { annual, mode };
                                let mut state = PolicyMonthState::<Fund>::at_issue(issue_age);
                                while let Some(step) =
                                    step_month(&spec, &mut state, &a, terms, &0.004).unwrap()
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
                                        contract:
                                            IswlFlows {
                                                fund: f,
                                                guaranteed_cash_value,
                                                fund_released_at_death,
                                                fund_released_at_lapse,
                                            },
                                    } = step;
                                    if f.coi_excess > 0.0 {
                                        capped_months += 1;
                                    }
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
                                        f.bom,
                                        f.premium,
                                        f.premium_from_fund,
                                        f.loads,
                                        f.coi,
                                        f.load_excess,
                                        f.coi_excess,
                                        f.charges_collected,
                                        f.interest,
                                        f.eom,
                                        guaranteed_cash_value,
                                        fund_released_at_death,
                                        fund_released_at_lapse,
                                        state.inforce,
                                        state.contract.value,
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
            }
        }
        println!("iswl_march_is_pinned: {months} months, {capped_months} capped, hash {h:#018x}");
        // 2 policies × 2 load designs × 2 COI modes × offset on and off ×
        // 3 modes × lapse on and off, every one to maturity at 120.
        assert_eq!(months, 83_520);
        assert!(capped_months > 0, "the grid must reach the cap");
        // One constant per platform, as `fixed_march_is_pinned`: `powi` and
        // `powf` round their last bit differently in macOS's libm and glibc.
        // macOS's was taken on master `8571df7f`, before D-2, and held
        // through it. Linux's is CI's on PR-1 (#256), after D-2: the macOS
        // constant not moving is what shows D-2 moved no bit.
        let pinned = if cfg!(target_os = "macos") {
            0x9859_fc50_6333_c25f
        } else {
            0x2144_5b6c_103e_9fb5
        };
        assert_eq!(h, pinned, "got {h:#018x}");
    }

    // ── Loans on ISWL (spec/policy-loans T-104) ──────────────────────

    #[allow(clippy::too_many_arguments)]
    fn pin_spec(
        issue_age: u32,
        face: f64,
        premium_years: u32,
        coi_1: f64,
        coi_growth: f64,
        loads: Loads,
        coi_mode: CoiMode,
        offset_elected: bool,
    ) -> IswlSpec {
        let years = (LIMITING_AGE - issue_age) as usize;
        IswlSpec {
            product_id: "ISWL_LOAN".into(),
            issue_age,
            issue_year: None,
            face_amount: face,
            premium_years,
            cash_value_factors: cash_values(),
            fund: FundTerms {
                face_amount: face,
                units: face / 1000.0,
                guaranteed_rate_monthly: 0.002,
                coi_rates_monthly_per_1000: (0..years)
                    .map(|y| coi_1 + coi_growth * y as f64)
                    .collect(),
                coi_mode,
                loads,
                offset_elected,
            },
        }
    }

    const PIN_POLICIES: [(u32, f64, f64, u32, f64, f64); 2] = [
        (25, 250_000.0, 3_000.0, 20, 0.08, 0.004),
        (70, 50_000.0, 2_400.0, 50, 0.9, 0.08),
    ];
    const PIN_DESIGNS: [Loads; 2] = [
        Loads::NetPremium {
            net_premium_annual: 2_000.0,
        },
        Loads::UlLike {
            percent_of_premium: 0.05,
            per_unit_annual: 1.5,
            flat_fee_annual: 60.0,
        },
    ];

    /// REQ-701: ISWL as `Loaned` with no loan is ISWL, bit for bit, to
    /// maturity, over the pin's grid.
    #[test]
    fn iswl_with_no_loan_is_iswl() {
        use crate::policy_month::loan::testing::loaned_with_no_loan_is_bare;
        let mort = wide_mortality();
        let lapse = lapse();
        let mut months = 0;
        for (issue_age, face, annual, premium_years, coi_1, coi_growth) in PIN_POLICIES {
            for loads in PIN_DESIGNS {
                for coi_mode in [CoiMode::Monthly, CoiMode::Modal] {
                    for offset_elected in [false, true] {
                        let spec = pin_spec(
                            issue_age,
                            face,
                            premium_years,
                            coi_1,
                            coi_growth,
                            loads,
                            coi_mode,
                            offset_elected,
                        );
                        for mode in [1u32, 4, 12] {
                            for with_lapse in [false, true] {
                                let a = if with_lapse {
                                    ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse)
                                } else {
                                    ProjectionAssumptions::new(&mort, 0.04)
                                };
                                months += loaned_with_no_loan_is_bare(
                                    &spec,
                                    PolicyMonthState::<Fund>::at_issue(issue_age),
                                    &a,
                                    PremiumTerms { annual, mode },
                                    |_| 0.004,
                                );
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(months, 83_520);
    }

    /// D-3 on ISWL: the loan reconciles every month, ending months included,
    /// with a loan below the fund and one the GCV secures above it.
    #[test]
    fn an_iswl_loan_reconciles_every_month() {
        use crate::policy_month::loan::testing::the_loan_reconciles;
        use crate::policy_month::loan::{Loan, LoanTerms, LoanedInputs, LoanedState};
        let mort = wide_mortality();
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let terms = LoanTerms::new(0.08)
            .unwrap()
            .with_loaned_fund_spread(0.02, 0.024)
            .unwrap();
        let (mut ended, mut months) = (0, 0);
        for (issue_age, face, annual, premium_years, coi_1, coi_growth) in PIN_POLICIES {
            for loads in PIN_DESIGNS {
                let spec = pin_spec(
                    issue_age,
                    face,
                    premium_years,
                    coi_1,
                    coi_growth,
                    loads,
                    CoiMode::Monthly,
                    false,
                );
                for utilization in [0.0, 0.4] {
                    for opening in [0.0, 2_000.0, 20_000.0] {
                        let start = PolicyMonthState {
                            inforce: 0.9,
                            clock: PolicyClock {
                                policy_month: 61,
                                attained_age_months: (issue_age + 5) * 12,
                                issue_year: None,
                            },
                            rates: Default::default(),
                            contract: LoanedState {
                                contract: Fund { value: 8_000.0 },
                                loan: Loan {
                                    principal: opening,
                                    ..Loan::default()
                                },
                            },
                        };
                        let steps = the_loan_reconciles(
                            &spec,
                            &terms,
                            start,
                            &a,
                            PremiumTerms { annual, mode: 12 },
                            |_| LoanedInputs {
                                contract: 0.004,
                                utilization,
                            },
                        );
                        months += steps.len();
                        let last = steps.last().unwrap();
                        if last.contract.1.overloaned || last.contract.1.released_at_maturity > 0.0
                        {
                            ended += 1;
                        }
                    }
                }
            }
        }
        assert!(months > 0 && ended > 0);
    }

    /// T-107, O-9, Q-5: a year of two-pool crediting, paid up with no COI so
    /// only the crediting moves the fund. 20,000 of fund at month 61, the
    /// current rate 0.004 a month, the loaned part at 8% − 2% = 6% a year
    /// (0.004867550565343048 a month). Hand figures from the requirements in
    /// a script that is not committed:
    /// - a 5,000 loan below the fund: the fund ends the year at
    ///   21,036.524994988136 and the loan at 5,400 (8%, compounding);
    /// - a 30,000 loan above the fund, secured by a 40,000 GCV: the whole
    ///   fund earns 6%, ending at 21,200.
    #[test]
    fn hand_year_two_pool_crediting() {
        use crate::policy_month::loan::{Loan, LoanTerms, Loaned, LoanedInputs, LoanedState};
        let mort = wide_mortality();
        let a = ProjectionAssumptions::new(&mort, 0.04);
        let terms = LoanTerms::new(0.08)
            .unwrap()
            .with_loaned_fund_spread(0.02, 0.024)
            .unwrap();
        for (gcv_factor, loan, fund_after, sv_is_fund) in [
            (0.1, 5_000.0, 21_036.524_994_988_136, true),
            (0.4, 30_000.0, 21_200.000_000_000_007, false),
        ] {
            let spec = IswlSpec {
                product_id: "ISWL_HAND".into(),
                issue_age: 40,
                issue_year: None,
                face_amount: 100_000.0,
                premium_years: 5,
                cash_value_factors: vec![gcv_factor; 80],
                fund: FundTerms {
                    face_amount: 100_000.0,
                    units: 100.0,
                    guaranteed_rate_monthly: 0.002,
                    coi_rates_monthly_per_1000: vec![0.0; 80],
                    coi_mode: CoiMode::Monthly,
                    loads: Loads::NetPremium {
                        net_premium_annual: 0.0,
                    },
                    offset_elected: false,
                },
            };
            let mut s = PolicyMonthState {
                inforce: 1.0,
                clock: PolicyClock {
                    policy_month: 61,
                    attained_age_months: 45 * 12,
                    issue_year: None,
                },
                rates: Default::default(),
                contract: LoanedState {
                    contract: Fund { value: 20_000.0 },
                    loan: Loan {
                        principal: loan,
                        ..Loan::default()
                    },
                },
            };
            let mut last = None;
            for _ in 61..=72 {
                last = step_month(
                    &Loaned {
                        family: &spec,
                        terms: &terms,
                    },
                    &mut s,
                    &a,
                    PremiumTerms {
                        annual: 0.0,
                        mode: 1,
                    },
                    &LoanedInputs {
                        contract: 0.004,
                        utilization: 0.0,
                    },
                )
                .unwrap();
            }
            let last = last.unwrap();
            assert!(
                close(s.contract.contract.value, fund_after),
                "{} vs {fund_after}",
                s.contract.contract.value
            );
            assert!(close(s.contract.loan.balance(), loan * 1.08));
            // The surrender value the loan is secured by includes the
            // loaned pool's credit, because it is credited inside the roll.
            if sv_is_fund {
                assert!(close(last.surrender_value, fund_after));
            } else {
                assert!(close(last.surrender_value, 40_000.0));
            }
        }
    }
}
