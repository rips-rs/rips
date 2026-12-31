//! Broad asset-class categories for sub-account grouping.
//!
//! Lifted out of `flexible` by `spec/separate-flexible-crate` Task 2. This is an
//! economic classification, not UL machinery: it belongs beside the CIR, AIRG
//! and equity-return models that consume it. Leaving it in the UL engine is what
//! made `scenario` import `flexible`.
//!
//! Distinct from `insurance_core::alm::holdings::AssetClass`, which classifies
//! the general-account bond portfolio. Same name, different domain — do not
//! unify them.

use serde::{Deserialize, Serialize};

/// Broad asset class categories for VUL sub-account grouping.
///
/// Individual sub-funds (Large Cap Growth, Small Cap Value, etc.) are grouped
/// into these categories for projection purposes. The return assumption is
/// per asset class, and the policyholder's allocation across classes determines
/// the weighted return.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AssetClass {
    /// US large/mid/small cap equity
    Equity,
    /// US and international fixed income
    FixedIncome,
    /// Balanced / target date / allocation funds
    Balanced,
    /// International / emerging market equity
    InternationalEquity,
    /// Real estate / REITs
    RealEstate,
    /// Money market / stable value
    MoneyMarket,
    /// Alternative investments
    Alternatives,
}

impl AssetClass {
    /// Number of asset-class variants (for dense stack-array indexing).
    pub const COUNT: usize = 7;

    /// Every variant, in declaration order.
    ///
    /// For iterating a `HashMap<AssetClass, _>` DETERMINISTICALLY: Rust seeds
    /// its default hasher randomly per process, so `map.iter()` gives a
    /// different order each run, and summing floats in a different order gives
    /// a different answer. The VA's `fund_factor` (`policy_month::deferred_annuity`) did exactly
    /// that, and returned two results from the same config and seed
    /// (`spec/separate-account-rebalancing` PR-1).
    pub const ALL: [Self; 7] = [
        Self::Equity,
        Self::FixedIncome,
        Self::Balanced,
        Self::InternationalEquity,
        Self::RealEstate,
        Self::MoneyMarket,
        Self::Alternatives,
    ];

    /// Dense index in `0..Self::COUNT`, matching `Self::ALL` order.
    #[inline]
    pub const fn index(self) -> usize {
        match self {
            Self::Equity => 0,
            Self::FixedIncome => 1,
            Self::Balanced => 2,
            Self::InternationalEquity => 3,
            Self::RealEstate => 4,
            Self::MoneyMarket => 5,
            Self::Alternatives => 6,
        }
    }

    /// Canonical PascalCase variant name (zero-allocation match for `Debug` /
    /// [`Self::parse`]).
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Equity => "Equity",
            Self::FixedIncome => "FixedIncome",
            Self::Balanced => "Balanced",
            Self::InternationalEquity => "InternationalEquity",
            Self::RealEstate => "RealEstate",
            Self::MoneyMarket => "MoneyMarket",
            Self::Alternatives => "Alternatives",
        }
    }

    /// Parse from the variant name (e.g. `"Equity"`, `"FixedIncome"`). Used by
    /// the inforce separate-account bucket loader and the investment-option menu.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "Equity" => Some(Self::Equity),
            "FixedIncome" => Some(Self::FixedIncome),
            "Balanced" => Some(Self::Balanced),
            "InternationalEquity" => Some(Self::InternationalEquity),
            "RealEstate" => Some(Self::RealEstate),
            "MoneyMarket" => Some(Self::MoneyMarket),
            "Alternatives" => Some(Self::Alternatives),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AssetClass;

    /// `parse` reads the inforce separate-account bucket files, so the accepted
    /// spellings are a data-format contract, not an internal detail.
    #[test]
    fn parse_accepts_every_variant_name() {
        for (s, expected) in [
            ("Equity", AssetClass::Equity),
            ("FixedIncome", AssetClass::FixedIncome),
            ("Balanced", AssetClass::Balanced),
            ("InternationalEquity", AssetClass::InternationalEquity),
            ("RealEstate", AssetClass::RealEstate),
            ("MoneyMarket", AssetClass::MoneyMarket),
            ("Alternatives", AssetClass::Alternatives),
        ] {
            assert_eq!(AssetClass::parse(s), Some(expected), "parsing {s:?}");
        }
    }

    /// Unknown spellings return None rather than defaulting — a typo'd bucket
    /// file should surface, not silently land in some arbitrary class.
    #[test]
    fn parse_rejects_unknown_and_is_case_sensitive() {
        assert_eq!(AssetClass::parse("equity"), None);
        assert_eq!(AssetClass::parse("Bonds"), None);
        assert_eq!(AssetClass::parse(""), None);
    }

    #[test]
    fn as_str_round_trips_with_parse_for_all_variants() {
        for c in AssetClass::ALL {
            assert_eq!(AssetClass::parse(c.as_str()), Some(c));
        }
    }
}
