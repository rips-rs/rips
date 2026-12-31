//! Reinsurance treaty type definitions.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

/// A reinsurance treaty, dispatching to a specific treaty type.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "treaty_type", rename_all = "snake_case")]
pub enum Treaty {
    Coinsurance(CoinsuranceTreaty),
    Yrt(YrtTreaty),
}

impl Treaty {
    /// Returns the treaty ID.
    pub fn id(&self) -> &str {
        match self {
            Treaty::Coinsurance(t) => &t.treaty_id,
            Treaty::Yrt(t) => &t.treaty_id,
        }
    }

    /// Returns the effective date.
    pub fn effective_date(&self) -> NaiveDate {
        match self {
            Treaty::Coinsurance(t) => t.effective_date,
            Treaty::Yrt(t) => t.effective_date,
        }
    }

    /// Returns the expiry date, if any.
    pub fn expiry_date(&self) -> Option<NaiveDate> {
        match self {
            Treaty::Coinsurance(t) => t.expiry_date,
            Treaty::Yrt(t) => t.expiry_date,
        }
    }

    /// Whether the treaty is active on the given date.
    pub fn is_active_on(&self, date: NaiveDate) -> bool {
        match self {
            Treaty::Coinsurance(t) => t.is_active_on(date),
            Treaty::Yrt(t) => t.is_active_on(date),
        }
    }

    /// Stable snake_case treaty kind tag (`"coinsurance"` or `"yrt"`), used for
    /// ledger `sub_account` tags on `00519000` and manifest provenance.
    pub fn kind_str(&self) -> &'static str {
        match self {
            Treaty::Coinsurance(_) => "coinsurance",
            Treaty::Yrt(_) => "yrt",
        }
    }
}

/// Coinsurance treaty: cedes a fixed percentage of all cash flows.
///
/// Under coinsurance, the reinsurer shares proportionally in all aspects
/// of the policy — premium, claims, surrenders, reserves, and optionally
/// pays a ceding commission back to the ceding company.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoinsuranceTreaty {
    /// Unique treaty identifier.
    pub treaty_id: String,
    /// Fraction of cash flows ceded (e.g., 0.30 = 30%).
    pub ceded_percentage: f64,
    /// Ceding commission as a fraction of ceded premium (e.g., 0.10 = 10%).
    pub commission_rate: Option<f64>,
    /// Date the treaty takes effect.
    pub effective_date: NaiveDate,
    /// Date the treaty expires (None = no expiry).
    pub expiry_date: Option<NaiveDate>,
}

impl CoinsuranceTreaty {
    /// Whether the coinsurance treaty is active on the given date.
    pub fn is_active_on(&self, date: NaiveDate) -> bool {
        date >= self.effective_date && self.expiry_date.is_none_or(|exp| date <= exp)
    }
}

/// YRT (Yearly Renewable Term) treaty: cedes mortality risk above a retention.
///
/// The ceding company retains a fixed dollar amount of the Net Amount at Risk
/// (NAAR = Death Benefit - Account Value or Reserves). Any NAAR above the
/// retention is ceded to the reinsurer. The ceding company pays YRT premiums
/// based on the ceded amount at risk, and the reinsurer pays its share of
/// death claims.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YrtTreaty {
    /// Unique treaty identifier.
    pub treaty_id: String,
    /// Face amount (or NAAR) the ceding company retains.
    pub retention: f64,
    /// Annual YRT rates as decimals (e.g., `0.003` = $3 per $1,000 NAAR — NOT
    /// per-$1,000), indexed by attained age starting at `min_age`.
    /// Rate at index `i` applies to attained age `min_age + i`.
    pub yrt_rates: Vec<f64>,
    /// Minimum attained age for the rate table.
    pub min_age: u32,
    /// Date the treaty takes effect.
    pub effective_date: NaiveDate,
    /// Date the treaty expires (None = no expiry).
    pub expiry_date: Option<NaiveDate>,
}

impl YrtTreaty {
    /// Whether the YRT treaty is active on the given date.
    pub fn is_active_on(&self, date: NaiveDate) -> bool {
        date >= self.effective_date && self.expiry_date.is_none_or(|exp| date <= exp)
    }

    /// Look up the annual YRT rate (decimal, e.g. `0.003` = $3 per $1,000) for a
    /// given attained age. Returns `None` if `attained_age` is outside the table range.
    pub fn rate_at_age(&self, attained_age: u32) -> Option<f64> {
        let idx = attained_age.checked_sub(self.min_age)? as usize;
        self.yrt_rates.get(idx).copied()
    }
}

/// Ties a treaty to specific products.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreatyAssignment {
    /// Treaty ID to assign.
    pub treaty_id: String,
    /// Product codes this treaty applies to. Empty = all products.
    pub product_codes: Vec<String>,
}
