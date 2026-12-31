//! A dividend deposit (`spec/par-wl` D-5): a balance per policy in force,
//! credited at a rate, with no loads, no COI and no negative balance
//! (REQ-301). Par WL keeps two, the accumulate deposit and the
//! premium-reduction deposit (REQ-304).
//!
//! Not the fund (`fund.rs`): a deposit has none of the fund's loads, COI,
//! negative-fund cap or offset, and would run that code only to switch it
//! off.

/// A deposit's balance, per policy in force. Never negative.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Deposit {
    pub value: f64,
}

impl Deposit {
    /// Add a dividend, or a share of one.
    pub fn add(&mut self, amount: f64) {
        self.value += amount;
    }

    /// Take up to `amount`, and return what was taken: the whole of it, or
    /// the balance if that is less (REQ-304).
    pub fn draw(&mut self, amount: f64) -> f64 {
        let taken = amount.min(self.value).max(0.0);
        self.value -= taken;
        taken
    }

    /// Credit one month's interest at `monthly`, and return it (REQ-302).
    pub fn credit(&mut self, monthly: f64) -> f64 {
        let interest = self.value * monthly;
        self.value += interest;
        interest
    }
}

/// The deposit's monthly rate: the greater of the block's rate (the year's
/// earned rate less the accumulation spread) and the product's minimum,
/// annual, converted as interest, `(1 + j)^(1/12) − 1` (REQ-302).
#[inline]
pub fn deposit_rate_monthly(annual: f64, minimum_annual: f64) -> f64 {
    crate::interest::monthly_equivalent(annual.max(minimum_annual))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draw_takes_at_most_the_balance() {
        let mut d = Deposit { value: 100.0 };
        assert_eq!(d.draw(30.0), 30.0);
        assert_eq!(d.value, 70.0);
        assert_eq!(d.draw(90.0), 70.0);
        assert_eq!(d.value, 0.0);
        assert_eq!(d.draw(10.0), 0.0);
        assert_eq!(d.value, 0.0);
    }

    #[test]
    fn interest_is_credited_on_the_balance() {
        let mut d = Deposit { value: 1_000.0 };
        let m = deposit_rate_monthly(0.0425, 0.03);
        let i = d.credit(m);
        assert_eq!(i, 1_000.0 * m);
        assert_eq!(d.value, 1_000.0 + i);
        // Twelve months at the monthly rate give the annual, to rounding.
        let mut d = Deposit { value: 1.0 };
        for _ in 0..12 {
            d.credit(m);
        }
        assert!((d.value - 1.0425).abs() < 1e-14, "{}", d.value);
    }

    #[test]
    fn the_rate_floors_at_the_minimum() {
        assert_eq!(
            deposit_rate_monthly(0.01, 0.03),
            deposit_rate_monthly(0.03, 0.03)
        );
        assert!(deposit_rate_monthly(0.05, 0.03) > deposit_rate_monthly(0.03, 0.03));
    }
}
