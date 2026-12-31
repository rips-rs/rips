//! The participating dividend (`spec/par-wl`, phase 3 of ADR-005).
//!
//! The three-factor contribution formula, per unit of a layer's face, for one
//! policy year (REQ-102):
//!
//! ```text
//! interest  = R_{t−1} (i′ − i)
//! mortality = (q − q′)(1 − R_t)
//! expense   = X
//! ```
//!
//! `R` is the layer's reserve per unit at the start and end of the year (the
//! base contract's statutory reserve, or the PUA's on the valuation basis;
//! Q-12, Q-15). Unprimed rates are the expected basis, the dividend bundle
//! the product names; `i′` and `X` are the scale the policy took up (REQ-104,
//! REQ-105), and `q′` the projection's mortality. Each component is floored
//! at zero on its own (Q-1). The components are kept unfloored, because they
//! are reported and posted (REQ-507, REQ-508); only [`DividendComponents::total`]
//! floors.

/// The scale set at a calendar year end (REQ-104), which a policy takes up
/// at its next anniversary (REQ-105).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DividendScale {
    /// The dividend interest rate `i′`, annual: the year's earned rate less
    /// the dividend spread.
    pub interest_rate: f64,
    /// The expense component `X`, per unit of base face: the year's expected
    /// expense less its actual, over the face in force (Q-10, Q-11).
    pub expense_per_unit: f64,
}

/// One year's dividend per unit of a layer's face, before the floors.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DividendComponents {
    pub interest: f64,
    pub mortality: f64,
    pub expense: f64,
}

impl DividendComponents {
    /// Each component floored at zero (REQ-107).
    pub fn floored(&self) -> Self {
        Self {
            interest: self.interest.max(0.0),
            mortality: self.mortality.max(0.0),
            expense: self.expense.max(0.0),
        }
    }

    /// The dividend: each component floored at zero, then summed (REQ-107).
    pub fn total(&self) -> f64 {
        let f = self.floored();
        f.interest + f.mortality + f.expense
    }
}

/// The rates one policy year's dividend is worked on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct YearRates {
    /// `i`, the dividend bundle's interest rate.
    pub expected_interest: f64,
    /// `q`, the dividend bundle's annual mortality for the year, rated as
    /// the projection's is (DQ-1).
    pub expected_q: f64,
    /// `q′`, the projection's annual mortality for the year (REQ-451).
    pub actual_q: f64,
    /// The scale the policy took up for the year.
    pub scale: DividendScale,
}

impl YearRates {
    /// The base contract's dividend per unit of face (REQ-102), on its
    /// reserve per unit at the start and end of the year.
    pub fn base(&self, reserve_start: f64, reserve_end: f64) -> DividendComponents {
        DividendComponents {
            expense: self.scale.expense_per_unit,
            ..self.layer(reserve_start, reserve_end)
        }
    }

    /// A paid-up addition's own dividend per unit of PUA face (REQ-205): the
    /// interest and mortality components on its reserve, and no expense.
    pub fn pua(&self, reserve_start: f64, reserve_end: f64) -> DividendComponents {
        self.layer(reserve_start, reserve_end)
    }

    fn layer(&self, reserve_start: f64, reserve_end: f64) -> DividendComponents {
        DividendComponents {
            interest: reserve_start * (self.scale.interest_rate - self.expected_interest),
            mortality: (self.expected_q - self.actual_q) * (1.0 - reserve_end),
            expense: 0.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rates(i_prime: f64, q_prime: f64, x: f64) -> YearRates {
        YearRates {
            expected_interest: 0.04,
            expected_q: 0.006,
            actual_q: q_prime,
            scale: DividendScale {
                interest_rate: i_prime,
                expense_per_unit: x,
            },
        }
    }

    /// REQ-103: actual equal to expected gives exactly zero, component by
    /// component, on any reserve.
    #[test]
    fn actual_equal_to_expected_is_exactly_zero() {
        let r = rates(0.04, 0.006, 0.0);
        for (start, end) in [(0.0, 0.01), (0.31, 0.33), (0.97, 1.0)] {
            let base = r.base(start, end);
            assert_eq!(base, DividendComponents::default());
            assert_eq!(base.total().to_bits(), 0.0_f64.to_bits());
            assert_eq!(r.pua(start, end).total().to_bits(), 0.0_f64.to_bits());
        }
    }

    /// The components on the reserve, worked by hand: R = 0.30 → 0.32,
    /// i′ − i = 0.01, q − q′ = 0.001, X = 0.0004.
    #[test]
    fn the_three_components_on_the_reserve() {
        let base = rates(0.05, 0.005, 0.0004).base(0.30, 0.32);
        let close = |a: f64, b: f64| (a - b).abs() < 1e-15;
        assert!(close(base.interest, 0.003), "{}", base.interest);
        assert!(close(base.mortality, 0.00068), "{}", base.mortality);
        assert_eq!(base.expense, 0.0004);
        assert!(close(base.total(), 0.004_08), "{}", base.total());
    }

    /// REQ-107, Q-1: each component floored on its own. A loss on interest
    /// does not reduce a gain on mortality.
    #[test]
    fn each_component_is_floored_on_its_own() {
        // i′ below i: interest −0.003; mortality +0.00068; expense −0.0002.
        let base = rates(0.03, 0.005, -0.0002).base(0.30, 0.32);
        assert!(base.interest < 0.0 && base.expense < 0.0);
        assert_eq!(base.total(), base.mortality);
        let f = base.floored();
        assert_eq!((f.interest, f.expense), (0.0, 0.0));
        // Kept unfloored for reporting.
        assert!(base.interest < 0.0);
    }

    /// REQ-205: the PUA's own dividend takes no expense component.
    #[test]
    fn the_pua_dividend_takes_no_expense() {
        let r = rates(0.05, 0.005, 0.0004);
        let pua = r.pua(0.30, 0.32);
        assert_eq!(pua.expense, 0.0);
        assert_eq!(pua.interest, r.base(0.30, 0.32).interest);
        assert_eq!(pua.mortality, r.base(0.30, 0.32).mortality);
    }
}
