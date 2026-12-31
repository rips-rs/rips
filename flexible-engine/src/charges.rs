//! Charge types, surrender schedules, and expense charge calculations.

use serde::{Deserialize, Serialize};

use super::types::ProjectionBasis;

// ============================================================================
// Charges
// ============================================================================

/// When a charge is assessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ChargeFrequency {
    /// Charged every month
    #[default]
    Monthly,
    /// Charged once per policy year (in the anniversary month)
    Annual,
    /// Charged only when premium is paid (zero charge in months with no premium)
    PerPremium,
}

/// What the charge amount is applied to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ChargeBasis {
    /// Flat dollar amount (the amount *is* the charge)
    #[default]
    Flat,
    /// Per $1,000 of face amount: `charge = amount * face / 1000`
    PerThousand,
    /// Percentage of premium: `charge = amount * premium`
    PercentOfPremium,
    /// Percentage of account value: `charge = amount * account_value`
    PercentOfAV,
}

/// A single charge on a UL product.
///
/// Each charge has a name, an amount (or schedule of amounts by policy year),
/// a frequency controlling when it fires, and a basis controlling what the
/// amount is applied to.
///
/// # Examples
///
/// ```rust,ignore
/// use flexible_engine::{Charge, ChargeFrequency, ChargeBasis};
///
/// // $120/year policy fee
/// Charge::new("policy_fee", 120.0)
///     .with_frequency(ChargeFrequency::Annual)
///     .with_basis(ChargeBasis::Flat);
///
/// // 6% premium load
/// Charge::new("premium_load", 0.06)
///     .with_frequency(ChargeFrequency::PerPremium)
///     .with_basis(ChargeBasis::PercentOfPremium);
///
/// // Per-unit charge varying by policy year
/// Charge::new("unit_load", 0.0)
///     .with_frequency(ChargeFrequency::Monthly)
///     .with_basis(ChargeBasis::PerThousand)
///     .with_schedule(vec![0.50, 0.45, 0.40, 0.35, 0.30]);
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Charge {
    /// Charge identifier (e.g., "policy_fee", "premium_load", "unit_load")
    pub name: String,
    /// Current (non-guaranteed) charge amount
    pub amount: f64,
    /// Guaranteed maximum charge amount. Defaults to `amount` (current = guaranteed).
    pub guaranteed_amount: f64,
    /// When the charge is assessed
    pub frequency: ChargeFrequency,
    /// What the amount is applied to
    pub basis: ChargeBasis,
    /// Optional current per-policy-year schedule (index 0 = policy year 1).
    /// When present, overrides `amount` for the given policy year.
    /// For years beyond the schedule length, falls back to `amount`.
    pub schedule: Option<Vec<f64>>,
    /// Optional guaranteed per-policy-year schedule. When absent, falls back
    /// to the current `schedule` (and then `guaranteed_amount`).
    pub guaranteed_schedule: Option<Vec<f64>>,
}

impl Charge {
    /// Create a new charge with defaults (monthly, flat, guaranteed = current).
    pub fn new(name: impl Into<String>, amount: f64) -> Self {
        Self {
            name: name.into(),
            amount,
            guaranteed_amount: amount,
            frequency: ChargeFrequency::default(),
            basis: ChargeBasis::default(),
            schedule: None,
            guaranteed_schedule: None,
        }
    }

    /// Set the charge frequency.
    pub fn with_frequency(mut self, frequency: ChargeFrequency) -> Self {
        self.frequency = frequency;
        self
    }

    /// Set the charge basis.
    pub fn with_basis(mut self, basis: ChargeBasis) -> Self {
        self.basis = basis;
        self
    }

    /// Set a per-policy-year schedule for current charges (index 0 = year 1).
    pub fn with_schedule(mut self, schedule: Vec<f64>) -> Self {
        self.schedule = Some(schedule);
        self
    }

    /// Set the guaranteed charge amount. If not called, guaranteed = current.
    pub fn with_guaranteed_amount(mut self, amount: f64) -> Self {
        self.guaranteed_amount = amount;
        self
    }

    /// Set a per-policy-year schedule for guaranteed charges (index 0 = year 1).
    pub fn with_guaranteed_schedule(mut self, schedule: Vec<f64>) -> Self {
        self.guaranteed_schedule = Some(schedule);
        self
    }

    /// Resolve the charge amount for a given policy year and projection basis.
    ///
    /// Exposed as `pub(crate)` so the lapse-prevention backward-walk can
    /// decompose shadow account charges into expense-pct and flat-charge
    /// components without re-running the full `calculate` path.
    pub fn amount_for_year(&self, policy_year: u32, basis: ProjectionBasis) -> f64 {
        let (base_amount, schedule) = match basis {
            ProjectionBasis::Current => (self.amount, &self.schedule),
            ProjectionBasis::Guaranteed => {
                // Guaranteed schedule falls back to current schedule, then guaranteed_amount
                let sched = if self.guaranteed_schedule.is_some() {
                    &self.guaranteed_schedule
                } else {
                    &self.schedule
                };
                (self.guaranteed_amount, sched)
            }
        };

        if let Some(sched) = schedule {
            if policy_year >= 1 {
                sched
                    .get((policy_year - 1) as usize)
                    .copied()
                    .unwrap_or(base_amount)
            } else {
                base_amount
            }
        } else {
            base_amount
        }
    }

    /// Calculate the charge for a given month under the specified projection basis.
    ///
    /// Returns 0.0 if the frequency doesn't fire this month.
    pub fn calculate(
        &self,
        policy_month: u32,
        policy_year: u32,
        premium: f64,
        face_amount: f64,
        account_value: f64,
        basis: ProjectionBasis,
    ) -> f64 {
        // Check frequency
        let fires = match self.frequency {
            ChargeFrequency::Monthly => true,
            ChargeFrequency::Annual => {
                // Fires in the first month of each policy year
                policy_month == 1 || (policy_month > 1 && (policy_month - 1).is_multiple_of(12))
            }
            ChargeFrequency::PerPremium => premium > 0.0,
        };

        if !fires {
            return 0.0;
        }

        let amt = self.amount_for_year(policy_year, basis);

        match self.basis {
            ChargeBasis::Flat => amt,
            ChargeBasis::PerThousand => amt * face_amount / 1000.0,
            ChargeBasis::PercentOfPremium => amt * premium,
            // Nothing to charge a percentage of on a negative fund.
            ChargeBasis::PercentOfAV => amt * account_value.max(0.0),
        }
    }
}

/// Calculate total expense charges for a set of charges in a given month.
pub fn calculate_total_charges(
    charges: &[Charge],
    policy_month: u32,
    policy_year: u32,
    premium: f64,
    face_amount: f64,
    account_value: f64,
    basis: ProjectionBasis,
) -> f64 {
    charges
        .iter()
        .map(|c| {
            c.calculate(
                policy_month,
                policy_year,
                premium,
                face_amount,
                account_value,
                basis,
            )
        })
        .sum()
}

// ── Legacy ExpenseCharges (convenience constructors) ─────────────

/// Expense charges for universal life products.
///
/// This is a convenience wrapper that builds a `Vec<Charge>`. New code
/// should use `Charge` directly for full control over frequency and basis.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExpenseCharges {
    /// Per-policy monthly charge (flat dollar amount)
    pub per_policy_monthly: f64,
    /// Percentage of premium loaded as expense
    pub premium_load_percent: f64,
    /// Per-unit charge (per $1,000 face amount)
    pub per_unit_monthly: f64,
}

impl ExpenseCharges {
    /// Create new expense charges with default values
    pub fn new() -> Self {
        Self::default()
    }

    /// Set per-policy monthly charge
    pub fn with_per_policy(mut self, amount: f64) -> Self {
        self.per_policy_monthly = amount;
        self
    }

    /// Set premium load percentage
    pub fn with_premium_load(mut self, percent: f64) -> Self {
        self.premium_load_percent = percent;
        self
    }

    /// Set per-unit monthly charge
    pub fn with_per_unit(mut self, amount: f64) -> Self {
        self.per_unit_monthly = amount;
        self
    }

    /// Convert to a `Vec<Charge>` for use with the new charge system.
    pub fn to_charges(&self) -> Vec<Charge> {
        let mut charges = Vec::new();

        if self.per_policy_monthly != 0.0 {
            charges.push(
                Charge::new("policy_fee", self.per_policy_monthly)
                    .with_frequency(ChargeFrequency::Monthly)
                    .with_basis(ChargeBasis::Flat),
            );
        }

        if self.premium_load_percent != 0.0 {
            charges.push(
                Charge::new("premium_load", self.premium_load_percent)
                    .with_frequency(ChargeFrequency::PerPremium)
                    .with_basis(ChargeBasis::PercentOfPremium),
            );
        }

        if self.per_unit_monthly != 0.0 {
            charges.push(
                Charge::new("unit_load", self.per_unit_monthly)
                    .with_frequency(ChargeFrequency::Monthly)
                    .with_basis(ChargeBasis::PerThousand),
            );
        }

        charges
    }
}

// ============================================================================
// Surrender Charge Schedule
// ============================================================================

/// Surrender charge schedule
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SurrenderChargeSchedule {
    /// Charges by policy year (index 0 = year 1)
    pub charges: Vec<f64>,
    /// Whether charges are percentages (true) or flat amounts (false)
    pub is_percentage: bool,
}

impl SurrenderChargeSchedule {
    /// Create a percentage-based surrender charge schedule
    pub fn percentage(charges: Vec<f64>) -> Self {
        Self {
            charges,
            is_percentage: true,
        }
    }

    /// Create a flat amount surrender charge schedule
    pub fn flat(charges: Vec<f64>) -> Self {
        Self {
            charges,
            is_percentage: false,
        }
    }

    /// Get surrender charge for a given policy year.
    ///
    /// Zero on a negative account value: a charge on a fund that is not there
    /// is nothing, not a credit. (A negative charge used to raise the cash
    /// value and lower the keep-in-force cure target below zero.)
    pub fn get_charge(&self, policy_year: u32, account_value: f64) -> f64 {
        if policy_year == 0 {
            return 0.0;
        }

        let index = (policy_year - 1) as usize;
        let charge_factor = self.charges.get(index).copied().unwrap_or(0.0);
        let fund = account_value.max(0.0);

        if self.is_percentage {
            fund * charge_factor
        } else {
            charge_factor.min(fund)
        }
    }

    /// Get the raw surrender charge factor for a given policy year.
    /// For percentage schedules, this is the percentage (e.g., 0.05 for 5%).
    /// For flat schedules, this is the flat amount.
    pub fn get_factor(&self, policy_year: u32) -> f64 {
        if policy_year == 0 {
            return 0.0;
        }
        let index = (policy_year - 1) as usize;
        self.charges.get(index).copied().unwrap_or(0.0)
    }

    /// Get surrender value (account value minus surrender charge)
    pub fn calculate_surrender_value(&self, policy_year: u32, account_value: f64) -> f64 {
        let charge = self.get_charge(policy_year, account_value);
        (account_value - charge).max(0.0)
    }
}

impl Default for SurrenderChargeSchedule {
    fn default() -> Self {
        Self {
            charges: vec![],
            is_percentage: true,
        }
    }
}

// ============================================================================
// Tiered (Ratcheted) COI
// ============================================================================

/// How a per-band COI rate is determined.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum TieredCoiRateBasis {
    /// Band rate = `context.coi_rate * multiplier` (default — wraps the rate-table lookup).
    MultiplyBaseRate,
    /// Band rate is an explicit monthly per-$1,000 value that replaces the base rate
    /// entirely for that band. Use when a product's band pricing is independent of
    /// age/sex mortality tables.
    AbsoluteMonthlyPer1000 { rate: f64 },
}

/// One band in a tiered COI schedule.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoiBand {
    /// Exclusive upper boundary of this band in absolute NAAR dollars
    /// (per-policy, pre-inforce scaling). `None` means this band is open-ended
    /// (the top band). Exactly one band must have `upper_naar = None`.
    pub upper_naar: Option<f64>,
    /// Multiplier applied to `context.coi_rate` when `rate_basis` is
    /// `MultiplyBaseRate`, or ignored when `rate_basis` is `AbsoluteMonthlyPer1000`.
    pub rate_multiplier: f64,
    /// How the per-band rate is determined. When absent in TOML, defaults to
    /// `MultiplyBaseRate`.
    #[serde(default = "default_multiply_base_rate")]
    pub rate_basis: TieredCoiRateBasis,
}

fn default_multiply_base_rate() -> TieredCoiRateBasis {
    TieredCoiRateBasis::MultiplyBaseRate
}

/// Ratcheted (tiered-band) COI specification.
///
/// Bands must be ordered low-to-high by `upper_naar`, with the last band
/// open-ended (`upper_naar = None`). Validation is enforced at product build
/// time via [`TieredCoiSpec::validate`].
///
/// # Worked example
///
/// Three bands: `[0, 100_000]` × 1.00, `(100_000, 500_000]` × 1.25,
/// `(500_000, ∞)` × 1.75. Base `coi_rate = 0.20` monthly per-$1,000.
/// NAAR = 750_000:
/// - Band 1: 100_000 / 1_000 × (0.20 × 1.00) = 20.00
/// - Band 2: 400_000 / 1_000 × (0.20 × 1.25) = 100.00
/// - Band 3: 250_000 / 1_000 × (0.20 × 1.75) = 87.50
/// - **Total = 207.50**
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TieredCoiSpec {
    /// Band definitions, ordered low → high. The last entry must be open-ended.
    pub bands: Vec<CoiBand>,
}

impl TieredCoiSpec {
    /// Validate the spec at product-build time.
    ///
    /// Returns a human-readable error string on the first failure, `Ok(())` on success.
    ///
    /// `has_base_rate_table` should be `true` when a COI rate table was resolved
    /// for this product. `MultiplyBaseRate` with no table is a validation error.
    pub fn validate(&self, has_base_rate_table: bool) -> Result<(), String> {
        if self.bands.is_empty() {
            return Err("tiered_coi: bands must not be empty".into());
        }

        // Exactly one open-ended band and it must be last.
        let open_count = self.bands.iter().filter(|b| b.upper_naar.is_none()).count();
        if open_count == 0 {
            return Err(
                "tiered_coi: top band must be open-ended (upper_naar = null / omitted)".into(),
            );
        }
        if open_count > 1 {
            return Err("tiered_coi: only one open-ended band is allowed".into());
        }
        if self.bands.last().and_then(|b| b.upper_naar).is_some() {
            return Err("tiered_coi: the open-ended band must be the last entry".into());
        }

        // Breakpoints must be positive and strictly increasing.
        let mut prev: f64 = 0.0;
        for (i, band) in self.bands.iter().enumerate() {
            if let Some(upper) = band.upper_naar {
                if upper <= 0.0 {
                    return Err(format!(
                        "tiered_coi: band {i} upper_naar ({upper}) must be positive"
                    ));
                }
                if upper <= prev {
                    return Err(format!(
                        "tiered_coi: band {i} upper_naar ({upper}) must be strictly greater \
                         than the previous band's upper_naar ({prev})"
                    ));
                }
                prev = upper;
            }
        }

        // MultiplyBaseRate requires a rate table.
        for (i, band) in self.bands.iter().enumerate() {
            if matches!(band.rate_basis, TieredCoiRateBasis::MultiplyBaseRate)
                && !has_base_rate_table
            {
                return Err(format!(
                    "tiered_coi: band {i} uses MultiplyBaseRate but no COI rate table is \
                     configured; use AbsoluteMonthlyPer1000 instead"
                ));
            }
        }

        Ok(())
    }
}

/// Compute the total tiered COI charge per contract using the marginal-bracket
/// formula. Caller must have already validated `spec` (e.g., via
/// [`TieredCoiSpec::validate`] at product build time).
///
/// `base_monthly_coi_rate` is `context.coi_rate` (monthly per-$1,000). When
/// all bands use `AbsoluteMonthlyPer1000`, this value is ignored.
///
/// Returns 0.0 when `naar <= 0.0`.
pub fn tiered_coi_charge(naar: f64, spec: &TieredCoiSpec, base_monthly_coi_rate: f64) -> f64 {
    if naar <= 0.0 {
        return 0.0;
    }
    let mut total = 0.0;
    let mut lower = 0.0;
    for band in &spec.bands {
        let upper = band.upper_naar.unwrap_or(f64::INFINITY);
        let slice = (naar.min(upper) - lower).max(0.0);
        if slice > 0.0 {
            let rate = match band.rate_basis {
                TieredCoiRateBasis::MultiplyBaseRate => {
                    base_monthly_coi_rate * band.rate_multiplier
                }
                TieredCoiRateBasis::AbsoluteMonthlyPer1000 { rate } => rate,
            };
            total += (slice / 1000.0) * rate;
        }
        if let Some(upper_naar) = band.upper_naar {
            lower = upper_naar;
        }
        if naar <= lower {
            break;
        }
    }
    total
}

/// Compute per-band detail for tiered COI. Returns one entry per band that
/// contributes a non-zero slice: `(slice_dollars, effective_rate_per_1000, charge)`.
///
/// `base_monthly_coi_rate` is `context.coi_rate` (monthly per-$1,000).
///
/// Returns an empty vec when `naar <= 0.0`.
pub fn tiered_coi_charge_by_band(
    naar: f64,
    spec: &TieredCoiSpec,
    base_monthly_coi_rate: f64,
) -> Vec<(f64, f64, f64)> {
    if naar <= 0.0 {
        return vec![];
    }

    let mut results = Vec::with_capacity(spec.bands.len());
    let mut lower: f64 = 0.0;

    for band in &spec.bands {
        let upper = band.upper_naar.unwrap_or(f64::INFINITY);
        let slice = (naar.min(upper) - lower).max(0.0);

        if slice > 0.0 {
            let rate = match band.rate_basis {
                TieredCoiRateBasis::MultiplyBaseRate => {
                    base_monthly_coi_rate * band.rate_multiplier
                }
                TieredCoiRateBasis::AbsoluteMonthlyPer1000 { rate } => rate,
            };
            let charge = (slice / 1000.0) * rate;
            results.push((slice, rate, charge));
        }

        if let Some(upper_naar) = band.upper_naar {
            lower = upper_naar;
        }

        // Once we've consumed all NAAR there's no point iterating further.
        if naar <= lower {
            break;
        }
    }

    results
}

// ============================================================================
// Banded (NAAR-selected) COI
// ============================================================================

/// Maximum number of bands supported in a `BandedCoiSpec`.
///
/// This cap lets the engine store per-band resolved rates as a fixed-size
/// stack array on `CycleContext`, avoiding a per-cycle heap allocation in
/// `build_cycle_context`. Typical insurance band schedules use 2–5 bands;
/// 8 is a generous headroom. Validated at product build time — exceeding
/// the cap is a configuration error, not a runtime failure.
pub const MAX_BANDED_COI_BANDS: usize = 8;

/// How a per-band COI rate is determined for banded COI.
///
/// Unlike `TieredCoiRateBasis`, a banded schedule may pin a band to its own
/// COI rate table — this is the key new capability ("a_rates" vs "b_rates").
/// Each band can use a different mechanism.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum BandedCoiRateBasis {
    /// Band rate comes from its own COI rate table (e.g. "a_rates", "b_rates").
    /// The engine pre-resolves the table lookup at the current (issue_age,
    /// policy_year) and stores the monthly per-$1,000 rate on the cycle context.
    RateTable { table_name: String },
    /// Band rate = `context.coi_rate * rate_multiplier`. The default — wraps
    /// the product's configured COI rate table.
    MultiplyBaseRate,
    /// Band rate is an explicit monthly per-$1,000 value. Use when a product's
    /// band pricing is independent of age/sex mortality tables.
    AbsoluteMonthlyPer1000 { rate: f64 },
}

/// One band in a banded COI schedule. Exactly ONE band is selected per
/// calculation based on which `[lower, upper)` interval contains the total NAAR.
/// The full NAAR is then charged at that band's rate.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BandedCoiBand {
    /// Exclusive upper boundary of this band in absolute NAAR dollars
    /// (per-policy, pre-inforce scaling). `None` means this band is open-ended
    /// (the top band). Exactly one band must have `upper_naar = None`.
    pub upper_naar: Option<f64>,
    /// Multiplier applied to `context.coi_rate` when `rate_basis` is
    /// `MultiplyBaseRate`, or ignored otherwise.
    pub rate_multiplier: f64,
    /// How the per-band rate is determined. When absent in TOML, defaults to
    /// `MultiplyBaseRate`.
    #[serde(default = "default_banded_multiply_base_rate")]
    pub rate_basis: BandedCoiRateBasis,
}

fn default_banded_multiply_base_rate() -> BandedCoiRateBasis {
    BandedCoiRateBasis::MultiplyBaseRate
}

/// Banded (NAAR-selected) COI specification.
///
/// Unlike the marginal-bracket `TieredCoiSpec`, banded COI selects a single
/// band based on total NAAR and applies one rate to the full amount. This is
/// the standard "size-band" pricing pattern used when an insurer has separate
/// COI rate tables for small-face, mid-face, and large-face business.
///
/// Bands must be ordered low-to-high by `upper_naar`, with the last band
/// open-ended (`upper_naar = None`). Validation is enforced at product build
/// time via [`BandedCoiSpec::validate`].
///
/// # Worked example
///
/// Two bands: `[0, 50_000]` → `a_rates`, `(50_000, ∞)` → `b_rates`.
/// Suppose `a_rates` resolves to 0.15 per-$1,000 and `b_rates` to 0.25 per-$1,000
/// at the policy's (issue_age, policy_year) cell.
///
/// - NAAR = 40_000 → band 0 selected → charge = 40_000 / 1_000 × 0.15 = 6.00
/// - NAAR = 75_000 → band 1 selected → charge = 75_000 / 1_000 × 0.25 = 18.75
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BandedCoiSpec {
    /// Band definitions, ordered low → high. The last entry must be open-ended.
    pub bands: Vec<BandedCoiBand>,
}

impl BandedCoiSpec {
    /// Validate the spec at product-build time.
    ///
    /// Returns a human-readable error string on the first failure, `Ok(())` on
    /// success.
    ///
    /// `has_base_rate_table` should be `true` when a product-level COI rate
    /// table was resolved. `MultiplyBaseRate` with no base table is a
    /// validation error.
    pub fn validate(&self, has_base_rate_table: bool) -> Result<(), String> {
        if self.bands.is_empty() {
            return Err("banded_coi: bands must not be empty".into());
        }

        if self.bands.len() > MAX_BANDED_COI_BANDS {
            return Err(format!(
                "banded_coi: at most {} bands supported (got {}); raise MAX_BANDED_COI_BANDS \
                 if a product legitimately needs more",
                MAX_BANDED_COI_BANDS,
                self.bands.len(),
            ));
        }

        // Exactly one open-ended band and it must be last.
        let open_count = self.bands.iter().filter(|b| b.upper_naar.is_none()).count();
        if open_count == 0 {
            return Err(
                "banded_coi: top band must be open-ended (upper_naar = null / omitted)".into(),
            );
        }
        if open_count > 1 {
            return Err("banded_coi: only one open-ended band is allowed".into());
        }
        if self.bands.last().and_then(|b| b.upper_naar).is_some() {
            return Err("banded_coi: the open-ended band must be the last entry".into());
        }

        // Breakpoints must be positive and strictly increasing.
        let mut prev: f64 = 0.0;
        for (i, band) in self.bands.iter().enumerate() {
            if let Some(upper) = band.upper_naar {
                if upper <= 0.0 {
                    return Err(format!(
                        "banded_coi: band {i} upper_naar ({upper}) must be positive"
                    ));
                }
                if upper <= prev {
                    return Err(format!(
                        "banded_coi: band {i} upper_naar ({upper}) must be strictly greater \
                         than the previous band's upper_naar ({prev})"
                    ));
                }
                prev = upper;
            }
        }

        // MultiplyBaseRate requires a product-level COI rate table.
        for (i, band) in self.bands.iter().enumerate() {
            if matches!(band.rate_basis, BandedCoiRateBasis::MultiplyBaseRate)
                && !has_base_rate_table
            {
                return Err(format!(
                    "banded_coi: band {i} uses MultiplyBaseRate but no COI rate table is \
                     configured; use RateTable or AbsoluteMonthlyPer1000 instead"
                ));
            }
        }

        Ok(())
    }
}

/// Select the band index whose NAAR range contains `naar`.
///
/// Bands are interpreted as half-open intervals `[lower, upper)`: a NAAR equal
/// to a band's `upper_naar` falls into the *next* band. The open-ended top
/// band catches all remaining NAAR.
///
/// Returns `None` only when `naar < 0.0` or `bands` is empty; a validated spec
/// with `naar >= 0.0` always returns `Some`.
pub fn banded_coi_select_band(naar: f64, spec: &BandedCoiSpec) -> Option<usize> {
    if naar < 0.0 || spec.bands.is_empty() {
        return None;
    }
    for (i, band) in spec.bands.iter().enumerate() {
        match band.upper_naar {
            Some(upper) if naar < upper => return Some(i),
            None => return Some(i),
            _ => continue,
        }
    }
    // Unreachable for a validated spec (last band must be open-ended), but
    // fall through to the last index defensively rather than returning None.
    Some(spec.bands.len() - 1)
}

/// Compute the total banded COI charge per contract.
///
/// A single band is selected based on total NAAR; the full NAAR is charged at
/// that band's effective rate.
///
/// `base_monthly_coi_rate` is `context.coi_rate` (monthly per-$1,000), used
/// only when the selected band's basis is `MultiplyBaseRate`.
///
/// `pre_resolved_band_rates` is a slice of per-band rates (monthly per-$1,000)
/// pre-looked-up from each band's own rate table during `build_cycle_context`;
/// a value of `0.0` is used when a band's basis is not `RateTable` (the slot
/// is simply ignored in that case). The slice must be the same length as
/// `spec.bands`.
///
/// Returns 0.0 when `naar <= 0.0` or no band selection is possible.
pub fn banded_coi_charge(
    naar: f64,
    spec: &BandedCoiSpec,
    base_monthly_coi_rate: f64,
    pre_resolved_band_rates: &[f64],
) -> f64 {
    if naar <= 0.0 {
        return 0.0;
    }
    let Some(idx) = banded_coi_select_band(naar, spec) else {
        return 0.0;
    };
    let band = &spec.bands[idx];
    let rate = match band.rate_basis {
        BandedCoiRateBasis::RateTable { .. } => {
            pre_resolved_band_rates.get(idx).copied().unwrap_or(0.0)
        }
        BandedCoiRateBasis::MultiplyBaseRate => base_monthly_coi_rate * band.rate_multiplier,
        BandedCoiRateBasis::AbsoluteMonthlyPer1000 { rate } => rate,
    };
    (naar / 1000.0) * rate
}

/// Compute per-contract banded COI detail: `(selected_band_index, effective_rate_per_1000, charge)`.
///
/// Returns `None` when `naar <= 0.0` or no band selection is possible.
pub fn banded_coi_charge_detail(
    naar: f64,
    spec: &BandedCoiSpec,
    base_monthly_coi_rate: f64,
    pre_resolved_band_rates: &[f64],
) -> Option<(usize, f64, f64)> {
    if naar <= 0.0 {
        return None;
    }
    let idx = banded_coi_select_band(naar, spec)?;
    let band = &spec.bands[idx];
    let rate = match band.rate_basis {
        BandedCoiRateBasis::RateTable { .. } => {
            pre_resolved_band_rates.get(idx).copied().unwrap_or(0.0)
        }
        BandedCoiRateBasis::MultiplyBaseRate => base_monthly_coi_rate * band.rate_multiplier,
        BandedCoiRateBasis::AbsoluteMonthlyPer1000 { rate } => rate,
    };
    let charge = (naar / 1000.0) * rate;
    Some((idx, rate, charge))
}
