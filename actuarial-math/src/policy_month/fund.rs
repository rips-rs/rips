//! The accumulation fund: a UL-like fund carried beside a schedule-based
//! contract (`spec/iswl` D-3). ISWL is the first family to use it; par WL's
//! dividend accumulations are meant to be the second.
//!
//! Every amount is per policy in force — one surviving policy — as UL's
//! account value is. The family scales the month by the in-force.
//!
//! The month, in the one order it is stated (REQ-102, Q-1):
//! 1. the premium, net of its loads — paid by the fund instead of the
//!    policyholder when the policy has elected the offset and the fund is at
//!    least the guaranteed cash value (REQ-204, O-1);
//! 2. the cost of insurance on the net amount at risk `face − fund`, monthly
//!    or with each modal premium and monthly once paid up (REQ-208, REQ-209,
//!    R-2);
//! 3. the cap on charge income when the fund is negative after its charges:
//!    the starting fund, if positive, plus the premium paid (REQ-106, Q-2,
//!    DQ-3);
//! 4. interest, only on a positive fund, at the greater of the current and the
//!    guaranteed monthly rate (REQ-103, REQ-104, Q-5).

/// The fund's value, per policy in force. Negative is allowed and carries on
/// (REQ-105).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Fund {
    pub value: f64,
}

/// When the cost of insurance is assessed (O-4, R-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoiMode {
    /// Every month, at the month's rate.
    Monthly,
    /// With each premium, for the months the mode covers; monthly once the
    /// premium period is over.
    Modal,
}

/// How the loads on a premium are found (scope, the two load designs).
/// Loads are taken from premiums — the premium is applied to the fund net of
/// them — so a month with no premium carries no load.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Loads {
    /// The premium less the net premium is the load (REQ-206). The net
    /// premium is annual, per policy (net premium per unit × units), and is
    /// taken in proportion to the payment: a quarterly payment's net premium
    /// is a quarter of it.
    NetPremium { net_premium_annual: f64 },
    /// UL-like loads on each premium (REQ-207): a percent of the premium, plus
    /// an annual per-unit charge and an annual flat fee, each taken in
    /// proportion to the payment.
    UlLike {
        percent_of_premium: f64,
        per_unit_annual: f64,
        flat_fee_annual: f64,
    },
}

/// The fund's terms for one policy, built once when the policy's contract is
/// built (D-5).
#[derive(Debug, Clone, PartialEq)]
pub struct FundTerms {
    /// The face: the death benefit, and the base of the net amount at risk.
    pub face_amount: f64,
    /// Units of 1,000 of face, for per-unit loads.
    pub units: f64,
    /// The guaranteed minimum credited rate, monthly.
    pub guaranteed_rate_monthly: f64,
    /// The policy's monthly COI rates per 1,000 by policy year (index =
    /// year − 1), already rated and converted (D-5).
    pub coi_rates_monthly_per_1000: Vec<f64>,
    pub coi_mode: CoiMode,
    pub loads: Loads,
    /// Whether the policy has elected the premium offset (vanishing premium).
    pub offset_elected: bool,
}

/// Borrowed, zero-allocation view of [`FundTerms`] for hot-path stepping
/// without cloning `coi_rates_monthly_per_1000`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FundTermsRef<'a> {
    pub face_amount: f64,
    pub units: f64,
    pub guaranteed_rate_monthly: f64,
    pub coi_rates_monthly_per_1000: &'a [f64],
    pub coi_mode: CoiMode,
    pub loads: Loads,
    pub offset_elected: bool,
}

impl FundTerms {
    #[inline]
    pub fn as_ref(&self) -> FundTermsRef<'_> {
        FundTermsRef {
            face_amount: self.face_amount,
            units: self.units,
            guaranteed_rate_monthly: self.guaranteed_rate_monthly,
            coi_rates_monthly_per_1000: &self.coi_rates_monthly_per_1000,
            coi_mode: self.coi_mode,
            loads: self.loads,
            offset_elected: self.offset_elected,
        }
    }
}

/// What the month gives the fund, per policy in force.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FundMonthInputs {
    pub policy_month: u32,
    pub policy_year: u32,
    /// The premium due this month, already zero when none is payable.
    pub premium_due: f64,
    /// The premium mode (payments per year).
    pub premium_mode: u32,
    /// The premium-paying period is over (a single-premium or limited-pay
    /// contract after its last premium). Modal COI is then taken monthly.
    pub paid_up: bool,
    /// The guaranteed cash value this year, per policy.
    pub guaranteed_cash_value: f64,
    /// The month's current credited rate, monthly (the block's rate, D-3).
    pub current_rate_monthly: f64,
}

/// The loan's claim on the fund's crediting: the start-of-month loan balance
/// and the rate the loaned part earns, already floored at the guaranteed rate
/// (`spec/policy-loans` D-2, D-5).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoanedPool {
    pub balance: f64,
    pub monthly_rate: f64,
}

/// One month of the fund, per policy in force.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FundMonth {
    pub bom: f64,
    /// The gross premium paid, by the policyholder or by the fund.
    pub premium: f64,
    /// The part of `premium` the fund paid (REQ-204).
    pub premium_from_fund: f64,
    pub loads: f64,
    /// The COI assessed.
    pub coi: f64,
    /// Loads assessed but not income under the cap. Zero whenever the loads
    /// do not exceed the premium, which is the normal case (DQ-3).
    pub load_excess: f64,
    /// COI assessed but not income under the cap (REQ-106, DQ-3).
    pub coi_excess: f64,
    /// Charges a negative fund was assessed in earlier months and could not
    /// recognise, collected this month because the month brought in more than
    /// its own charges: the amount the fund rose by while it stays negative,
    /// or the whole pot, `−bom`, when it comes back above zero. Mirrors UL's
    /// `uncollectable_charges_collected` (actuary, 2026-11-03).
    pub charges_collected: f64,
    pub interest: f64,
    pub eom: f64,
}

impl Loads {
    /// The loads on one payment of `premium` under `premium_mode`.
    fn on(&self, premium: f64, premium_mode: u32, units: f64) -> f64 {
        let share = 1.0 / premium_mode.clamp(1, 12) as f64;
        match *self {
            Loads::NetPremium { net_premium_annual } => premium - net_premium_annual * share,
            Loads::UlLike {
                percent_of_premium,
                per_unit_annual,
                flat_fee_annual,
            } => premium * percent_of_premium + (per_unit_annual * units + flat_fee_annual) * share,
        }
    }
}

impl Fund {
    /// Roll the fund one month and return what happened, per policy in force.
    pub fn roll(&mut self, terms: &FundTerms, m: &FundMonthInputs) -> FundMonth {
        self.roll_with(terms, m, None)
    }

    /// The month with a loan's claim on the crediting (`spec/policy-loans`
    /// D-5, O-9). `None` is [`Fund::roll`]: step 4 is then the arithmetic it
    /// was before loans existed. The pool is an argument rather than a field
    /// of `FundMonthInputs`, so the inputs every unloaned month builds keep
    /// their layout (NFR-002).
    #[inline(always)]
    pub fn roll_with(
        &mut self,
        terms: &FundTerms,
        m: &FundMonthInputs,
        loaned: Option<LoanedPool>,
    ) -> FundMonth {
        self.roll_with_ref(&terms.as_ref(), m, loaned)
    }

    /// Borrowed counterpart of [`Fund::roll_with`] avoiding `Vec<f64>` clones
    /// of the COI rate table on the ALM hot path.
    #[inline(always)]
    pub fn roll_with_ref(
        &mut self,
        terms: &FundTermsRef<'_>,
        m: &FundMonthInputs,
        loaned: Option<LoanedPool>,
    ) -> FundMonth {
        let bom = self.value;
        let premium = m.premium_due;

        // 1. The premium. The offset test reads the fund before the premium.
        let premium_from_fund =
            if premium > 0.0 && terms.offset_elected && self.value >= m.guaranteed_cash_value {
                premium
            } else {
                0.0
            };
        self.value -= premium_from_fund;
        let loads = if premium > 0.0 {
            terms.loads.on(premium, m.premium_mode, terms.units)
        } else {
            0.0
        };
        self.value += premium - loads;

        // 2. The COI on the net amount at risk after the premium.
        let rate = terms
            .coi_rates_monthly_per_1000
            .get((m.policy_year - 1) as usize)
            .copied()
            .unwrap_or(0.0);
        let months_covered = match terms.coi_mode {
            CoiMode::Monthly => 1.0,
            // With each premium. After the premium period it is monthly, the
            // fund's accumulated interest covering it as under the vanishing
            // premium. A policy that stops paying inside the period is on
            // ETI or RPU, which this family does not model (R-1).
            CoiMode::Modal if premium > 0.0 => (12 / m.premium_mode.clamp(1, 12)) as f64,
            CoiMode::Modal if m.paid_up => 1.0,
            CoiMode::Modal => 0.0,
        };
        let naar = terms.face_amount - self.value;
        let coi = rate * months_covered * naar / 1000.0;
        self.value -= coi;

        // 3. The cap: a negative fund's charge income is at most what the
        //    month brought in — the fund it started with, if positive, plus
        //    the premium the policyholder paid (actuary, 2026-11-03). A fund
        //    already negative brings nothing, so the cap is the premium. A
        //    premium the fund paid is already in the starting fund, so it is
        //    not counted twice. The charges are covered in the order they
        //    were deducted. Summed over the months a fund is negative, the
        //    excess is the negative fund exactly.
        let (load_excess, coi_excess) = if self.value < 0.0 {
            let cap = bom.max(0.0) + premium - premium_from_fund;
            let loads_covered = loads.min(cap);
            let coi_covered = coi.min(cap - loads_covered);
            (loads - loads_covered, coi - coi_covered)
        } else {
            (0.0, 0.0)
        };
        // What was owed before the month is `−bom`, and what is owed after is
        // the fund's shortfall now. A month that started negative and had no
        // excess paid down the difference. While a fund is negative its
        // summed excess less its summed collections is what it owes.
        let charges_collected = if bom < 0.0 && load_excess + coi_excess == 0.0 {
            -bom - (-self.value).max(0.0)
        } else {
            0.0
        };

        // 4. Interest on a positive fund only. A loan's part of it, capped at
        //    the fund (Q-5), earns the loaned rate; the rest the current rate.
        let interest = if self.value > 0.0 {
            let rate = m.current_rate_monthly.max(terms.guaranteed_rate_monthly);
            match loaned {
                None => self.value * rate,
                Some(pool) => {
                    let part = pool.balance.clamp(0.0, self.value);
                    part * pool.monthly_rate + (self.value - part) * rate
                }
            }
        } else {
            0.0
        };
        self.value += interest;

        FundMonth {
            bom,
            premium,
            premium_from_fund,
            loads,
            coi,
            load_excess,
            coi_excess,
            charges_collected,
            interest,
            eom: self.value,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy_month::conventions::is_modal_due_month;

    const FACE: f64 = 100_000.0;

    fn terms(loads: Loads, coi_mode: CoiMode, offset_elected: bool) -> FundTerms {
        FundTerms {
            face_amount: FACE,
            units: FACE / 1000.0,
            guaranteed_rate_monthly: 0.002,
            coi_rates_monthly_per_1000: vec![0.10; 10],
            coi_mode,
            loads,
            offset_elected,
        }
    }

    fn month(policy_month: u32, premium_due: f64, mode: u32) -> FundMonthInputs {
        FundMonthInputs {
            policy_month,
            policy_year: (policy_month - 1) / 12 + 1,
            premium_due,
            premium_mode: mode,
            paid_up: false,
            guaranteed_cash_value: 0.0,
            current_rate_monthly: 0.004,
        }
    }

    const NET: Loads = Loads::NetPremium {
        net_premium_annual: 900.0,
    };

    #[test]
    fn premium_net_of_loads_then_coi_then_interest() {
        let mut fund = Fund::default();
        let m = fund.roll(&terms(NET, CoiMode::Monthly, false), &month(1, 1_200.0, 1));
        assert_eq!(m.loads, 300.0);
        let after_premium = 900.0;
        let coi = 0.10 * (FACE - after_premium) / 1000.0;
        assert_eq!(m.coi, coi);
        let interest = (after_premium - coi) * 0.004;
        assert_eq!(m.interest, interest);
        assert_eq!(m.eom, after_premium - coi + interest);
        assert_eq!((m.load_excess, m.coi_excess), (0.0, 0.0));
    }

    #[test]
    fn interest_at_the_guaranteed_rate_when_the_current_is_lower() {
        let mut fund = Fund { value: 10_000.0 };
        let mut m = month(5, 0.0, 1);
        m.current_rate_monthly = 0.0005;
        let r = fund.roll(&terms(NET, CoiMode::Monthly, false), &m);
        let after_coi = 10_000.0 - 0.10 * (FACE - 10_000.0) / 1000.0;
        assert_eq!(r.interest, after_coi * 0.002);
    }

    #[test]
    fn a_negative_fund_earns_no_interest_and_carries_on() {
        let mut fund = Fund { value: -500.0 };
        let r = fund.roll(&terms(NET, CoiMode::Monthly, false), &month(5, 0.0, 1));
        assert_eq!(r.interest, 0.0);
        assert!(r.eom < -500.0, "the COI drives it further negative");
        // The net amount at risk is face − fund, above the face (Q-4).
        assert_eq!(r.coi, 0.10 * (FACE + 500.0) / 1000.0);
    }

    #[test]
    fn the_cap_binds_only_when_the_fund_is_negative_after_charges() {
        // Positive after charges: no cap, even with no premium.
        let mut fund = Fund { value: 1_000.0 };
        let r = fund.roll(&terms(NET, CoiMode::Monthly, false), &month(5, 0.0, 1));
        assert!(r.eom > 0.0);
        assert_eq!(r.coi_excess, 0.0);

        // Negative after charges with no premium: the COI is income up to the
        // fund it started with, and the rest is excess.
        let mut fund = Fund { value: 1.0 };
        let r = fund.roll(&terms(NET, CoiMode::Monthly, false), &month(5, 0.0, 1));
        assert!(r.eom < 0.0);
        assert_eq!(r.coi_excess, r.coi - 1.0);
        assert_eq!(r.coi_excess, -r.eom, "the excess is the negative fund");

        // Already negative, no premium: none of the COI is income.
        let r = fund.roll(&terms(NET, CoiMode::Monthly, false), &month(6, 0.0, 1));
        assert_eq!(r.coi_excess, r.coi);

        // Negative after charges with a premium smaller than the charges:
        // loads first, then the COI up to the gross premium (DQ-3).
        let loads = Loads::UlLike {
            percent_of_premium: 0.05,
            per_unit_annual: 0.0,
            flat_fee_annual: 0.0,
        };
        let mut fund = Fund { value: -50_000.0 };
        let r = fund.roll(&terms(loads, CoiMode::Monthly, false), &month(13, 10.0, 12));
        assert!(r.eom < 0.0);
        assert!(r.loads + r.coi > 10.0, "the charges exceed the premium");
        assert_eq!(r.load_excess, 0.0, "loads are covered");
        assert_eq!(r.coi_excess, r.coi - (10.0 - r.loads));
        assert_eq!(
            r.loads + r.coi - r.coi_excess,
            10.0,
            "income is the premium"
        );
    }

    #[test]
    fn the_summed_excess_is_the_negative_fund() {
        // A small fund under a heavy COI and a premium below the charges: it
        // crosses zero in a month that started positive and stays negative.
        // What the cap keeps out of income, summed, is what the fund owes —
        // so an account holding the excess empties as the fund leaves.
        let loads = Loads::UlLike {
            percent_of_premium: 0.05,
            per_unit_annual: 0.0,
            flat_fee_annual: 0.0,
        };
        let mut t = terms(loads, CoiMode::Monthly, false);
        t.coi_rates_monthly_per_1000 = vec![1.0; 10];
        let mut fund = Fund { value: 250.0 };
        let mut excess = 0.0;
        let mut crossed = false;
        for pm in 13..=36 {
            let r = fund.roll(&t, &month(pm, 20.0, 12));
            excess += r.load_excess + r.coi_excess;
            if r.eom < 0.0 {
                crossed |= r.bom > 0.0;
                assert!((excess + r.eom).abs() < 1e-9, "month {pm}");
            } else {
                assert_eq!(excess, 0.0);
            }
        }
        assert!(crossed, "the fund crossed zero from a positive start");
        assert!(fund.value < 0.0);
    }

    #[test]
    fn a_later_premium_collects_what_the_negative_fund_owed() {
        // An annual premium under a monthly COI: the fund dips below zero
        // between premiums, and the next premium brings it back above zero.
        // The pot is collected in that month, and at every month the excess
        // less the collections is what the fund owes.
        let mut fund = Fund { value: 30.0 };
        let t = terms(NET, CoiMode::Monthly, false);
        let (mut excess, mut collected) = (0.0, 0.0);
        let mut owed_at_recovery = 0.0;
        for pm in 14..=26 {
            let premium = if pm == 25 { 1_200.0 } else { 0.0 };
            let r = fund.roll(&t, &month(pm, premium, 1));
            excess += r.load_excess + r.coi_excess;
            collected += r.charges_collected;
            if pm == 25 {
                assert!(r.bom < 0.0 && r.eom > 0.0, "the premium restores it");
                owed_at_recovery = -r.bom;
                assert_eq!(r.charges_collected, owed_at_recovery);
            } else {
                assert_eq!(r.charges_collected, 0.0, "month {pm}");
            }
            assert!(
                (excess - collected - (-r.eom).max(0.0)).abs() < 1e-9,
                "month {pm}"
            );
        }
        assert!(owed_at_recovery > 0.0);

        // A premium that covers the month's charges but leaves the fund
        // negative collects only what the fund rose by.
        let mut fund = Fund { value: -2_000.0 };
        let r = fund.roll(&t, &month(25, 1_200.0, 1));
        assert!(r.eom < 0.0);
        assert!((r.charges_collected - (r.eom - r.bom)).abs() < 1e-9);
    }

    #[test]
    fn the_fund_pays_the_premium_only_when_elected_and_at_least_the_gcv() {
        let cases = [
            (true, 5_000.0, 4_000.0, true),
            (true, 4_000.0, 4_000.0, true),
            (true, 3_999.0, 4_000.0, false),
            (false, 9_000.0, 4_000.0, false),
        ];
        for (elected, value, gcv, pays) in cases {
            let mut fund = Fund { value };
            let mut m = month(13, 1_200.0, 1);
            m.guaranteed_cash_value = gcv;
            let r = fund.roll(&terms(NET, CoiMode::Monthly, elected), &m);
            assert_eq!(r.premium_from_fund > 0.0, pays, "{elected} {value} {gcv}");
            if pays {
                // Deducted and applied back net of loads: only the loads leave.
                let after_premium = value - r.loads;
                assert_eq!(r.coi, 0.10 * (FACE - after_premium) / 1000.0);
            }
        }
    }

    #[test]
    fn modal_coi_with_each_premium_for_the_months_covered() {
        let t = terms(NET, CoiMode::Modal, false);
        let mut charged = Vec::new();
        let mut fund = Fund { value: 20_000.0 };
        for pm in 1..=12 {
            let premium = if is_modal_due_month(4, pm) {
                300.0
            } else {
                0.0
            };
            let before = fund.value;
            let r = fund.roll(&t, &month(pm, premium, 4));
            if r.coi > 0.0 {
                let after_premium = before + premium - r.loads;
                assert_eq!(r.coi, 0.10 * 3.0 * (FACE - after_premium) / 1000.0);
                charged.push(pm);
            }
        }
        assert_eq!(charged, vec![1, 4, 7, 10]);

        // No premium inside the premium period, no modal COI, even on a due
        // date.
        let r = Fund { value: 20_000.0 }.roll(&t, &month(16, 0.0, 4));
        assert_eq!(r.coi, 0.0);
    }

    #[test]
    fn modal_coi_is_monthly_once_paid_up() {
        let t = terms(NET, CoiMode::Modal, false);
        for pm in [25, 26, 27] {
            let m = FundMonthInputs {
                paid_up: true,
                ..month(pm, 0.0, 4)
            };
            let r = Fund { value: 20_000.0 }.roll(&t, &m);
            assert_eq!(r.coi, 0.10 * (FACE - 20_000.0) / 1000.0);
        }
    }

    #[test]
    fn ul_like_loads_scale_with_the_payment() {
        let loads = Loads::UlLike {
            percent_of_premium: 0.05,
            per_unit_annual: 1.2,
            flat_fee_annual: 60.0,
        };
        let r = Fund::default().roll(&terms(loads, CoiMode::Monthly, false), &month(1, 300.0, 4));
        assert_eq!(r.loads, 300.0 * 0.05 + (1.2 * 100.0 + 60.0) / 4.0);
    }

    // ── The loaned pool (spec/policy-loans T-103) ───────────────────

    fn loaned(balance: f64) -> Option<LoanedPool> {
        Some(LoanedPool {
            balance,
            monthly_rate: 0.005,
        })
    }

    /// The fund before step 4, for the hand figures: no premium this month,
    /// so it is the starting fund less the COI.
    fn before_interest(start: f64) -> f64 {
        start - 0.10 * (FACE - start) / 1000.0
    }

    #[test]
    fn a_loan_below_the_fund_credits_two_pools() {
        let t = terms(NET, CoiMode::Monthly, false);
        let r = Fund { value: 20_000.0 }.roll_with(&t, &month(5, 0.0, 1), loaned(5_000.0));
        let v = before_interest(20_000.0);
        let want = 5_000.0 * 0.005 + (v - 5_000.0) * 0.004;
        assert!((r.interest - want).abs() < 1e-9, "{} vs {want}", r.interest);
    }

    /// Q-5: a loan above the fund makes only the fund earn the loaned rate.
    #[test]
    fn a_loan_above_the_fund_credits_only_the_fund_at_the_loaned_rate() {
        let t = terms(NET, CoiMode::Monthly, false);
        let r = Fund { value: 20_000.0 }.roll_with(&t, &month(5, 0.0, 1), loaned(50_000.0));
        let want = before_interest(20_000.0) * 0.005;
        assert!((r.interest - want).abs() < 1e-9, "{} vs {want}", r.interest);
    }

    #[test]
    fn a_negative_fund_credits_nothing_with_a_loan() {
        let t = terms(NET, CoiMode::Monthly, false);
        let r = Fund { value: -100.0 }.roll_with(&t, &month(5, 0.0, 1), loaned(5_000.0));
        assert_eq!(r.interest, 0.0);
    }

    /// A zero loan balance credits the whole fund at the current rate,
    /// as no pool does.
    #[test]
    fn a_zero_pool_is_the_current_rate() {
        let t = terms(NET, CoiMode::Monthly, false);
        let with = Fund { value: 20_000.0 }.roll_with(&t, &month(5, 0.0, 1), loaned(0.0));
        let without = Fund { value: 20_000.0 }.roll(&t, &month(5, 0.0, 1));
        assert_eq!(with.interest.to_bits(), without.interest.to_bits());
    }
}
