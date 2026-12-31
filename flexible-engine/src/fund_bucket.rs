//! Bucketed Fund Values for IUL (and future VUL/UL) Products
//!
//! IUL products need fund buckets: a **fixed holding bucket** (small credited
//! rate, pre-buy-in) and **index segment buckets** (locked during term, credited
//! at maturity via cap/floor/par rate). This module provides unified types
//! designed for all three product types, with only IUL implemented now.
//!
//! The `BucketVariant` enum (not trait objects) ensures `PolicyState` remains
//! `Serialize`/`Deserialize`-compatible.

use actuarial_math::error::{ActuarialError, ActuarialResult};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

// ============================================================================
// Bucket Kind
// ============================================================================

/// Discriminant for bucket types without carrying data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BucketKind {
    FixedHolding,
    IndexSegment,
    NewMoneyRate,
    // Future: SubAccount (VUL), PortfolioRate
}

// ============================================================================
// Fixed Holding Bucket
// ============================================================================

/// A fixed holding bucket that credits a declared rate.
///
/// Premium flows into this bucket first. After a configurable delay,
/// funds transfer to index segments on buy-in dates.
///
/// The `credited_rate_annual` is the current declared rate from the fund
/// information (inforce extract). The product config defines the guaranteed
/// minimum; the engine credits `max(declared, guaranteed)`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FixedHoldingBucket {
    pub value: f64,
    /// Current declared credited rate (annual). This is fund-level operational
    /// data — it changes periodically and may differ across policies on the
    /// same product (e.g., vintage-based new money rates).
    pub credited_rate_annual: f64,
}

impl FixedHoldingBucket {
    /// Charge deduction priority — deducted first in FixedFirst strategy.
    pub const CHARGE_PRIORITY: u32 = 50;

    /// Effective monthly credited rate applied by `credit_monthly` for this bucket.
    pub fn effective_monthly_rate(&self, assumptions: &BucketAssumptions) -> f64 {
        if assumptions.guaranteed_basis {
            return assumptions.guaranteed_rate_monthly;
        }
        let declared_monthly = if self.credited_rate_annual == 0.0 {
            0.0
        } else {
            actuarial_math::interest::monthly_equivalent(self.credited_rate_annual)
        };
        declared_monthly.max(assumptions.guaranteed_rate_monthly)
    }
}

// ============================================================================
// New Money Rate Bucket
// ============================================================================

/// A time-limited fixed-rate bucket for vintage-based new money rate deposits.
///
/// Traditional UL products often credit a declared rate for a guaranteed
/// duration on each deposit (e.g., 4.25% for 12 months). When the rate
/// period expires, the bucket's value rolls into the general fixed account
/// at the portfolio rate.
///
/// The rate is operational data from the inforce extract — it changes by
/// deposit vintage and is not a product-level constant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewMoneyRateBucket {
    pub value: f64,
    /// Declared credited rate (annual) for this deposit's guarantee period.
    pub credited_rate_annual: f64,
    /// Policy month when the deposit was made.
    pub deposit_month: u32,
    /// Number of months the declared rate is guaranteed.
    pub guarantee_months: u32,
    /// Policy month at which this bucket expires (`deposit_month + guarantee_months`).
    /// After expiration, the value rolls into the general fixed account.
    pub expiration_month: u32,
    /// Whether the bucket has already been rolled into the fixed account.
    pub rolled: bool,
}

impl NewMoneyRateBucket {
    /// Charge deduction priority — between fixed holding and index segments.
    pub const CHARGE_PRIORITY: u32 = 75;

    /// Whether this bucket has expired and needs to roll into the fixed account.
    pub fn is_expired(&self, month: u32) -> bool {
        month >= self.expiration_month && !self.rolled
    }
}

/// Per-month configuration for **dynamic general-account new-money crediting**
/// (new-money-crediting Slice 2): a premium received this month starts a vintage
/// cohort crediting `rate_annual` (the prevailing new-money rate), locked for
/// `guarantee_months`, then rolling to the portfolio (fixed) holding at expiry.
///
/// `rate_annual` is the *current month's* new-money rate — the ALM refreshes it
/// each month from the product's new-money [`CreditedRateStrategy`]
/// (Slice 3); `guarantee_months` is the product-level guarantee period. `None`
/// on the assumptions ⇒ no new-money crediting (premiums land in the single
/// account / fixed holding as today).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NewMoneyCrediting {
    /// This month's new-money rate (annual), locked into cohorts deposited now.
    pub rate_annual: f64,
    /// Months the locked rate is guaranteed before rolling to portfolio.
    pub guarantee_months: u32,
}

// ============================================================================
// Index Segment Bucket
// ============================================================================

/// How the eligible value (base for index crediting) is determined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum EligibleValueMethod {
    /// Eligible value = deposit amount at segment creation.
    /// Simple point-in-time method — charges during the term don't reduce the base.
    #[default]
    DepositAmount,
    /// Eligible value = average of monthly AV readings during the segment term.
    /// Each month's segment value (after charges) is recorded, and the average
    /// is used at maturity. This means charges during the term reduce the
    /// crediting base. Used by PIMCO-style Annual Point-to-Point riders.
    AverageMonthly,
}

/// An index-linked segment with cap/floor/participation rate mechanics.
///
/// During the term, `current_value` tracks the segment's value (reduced by
/// charges). At maturity, the index return is applied with cap/floor/par
/// constraints to the eligible value, which depends on the
/// `eligible_value_method`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexSegmentBucket {
    /// Unique identifier for this segment.
    pub segment_id: String,
    /// Amount deposited when the segment was created.
    pub deposit_value: f64,
    /// Current value — tracks segment value during term, updated at maturity.
    pub current_value: f64,
    /// Policy month when the deposit was made.
    pub deposit_month: u32,
    /// Segment term length in months (e.g., 12).
    pub term_months: u32,
    /// Policy month at which the segment matures (`deposit_month + term_months`).
    pub maturity_month: u32,
    /// Maximum credited return for the term (e.g., 0.10 = 10%).
    pub cap: f64,
    /// Participation rate applied to the raw index return (e.g., 1.0 = 100%).
    pub par_rate: f64,
    /// Minimum credited return for the term (e.g., 0.0 = 0% floor).
    pub floor: f64,
    /// Index identifier (e.g., "SP500").
    pub index_id: String,
    /// Whether the segment has been settled at maturity.
    pub settled: bool,
    /// How the eligible value (crediting base) is determined.
    #[serde(default)]
    pub eligible_value_method: EligibleValueMethod,
    /// Monthly value readings for AverageMonthly eligible value calculation.
    /// Each entry is the segment's value on a monthly deduction day.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub monthly_readings: Vec<f64>,
}

impl IndexSegmentBucket {
    /// Charge deduction priority — deducted after fixed holding.
    pub const CHARGE_PRIORITY: u32 = 150;

    /// Whether the segment has reached maturity and has not yet been settled.
    pub fn is_matured(&self, month: u32) -> bool {
        month >= self.maturity_month && !self.settled
    }

    /// Record the current value as a monthly reading for eligible value
    /// averaging. Call once per month during the segment term.
    /// No-op for `DepositAmount` method.
    pub fn record_monthly_reading(&mut self) {
        if self.eligible_value_method == EligibleValueMethod::AverageMonthly && !self.settled {
            self.monthly_readings.push(self.current_value);
        }
    }

    /// Compute the eligible value (base for index crediting).
    fn eligible_value(&self) -> f64 {
        match self.eligible_value_method {
            EligibleValueMethod::DepositAmount => self.deposit_value,
            EligibleValueMethod::AverageMonthly => {
                if self.monthly_readings.is_empty() {
                    self.deposit_value // fallback if no readings
                } else {
                    let sum: f64 = self.monthly_readings.iter().sum();
                    sum / self.monthly_readings.len() as f64
                }
            }
        }
    }

    /// Process maturity: apply index return with cap/floor/par rate.
    ///
    /// The index credit is applied to the **eligible value**, which depends
    /// on the `eligible_value_method`:
    /// - `DepositAmount`: credit base = original deposit
    /// - `AverageMonthly`: credit base = average of monthly readings
    ///
    /// Returns `Ok(Some(current_value))` if the segment matured this call,
    /// `Ok(None)` if not yet mature or already settled, or `Err` if index
    /// assumptions were configured but the series is missing `self.index_id`,
    /// ends before `self.maturity_month`, or contains non-finite returns.
    pub fn process_maturity(
        &mut self,
        month: u32,
        assumptions: &BucketAssumptions,
    ) -> ActuarialResult<Option<f64>> {
        if !self.is_matured(month) {
            return Ok(None);
        }

        // On the guaranteed basis (FR-7), segments always credit their floor
        // without reading index return series.
        let index_return = if assumptions.guaranteed_basis {
            0.0
        } else if let Some(series) = assumptions.index_monthly.get(&self.index_id) {
            // The index over this segment's own window, from the monthly series.
            let mut growth = 1.0;
            for m in (self.deposit_month + 1)..=self.maturity_month {
                let idx = m.saturating_sub(1) as usize;
                let r = *series.get(idx).ok_or_else(|| {
                    ActuarialError::MissingData(format!(
                        "Index segment '{}' (index_id='{}') matured at month {} \
                         (window {}..={}), but monthly return series only has {} entries",
                        self.segment_id,
                        self.index_id,
                        month,
                        self.deposit_month + 1,
                        self.maturity_month,
                        series.len()
                    ))
                })?;
                if !r.is_finite() {
                    return Err(ActuarialError::Validation(format!(
                        "Index segment '{}' (index_id='{}') encountered non-finite monthly return {} at month {}",
                        self.segment_id, self.index_id, r, m
                    )));
                }
                growth *= 1.0 + r;
            }
            growth - 1.0
        } else if let Some(&r) = assumptions.index_returns.get(&self.index_id) {
            if !r.is_finite() {
                return Err(ActuarialError::Validation(format!(
                    "Index segment '{}' (index_id='{}') encountered non-finite index return {} at month {}",
                    self.segment_id, self.index_id, r, month
                )));
            }
            r
        } else if !assumptions.index_assumptions_configured
            && assumptions.index_monthly.is_empty()
            && assumptions.index_returns.is_empty()
        {
            // FR-5: no index return series configured at all → R = 0 (credits floor).
            0.0
        } else {
            return Err(ActuarialError::MissingData(format!(
                "Index segment '{}' matured at month {} with index_id '{}', \
                 which is missing from the configured index return assumptions",
                self.segment_id, month, self.index_id
            )));
        };

        let eligible = self.eligible_value();
        let raw = self.par_rate * index_return;
        let credit = eligible * raw.clamp(self.floor, self.cap);
        // Final value = current segment value + index credit on eligible value
        self.current_value += credit;
        self.settled = true;
        Ok(Some(self.current_value))
    }
}

// ============================================================================
// Bucket Variant (enum-based dispatch)
// ============================================================================

/// Concrete storage for each bucket type.
///
/// Enum-based (not trait objects) for Serde compatibility with `PolicyState`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BucketVariant {
    FixedHolding(FixedHoldingBucket),
    IndexSegment(IndexSegmentBucket),
    NewMoneyRate(NewMoneyRateBucket),
    // Future: SubAccount(VulSubAccountBucket),
    // Future: PortfolioRate(PortfolioRateBucket),
}

impl BucketVariant {
    /// Bucket identifier for reporting.
    pub fn bucket_id(&self) -> &str {
        match self {
            BucketVariant::FixedHolding(_) => "fixed_holding",
            BucketVariant::IndexSegment(s) => &s.segment_id,
            BucketVariant::NewMoneyRate(_) => "new_money_rate",
        }
    }

    /// Current bucket value.
    pub fn value(&self) -> f64 {
        match self {
            BucketVariant::FixedHolding(b) => b.value,
            BucketVariant::IndexSegment(s) => s.current_value,
            BucketVariant::NewMoneyRate(b) => b.value,
        }
    }

    /// Set the bucket value directly.
    pub fn set_value(&mut self, v: f64) {
        match self {
            BucketVariant::FixedHolding(b) => b.value = v,
            BucketVariant::IndexSegment(s) => s.current_value = v,
            BucketVariant::NewMoneyRate(b) => b.value = v,
        }
    }

    /// Credit interest for this month. Returns the interest amount credited.
    ///
    /// For fixed holding and new money rate buckets, credits `max(declared_rate, guaranteed_rate)`.
    /// For index segments, returns 0 (value is locked during the term).
    pub fn credit_monthly(&mut self, _month: u32, assumptions: &BucketAssumptions) -> f64 {
        match self {
            BucketVariant::FixedHolding(b) => {
                let effective_rate = b.effective_monthly_rate(assumptions);
                let interest = (b.value * effective_rate).max(0.0);
                b.value += interest;
                interest
            }
            BucketVariant::NewMoneyRate(b) => {
                if b.rolled {
                    return 0.0;
                }
                let declared_monthly = if b.credited_rate_annual == 0.0 {
                    0.0
                } else {
                    actuarial_math::interest::monthly_equivalent(b.credited_rate_annual)
                };
                let effective_rate = declared_monthly.max(assumptions.guaranteed_rate_monthly);
                let interest = (b.value * effective_rate).max(0.0);
                b.value += interest;
                interest
            }
            // Index segments earn zero during term — value is locked at deposit_value.
            BucketVariant::IndexSegment(_) => 0.0,
        }
    }

    /// Whether this bucket has matured/expired.
    ///
    /// For index segments: maturity when term ends.
    /// For new money rate: expiration when guarantee period ends.
    pub fn is_matured(&self, month: u32) -> bool {
        match self {
            BucketVariant::FixedHolding(_) => false,
            BucketVariant::IndexSegment(s) => s.is_matured(month),
            BucketVariant::NewMoneyRate(b) => b.is_expired(month),
        }
    }

    /// Process maturity/expiration if applicable.
    ///
    /// For index segments: applies index return with cap/floor/par.
    /// For new money rate: marks as rolled (caller moves value to fixed account).
    /// Returns the bucket's value at maturity, or `Ok(None)` if not yet mature.
    pub fn process_maturity(
        &mut self,
        month: u32,
        assumptions: &BucketAssumptions,
    ) -> ActuarialResult<Option<f64>> {
        match self {
            BucketVariant::FixedHolding(_) => Ok(None),
            BucketVariant::IndexSegment(s) => s.process_maturity(month, assumptions),
            BucketVariant::NewMoneyRate(b) => {
                if !b.is_expired(month) {
                    return Ok(None);
                }
                b.rolled = true;
                Ok(Some(b.value))
            }
        }
    }

    /// Whether this bucket has settled/rolled and no longer participates in
    /// crediting, charges, or maturities.
    #[inline]
    pub fn is_dead(&self) -> bool {
        match self {
            BucketVariant::FixedHolding(_) => false,
            BucketVariant::IndexSegment(s) => s.settled,
            BucketVariant::NewMoneyRate(b) => b.rolled,
        }
    }

    /// The kind discriminant.
    pub fn kind(&self) -> BucketKind {
        match self {
            BucketVariant::FixedHolding(_) => BucketKind::FixedHolding,
            BucketVariant::IndexSegment(_) => BucketKind::IndexSegment,
            BucketVariant::NewMoneyRate(_) => BucketKind::NewMoneyRate,
        }
    }

    /// Charge deduction priority (lower = deducted first).
    pub fn charge_priority(&self) -> u32 {
        match self {
            BucketVariant::FixedHolding(_) => FixedHoldingBucket::CHARGE_PRIORITY,
            BucketVariant::IndexSegment(_) => IndexSegmentBucket::CHARGE_PRIORITY,
            BucketVariant::NewMoneyRate(_) => NewMoneyRateBucket::CHARGE_PRIORITY,
        }
    }

    /// Deposit vintage (policy month the bucket's money was placed), the sort key
    /// for the [`Fifo`](ChargeDeductionStrategy::Fifo) /
    /// [`Lifo`](ChargeDeductionStrategy::Lifo) charge strategies.
    ///
    /// Dated sub-accounts (index segments and new-money-rate deposits) return
    /// their `deposit_month`. The persistent `FixedHolding` general account has
    /// no deposit date and returns `None`; FIFO/LIFO treat that as vintage 0 (the
    /// oldest money) — see [`ChargeDeductionStrategy::deduct`].
    pub fn deposit_month(&self) -> Option<u32> {
        match self {
            BucketVariant::FixedHolding(_) => None,
            BucketVariant::IndexSegment(s) => Some(s.deposit_month),
            BucketVariant::NewMoneyRate(b) => Some(b.deposit_month),
        }
    }
}

// ============================================================================
// Bucket Assumptions
// ============================================================================

/// Per-period assumptions used by bucket crediting and maturity logic.
#[derive(Debug, Clone, Default)]
pub struct BucketAssumptions {
    /// Guaranteed minimum credited rate (monthly), from the product config.
    /// The engine credits `max(bucket.declared_rate, guaranteed_rate)`.
    pub guaranteed_rate_monthly: f64,
    /// Per-index period return for segments maturing this period.
    /// Key = index_id, value = total return over the segment term.
    pub index_returns: HashMap<String, f64>,
    /// Per-index **monthly** returns by policy month (1-based; entry `m - 1`
    /// is the return over policy month `m`). A maturing segment compounds
    /// its own window from this, so one series serves every term
    /// (spec/iul-indexed-crediting FR-5). Wins over `index_returns` when the
    /// index is present.
    pub index_monthly: HashMap<String, Arc<Vec<f64>>>,
    /// The projection runs on the guaranteed basis: the fixed holding
    /// credits the guaranteed rate alone, not `max(declared, guaranteed)`
    /// (spec/iul-indexed-crediting FR-7). A new-money bucket keeps its
    /// declared rate either way — that rate is a contractual guarantee for
    /// the deposit's period.
    pub guaranteed_basis: bool,
    /// Whether index return assumptions were explicitly configured on this run.
    /// When `true`, a maturing segment whose `index_id` is absent or whose
    /// series ends before maturity fails loudly instead of defaulting to `0.0`.
    pub index_assumptions_configured: bool,
}

// ============================================================================
// Index Assumptions (series-level, for building per-period BucketAssumptions)
// ============================================================================

/// Series-level index return assumptions for an IUL projection.
///
/// Stores per-index return series (scenario data). The engine calls
/// `for_month()` to build the index portion of `BucketAssumptions` for
/// each period; the guaranteed rate is filled in separately from the
/// product config.
#[derive(Debug, Clone, Default)]
pub struct IndexAssumptions<'a> {
    /// Per-index return series. Key = index_id.
    /// Value = slice of returns indexed by policy month (0-indexed).
    pub returns_by_index: HashMap<String, &'a [f64]>,
    /// Per-index monthly returns by policy month (see
    /// `BucketAssumptions::index_monthly`).
    pub monthly_by_index: HashMap<String, Arc<Vec<f64>>>,
}

impl<'a> IndexAssumptions<'a> {
    /// Build per-period `BucketAssumptions` from the series for a given policy month.
    ///
    /// Policy month is 1-indexed; the return at index `policy_month - 1` is used.
    /// The caller must set `guaranteed_rate_monthly` on the result (from the product config).
    pub fn for_month(&self, policy_month: u32) -> BucketAssumptions {
        let idx = policy_month.saturating_sub(1) as usize;
        let index_returns = if self.returns_by_index.is_empty() {
            HashMap::new()
        } else {
            let mut m = HashMap::with_capacity(self.returns_by_index.len());
            for (id, series) in &self.returns_by_index {
                if let Some(&ret) = series.get(idx) {
                    m.insert(id.clone(), ret);
                }
            }
            m
        };
        let index_monthly = if self.monthly_by_index.is_empty() {
            HashMap::new()
        } else {
            self.monthly_by_index.clone()
        };
        BucketAssumptions {
            guaranteed_rate_monthly: 0.0, // caller fills from product config
            index_returns,
            index_monthly,
            guaranteed_basis: false,
            index_assumptions_configured: !self.returns_by_index.is_empty()
                || !self.monthly_by_index.is_empty(),
        }
    }
}

// ============================================================================
// Charge Deduction Strategy
// ============================================================================

/// How charges are deducted across buckets.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub enum ChargeDeductionStrategy {
    /// Proportional to bucket values (simple — shortfall absorbed evenly).
    #[default]
    ProRata,
    /// Fixed/holding buckets first, overflow to index segments.
    FixedFirst,
    /// By `charge_priority()` ascending.
    Ordered,
    /// First-in-first-out by deposit vintage: oldest money charged first.
    /// Drains buckets in ascending `deposit_month()` order; the persistent
    /// `FixedHolding` general account (no deposit date) sorts as vintage 0
    /// (oldest), so it is charged first, then oldest → newest dated segments.
    Fifo,
    /// Last-in-first-out by deposit vintage: newest money charged first.
    /// Drains buckets in descending `deposit_month()` order; the persistent
    /// `FixedHolding` general account sorts as vintage 0 (oldest), so it is
    /// charged last, after newest → oldest dated segments. Note: in-term index
    /// segments are charged ahead of the general account (the opposite of
    /// `FixedFirst`) — that is what LIFO means.
    Lifo,
}

impl ChargeDeductionStrategy {
    /// Deduct a charge across buckets. Returns the amount actually deducted.
    ///
    /// Buckets can go to zero but not negative. If total bucket values are
    /// less than the charge, the shortfall is returned as un-deducted
    /// (actual deducted = charge - shortfall).
    pub fn deduct(&self, buckets: &mut [BucketVariant], charge: f64) -> f64 {
        if charge <= 0.0 || buckets.is_empty() {
            return 0.0;
        }

        match self {
            ChargeDeductionStrategy::ProRata => {
                let total: f64 = buckets.iter().map(|b| b.value().max(0.0)).sum();
                if total <= 0.0 {
                    return 0.0;
                }
                let ratio = (charge / total).min(1.0);
                let mut deducted = 0.0;
                for bucket in buckets.iter_mut() {
                    let v = bucket.value().max(0.0);
                    let amt = v * ratio;
                    bucket.set_value(bucket.value() - amt);
                    deducted += amt;
                }
                deducted
            }
            ChargeDeductionStrategy::FixedFirst => {
                let mut remaining = charge;

                // First pass: fixed holding buckets
                for bucket in buckets.iter_mut() {
                    if remaining <= 0.0 {
                        break;
                    }
                    if bucket.kind() == BucketKind::FixedHolding {
                        let available = bucket.value().max(0.0);
                        let amt = available.min(remaining);
                        bucket.set_value(bucket.value() - amt);
                        remaining -= amt;
                    }
                }

                // Second pass: everything else
                for bucket in buckets.iter_mut() {
                    if remaining <= 0.0 {
                        break;
                    }
                    if bucket.kind() != BucketKind::FixedHolding {
                        let available = bucket.value().max(0.0);
                        let amt = available.min(remaining);
                        bucket.set_value(bucket.value() - amt);
                        remaining -= amt;
                    }
                }

                charge - remaining
            }
            ChargeDeductionStrategy::Ordered => {
                // Zero-allocation 3-pass priority walk matching ascending
                // `charge_priority()` order (FixedHolding=50, NewMoneyRate=75,
                // IndexSegment=150) while preserving Vec position tie-breaking.
                const PRIORITIES: [u32; 3] = [
                    FixedHoldingBucket::CHARGE_PRIORITY,
                    NewMoneyRateBucket::CHARGE_PRIORITY,
                    IndexSegmentBucket::CHARGE_PRIORITY,
                ];
                let mut remaining = charge;
                for &prio in &PRIORITIES {
                    if remaining <= 0.0 {
                        break;
                    }
                    for bucket in buckets.iter_mut() {
                        if remaining <= 0.0 {
                            break;
                        }
                        if bucket.charge_priority() == prio {
                            let available = bucket.value().max(0.0);
                            if available > 0.0 {
                                let amt = available.min(remaining);
                                bucket.set_value(bucket.value() - amt);
                                remaining -= amt;
                            }
                        }
                    }
                }

                charge - remaining
            }
            ChargeDeductionStrategy::Fifo | ChargeDeductionStrategy::Lifo => {
                // Drain buckets by deposit vintage. FixedHolding (no deposit
                // date) sorts as vintage 0 (oldest): charged first under FIFO,
                // last under LIFO. A *stable* sort keeps same-vintage buckets in
                // insertion order, so same-month deposits (and fixed-vs-same-month
                // segments) tiebreak by Vec position — matching `Ordered`. Only
                // live buckets are sorted (matured segments persist as zeroed
                // entries in an append-only Vec), bounding cost to active vintages.
                let ascending = matches!(self, ChargeDeductionStrategy::Fifo);
                // Zero-allocation stack path for policies with <= 32 live buckets
                // (covers standard 12- and 24-month IUL ladders without per-month heap allocs).
                const STACK_CAP: usize = 32;
                let mut stack_buf = [0usize; STACK_CAP];
                let mut heap_buf: Vec<usize> = Vec::new();
                let mut count = 0usize;
                for (i, b) in buckets.iter().enumerate() {
                    if b.value() > 0.0 {
                        if count < STACK_CAP && heap_buf.is_empty() {
                            stack_buf[count] = i;
                            count += 1;
                        } else {
                            if heap_buf.is_empty() {
                                heap_buf.reserve(buckets.len());
                                heap_buf.extend_from_slice(&stack_buf[..count]);
                            }
                            heap_buf.push(i);
                        }
                    }
                }
                let indices: &mut [usize] = if heap_buf.is_empty() {
                    &mut stack_buf[..count]
                } else {
                    &mut heap_buf
                };
                indices.sort_by(|&a, &b| {
                    let ka = buckets[a].deposit_month().unwrap_or(0);
                    let kb = buckets[b].deposit_month().unwrap_or(0);
                    if ascending { ka.cmp(&kb) } else { kb.cmp(&ka) }
                });

                let mut remaining = charge;
                for &i in indices.iter() {
                    if remaining <= 0.0 {
                        break;
                    }
                    let available = buckets[i].value().max(0.0);
                    let amt = available.min(remaining);
                    buckets[i].set_value(buckets[i].value() - amt);
                    remaining -= amt;
                }

                charge - remaining
            }
        }
    }
}

// ============================================================================
// Index Segment Config
// ============================================================================

/// Configuration for creating new index segments from the holding bucket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexSegmentConfig {
    /// Segment term length in months (e.g., 12).
    pub term_months: u32,
    /// Cap rate for the segment.
    pub cap: f64,
    /// Participation rate.
    pub par_rate: f64,
    /// Floor rate.
    pub floor: f64,
    /// Index identifier (e.g., "SP500").
    pub index_id: String,
    /// Months premium sits in holding before transferring to a new segment.
    pub buy_in_delay_months: u32,
    /// How the eligible value for index crediting is determined.
    #[serde(default)]
    pub eligible_value_method: EligibleValueMethod,
}

// ============================================================================
// Bucketed Account Value
// ============================================================================

/// Container managing multiple fund buckets with a charge deduction strategy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BucketedAccountValue {
    buckets: Vec<BucketVariant>,
    pub charge_strategy: ChargeDeductionStrategy,
    pub segment_config: Option<IndexSegmentConfig>,
    /// The product's declared strategies with their share of every sweep
    /// (spec/iul-indexed-crediting FR-3). When non-empty a sweep buys one
    /// segment per entry; `segment_config` is the single-strategy in-force
    /// form and is used only when this is empty.
    #[serde(default)]
    pub segment_configs: Vec<(IndexSegmentConfig, f64)>,
    /// Next segment ID counter for generating unique segment IDs.
    next_segment_id: u32,
    /// Tracks pending buy-in: (deposit_month, amount). Funds sit in holding
    /// for `buy_in_delay_months` before creating a segment.
    #[serde(default)]
    pending_buy_ins: Vec<(u32, f64)>,
    /// Number of settled/rolled buckets evicted after maturity.
    #[serde(default)]
    settled_count: u32,
    /// Small stack ring cache mapping `annual_rate.to_bits() -> monthly_rate`
    /// (`(1 + r)^(1/12) - 1`) to avoid repeating `powf(1/12)` every month for
    /// `FixedHolding` and `NewMoneyRate` buckets.
    #[serde(skip)]
    rate_cache: [(u64, f64); 8],
    #[serde(skip)]
    rate_cache_len: u8,
    #[serde(skip)]
    rate_cache_next: u8,
}

impl BucketedAccountValue {
    /// Create a new bucketed account value container.
    pub fn new(strategy: ChargeDeductionStrategy) -> Self {
        Self {
            buckets: Vec::new(),
            charge_strategy: strategy,
            segment_config: None,
            segment_configs: Vec::new(),
            next_segment_id: 1,
            pending_buy_ins: Vec::new(),
            settled_count: 0,
            rate_cache: [(0, 0.0); 8],
            rate_cache_len: 0,
            rate_cache_next: 0,
        }
    }

    #[inline]
    fn lookup_cached_monthly(&self, annual: f64) -> Option<f64> {
        if annual == 0.0 {
            return Some(0.0);
        }
        let bits = annual.to_bits();
        let len = self.rate_cache_len as usize;
        for &(k, v) in &self.rate_cache[..len] {
            if k == bits {
                return Some(v);
            }
        }
        None
    }

    #[inline]
    fn cache_rate_pair(&mut self, annual: f64, monthly: f64) {
        if annual == 0.0 {
            return;
        }
        let bits = annual.to_bits();
        let len = self.rate_cache_len as usize;
        for entry in &mut self.rate_cache[..len] {
            if entry.0 == bits {
                entry.1 = monthly;
                return;
            }
        }
        let slot = self.rate_cache_next as usize;
        self.rate_cache[slot] = (bits, monthly);
        self.rate_cache_next = ((slot + 1) & 7) as u8;
        if self.rate_cache_len < 8 {
            self.rate_cache_len += 1;
        }
    }

    #[inline]
    fn annual_to_monthly_cached(&mut self, annual: f64) -> f64 {
        if let Some(monthly) = self.lookup_cached_monthly(annual) {
            return monthly;
        }
        let monthly = actuarial_math::interest::monthly_equivalent(annual);
        self.cache_rate_pair(annual, monthly);
        monthly
    }

    /// Number of buckets that have matured/rolled and been evicted.
    pub fn settled_count(&self) -> u32 {
        self.settled_count
    }

    /// A new-business ladder for an IUL product (spec/iul-indexed-crediting
    /// FR-2): one fixed holding at `opening_value` with the declared rate,
    /// the product's strategies as the sweep targets.
    pub fn for_product(
        holding_rate_annual: f64,
        charge_strategy: ChargeDeductionStrategy,
        strategies: &[(IndexSegmentConfig, f64)],
        opening_value: f64,
    ) -> Self {
        let mut av = Self::new(charge_strategy);
        av.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
            value: opening_value,
            credited_rate_annual: holding_rate_annual,
        }));
        av.segment_configs = strategies.to_vec();
        av
    }

    /// Replace the sweep targets with the product's strategies (an in-force
    /// extract supplies the starting buckets; the product decides future
    /// sweeps).
    pub fn set_strategies(&mut self, strategies: &[(IndexSegmentConfig, f64)]) {
        self.segment_configs = strategies.to_vec();
    }

    /// Whether sweeps have somewhere to go.
    fn has_sweep_targets(&self) -> bool {
        !self.segment_configs.is_empty() || self.segment_config.is_some()
    }

    /// Add a bucket to the container.
    pub fn add_bucket(&mut self, bucket: BucketVariant) {
        self.buckets.push(bucket);
    }

    /// Total value across all buckets.
    pub fn total_value(&self) -> f64 {
        self.buckets.iter().map(|b| b.value()).sum()
    }

    /// Set every fixed-holding bucket's declared rate (annual). Used by the
    /// general-account new-money path so the **portfolio** (rolled) pool tracks
    /// the per-month portfolio credited rate rather than a frozen rate — call
    /// before [`Self::credit_all`]. (Index/new-money cohorts keep their own
    /// locked rates; only fixed holdings are touched.)
    pub fn set_fixed_holding_rate(&mut self, rate_annual: f64) {
        for bucket in &mut self.buckets {
            if let BucketVariant::FixedHolding(b) = bucket {
                b.credited_rate_annual = rate_annual;
            }
        }
    }

    /// Set every fixed-holding bucket's declared rate (annual) and seed the
    /// annual→monthly rate cache with `rate_monthly`. Keeps stored bucket state
    /// unconditionally up to date (for loans, inner-loop snapshots, and trace)
    /// without paying a `powf(1/12)` round-trip.
    pub fn set_fixed_holding_rate_with_monthly(&mut self, rate_annual: f64, rate_monthly: f64) {
        self.set_fixed_holding_rate(rate_annual);
        self.cache_rate_pair(rate_annual, rate_monthly);
    }

    /// Effective monthly credited rate applied to the first `FixedHolding` bucket
    /// during `CreditInterest`. Returns `None` if no `FixedHolding` bucket exists.
    pub fn effective_fixed_holding_rate(&self, assumptions: &BucketAssumptions) -> Option<f64> {
        self.buckets.iter().find_map(|b| match b {
            BucketVariant::FixedHolding(fh) => {
                if assumptions.guaranteed_basis {
                    return Some(assumptions.guaranteed_rate_monthly);
                }
                let declared_monthly = self
                    .lookup_cached_monthly(fh.credited_rate_annual)
                    .unwrap_or_else(|| {
                        if fh.credited_rate_annual == 0.0 {
                            0.0
                        } else {
                            actuarial_math::interest::monthly_equivalent(fh.credited_rate_annual)
                        }
                    });
                Some(declared_monthly.max(assumptions.guaranteed_rate_monthly))
            }
            _ => None,
        })
    }

    /// Credit all buckets for the given month. Returns total interest credited.
    pub fn credit_all(&mut self, month: u32, assumptions: &BucketAssumptions) -> f64 {
        self.credit_all_with_fixed_rate(month, assumptions, None)
    }

    /// Credit all buckets for the given month, optionally supplying a
    /// precomputed monthly credited rate for `FixedHolding` buckets (avoiding
    /// `powi(12)` → `powf(1/12)` round-trips on the new-money path) and using
    /// the cached annual→monthly rate table for `FixedHolding`/`NewMoneyRate`.
    pub fn credit_all_with_fixed_rate(
        &mut self,
        _month: u32,
        assumptions: &BucketAssumptions,
        fixed_holding_monthly_override: Option<f64>,
    ) -> f64 {
        let mut total = 0.0;
        for i in 0..self.buckets.len() {
            let interest = match &self.buckets[i] {
                BucketVariant::FixedHolding(b) => {
                    let effective_rate = if assumptions.guaranteed_basis {
                        assumptions.guaranteed_rate_monthly
                    } else {
                        let declared_monthly = match fixed_holding_monthly_override {
                            Some(m) => m,
                            None => self.annual_to_monthly_cached(b.credited_rate_annual),
                        };
                        declared_monthly.max(assumptions.guaranteed_rate_monthly)
                    };
                    let val = self.buckets[i].value();
                    let amt = (val * effective_rate).max(0.0);
                    if let BucketVariant::FixedHolding(bm) = &mut self.buckets[i] {
                        bm.value += amt;
                    }
                    amt
                }
                BucketVariant::NewMoneyRate(b) => {
                    if b.rolled {
                        0.0
                    } else {
                        let declared_monthly =
                            self.annual_to_monthly_cached(b.credited_rate_annual);
                        let effective_rate =
                            declared_monthly.max(assumptions.guaranteed_rate_monthly);
                        let val = self.buckets[i].value();
                        let amt = (val * effective_rate).max(0.0);
                        if let BucketVariant::NewMoneyRate(bm) = &mut self.buckets[i] {
                            bm.value += amt;
                        }
                        amt
                    }
                }
                BucketVariant::IndexSegment(_) => 0.0,
            };
            total += interest;
        }
        total
    }

    /// Deduct a charge using the configured strategy. Returns amount deducted.
    pub fn deduct_charge(&mut self, charge: f64) -> f64 {
        self.charge_strategy.deduct(&mut self.buckets, charge)
    }

    /// Apply a premium — routes to the FixedHolding bucket.
    ///
    /// If `segment_config` is set, also records a pending buy-in for later
    /// transfer to an index segment.
    pub fn apply_premium(&mut self, premium: f64) {
        // Find the first fixed holding bucket and add premium
        for bucket in &mut self.buckets {
            if let BucketVariant::FixedHolding(b) = bucket {
                b.value += premium;
                break;
            }
        }
    }

    /// Apply a policy-loan interest spread differential (`delta`) to the
    /// `FixedHolding` general-account pool without letting any bucket go
    /// negative. When `delta < 0` exceeds the `FixedHolding` balance, the
    /// remainder is drained via `deduct_charge` and any uncollected balance
    /// is added to `bucket_deficit`.
    pub fn apply_loan_spread_differential(&mut self, delta: f64, bucket_deficit: &mut f64) {
        if delta == 0.0 {
            return;
        }
        if delta > 0.0 {
            let repay = delta.min(*bucket_deficit);
            *bucket_deficit -= repay;
            let remaining = delta - repay;
            if remaining > 0.0 {
                for bucket in &mut self.buckets {
                    if let BucketVariant::FixedHolding(b) = bucket {
                        b.value += remaining;
                        return;
                    }
                }
                self.buckets
                    .push(BucketVariant::FixedHolding(FixedHoldingBucket {
                        value: remaining,
                        credited_rate_annual: 0.0,
                    }));
            }
        } else {
            let mut needed = -delta;
            for bucket in &mut self.buckets {
                if let BucketVariant::FixedHolding(b) = bucket {
                    let take = needed.min(b.value);
                    b.value -= take;
                    needed -= take;
                    break;
                }
            }
            if needed > 0.0 {
                let collected = self.deduct_charge(needed);
                *bucket_deficit += needed - collected;
            }
        }
    }

    /// Deposit `amount` as a fresh **new-money vintage cohort** that credits the
    /// (locked) `rate_annual` for `guarantee_months`, after which
    /// [`Self::process_maturities`] rolls its value into the fixed (portfolio)
    /// holding (new-money-crediting Slice 1).
    ///
    /// This is the dynamic general-account new-money path: a premium received
    /// this month starts its own cohort at the prevailing new-money rate rather
    /// than landing in the single portfolio pool. No-op for a non-positive
    /// amount.
    pub fn deposit_new_money(
        &mut self,
        amount: f64,
        rate_annual: f64,
        deposit_month: u32,
        guarantee_months: u32,
    ) {
        if amount <= 0.0 {
            return;
        }
        self.add_bucket(BucketVariant::NewMoneyRate(NewMoneyRateBucket {
            value: amount,
            credited_rate_annual: rate_annual,
            deposit_month,
            guarantee_months,
            expiration_month: deposit_month + guarantee_months,
            rolled: false,
        }));
    }

    /// Record that premium deposited in this month should be eligible for
    /// buy-in after the configured delay.
    pub fn record_pending_buy_in(&mut self, policy_month: u32, amount: f64) {
        if amount > 0.0 {
            self.pending_buy_ins.push((policy_month, amount));
        }
    }

    /// Record monthly AV readings for all active index segments.
    /// Call once per month before processing maturities.
    pub fn record_segment_readings(&mut self) {
        for bucket in &mut self.buckets {
            if let BucketVariant::IndexSegment(seg) = bucket {
                seg.record_monthly_reading();
            }
        }
    }

    /// Process matured segments: apply index crediting, move matured value
    /// back to the holding bucket, and evict settled/rolled buckets so
    /// `self.buckets` stays bounded to live holdings. Returns total matured value.
    pub fn process_maturities(
        &mut self,
        month: u32,
        assumptions: &BucketAssumptions,
    ) -> ActuarialResult<f64> {
        let mut matured_total = 0.0;
        let mut matured_count = 0u32;

        // Collect matured values
        for bucket in &mut self.buckets {
            if let Some(matured_value) = bucket.process_maturity(month, assumptions)? {
                matured_total += matured_value;
                matured_count += 1;
            }
        }

        // Move matured value to holding bucket
        if matured_total > 0.0 {
            for bucket in &mut self.buckets {
                if let BucketVariant::FixedHolding(b) = bucket {
                    b.value += matured_total;
                    break;
                }
            }
            // Matured money re-buys on the next sweep (FR-3), like a premium.
            if self.has_sweep_targets() {
                self.pending_buy_ins.push((month, matured_total));
            }
        }

        // Evict settled segments and rolled new-money cohorts so `self.buckets`
        // does not grow unboundedly with dead O(T) entries across long horizons.
        if matured_count > 0 {
            self.settled_count += matured_count;
            self.buckets.retain(|b| !b.is_dead());
        }

        Ok(matured_total)
    }

    /// Process buy-ins: transfer holding funds to new index segments after
    /// the configured buy-in delay.
    pub fn process_buy_ins(&mut self, current_month: u32) {
        if self.pending_buy_ins.is_empty() {
            return;
        }
        // Determine buy-in delay without cloning `segment_configs`.
        let delay = if let Some((first, _)) = self.segment_configs.first() {
            first.buy_in_delay_months
        } else if let Some(c) = &self.segment_config {
            c.buy_in_delay_months
        } else {
            return;
        };

        // Accumulate mature buy-ins in place without allocating a temporary `Vec`.
        let mut transfer_total = 0.0;
        self.pending_buy_ins.retain(|&(deposit_month, amount)| {
            if current_month >= deposit_month + delay {
                transfer_total += amount;
                false
            } else {
                true
            }
        });

        if transfer_total <= 0.0 {
            return;
        }

        // Deduct from holding bucket
        let mut actually_transferred = 0.0;
        for bucket in &mut self.buckets {
            if let BucketVariant::FixedHolding(b) = bucket {
                let available = b.value.max(0.0);
                let amt = available.min(transfer_total);
                b.value -= amt;
                actually_transferred = amt;
                break;
            }
        }

        if actually_transferred <= 0.0 {
            return;
        }

        // One segment per strategy by allocation; the residue goes to the
        // last so the sweep is exact. Disjoint field borrows avoid cloning
        // `self.segment_configs`.
        if !self.segment_configs.is_empty() {
            let n = self.segment_configs.len();
            let mut left = actually_transferred;
            for (i, (config, share)) in self.segment_configs.iter().enumerate() {
                let amt = if i + 1 == n {
                    left
                } else {
                    (actually_transferred * share).min(left)
                };
                left -= amt;
                if amt <= 0.0 {
                    continue;
                }
                let seg_id = format!("seg_{}", self.next_segment_id);
                self.next_segment_id += 1;
                self.buckets
                    .push(BucketVariant::IndexSegment(IndexSegmentBucket {
                        segment_id: seg_id,
                        deposit_value: amt,
                        current_value: amt,
                        deposit_month: current_month,
                        term_months: config.term_months,
                        maturity_month: current_month + config.term_months,
                        cap: config.cap,
                        par_rate: config.par_rate,
                        floor: config.floor,
                        index_id: config.index_id.clone(),
                        settled: false,
                        eligible_value_method: config.eligible_value_method,
                        monthly_readings: Vec::new(),
                    }));
            }
        } else if let Some(config) = &self.segment_config {
            let seg_id = format!("seg_{}", self.next_segment_id);
            self.next_segment_id += 1;
            self.buckets
                .push(BucketVariant::IndexSegment(IndexSegmentBucket {
                    segment_id: seg_id,
                    deposit_value: actually_transferred,
                    current_value: actually_transferred,
                    deposit_month: current_month,
                    term_months: config.term_months,
                    maturity_month: current_month + config.term_months,
                    cap: config.cap,
                    par_rate: config.par_rate,
                    floor: config.floor,
                    index_id: config.index_id.clone(),
                    settled: false,
                    eligible_value_method: config.eligible_value_method,
                    monthly_readings: Vec::new(),
                }));
        }
    }

    /// Clone for inner loop snapshot, stripping any dead settled/rolled
    /// buckets (e.g. historical settled entries loaded from an inforce CSV).
    pub fn for_inner_loop(&self) -> Self {
        if !self.buckets.iter().any(BucketVariant::is_dead) {
            return self.clone();
        }
        Self {
            buckets: self
                .buckets
                .iter()
                .filter(|b| !b.is_dead())
                .cloned()
                .collect(),
            charge_strategy: self.charge_strategy.clone(),
            segment_config: self.segment_config.clone(),
            segment_configs: self.segment_configs.clone(),
            next_segment_id: self.next_segment_id,
            pending_buy_ins: self.pending_buy_ins.clone(),
            settled_count: self.settled_count,
            rate_cache: self.rate_cache,
            rate_cache_len: self.rate_cache_len,
            rate_cache_next: self.rate_cache_next,
        }
    }

    /// Read-only access to the underlying buckets for reporting.
    pub fn buckets(&self) -> &[BucketVariant] {
        &self.buckets
    }

    /// Pre-`MATH-5.1` unoptimized buy-in sweep (without the `pending_buy_ins.is_empty()`
    /// fast-return guard) for 0-ULP equivalence verification in tests.
    #[cfg(test)]
    pub(crate) fn process_buy_ins_unoptimized_ref(&mut self, current_month: u32) {
        let configs: Vec<(IndexSegmentConfig, f64)> = if !self.segment_configs.is_empty() {
            self.segment_configs.clone()
        } else if let Some(c) = &self.segment_config {
            vec![(c.clone(), 1.0)]
        } else {
            return;
        };
        let delay = configs[0].0.buy_in_delay_months;

        let mut transfer_total = 0.0;
        let mut remaining = Vec::new();

        for (deposit_month, amount) in self.pending_buy_ins.drain(..) {
            if current_month >= deposit_month + delay {
                transfer_total += amount;
            } else {
                remaining.push((deposit_month, amount));
            }
        }
        self.pending_buy_ins = remaining;

        if transfer_total <= 0.0 {
            return;
        }

        let mut actually_transferred = 0.0;
        for bucket in &mut self.buckets {
            if let BucketVariant::FixedHolding(b) = bucket {
                let available = b.value.max(0.0);
                let amt = available.min(transfer_total);
                b.value -= amt;
                actually_transferred = amt;
                break;
            }
        }

        if actually_transferred <= 0.0 {
            return;
        }

        let n = configs.len();
        let mut left = actually_transferred;
        for (i, (config, share)) in configs.iter().enumerate() {
            let amt = if i + 1 == n {
                left
            } else {
                (actually_transferred * share).min(left)
            };
            left -= amt;
            if amt <= 0.0 {
                continue;
            }
            let seg_id = format!("seg_{}", self.next_segment_id);
            self.next_segment_id += 1;
            self.buckets
                .push(BucketVariant::IndexSegment(IndexSegmentBucket {
                    segment_id: seg_id,
                    deposit_value: amt,
                    current_value: amt,
                    deposit_month: current_month,
                    term_months: config.term_months,
                    maturity_month: current_month + config.term_months,
                    cap: config.cap,
                    par_rate: config.par_rate,
                    floor: config.floor,
                    index_id: config.index_id.clone(),
                    settled: false,
                    eligible_value_method: config.eligible_value_method,
                    monthly_readings: Vec::new(),
                }));
        }
    }
}

// ============================================================================
// Bucket Period Detail (optional reporting)
// ============================================================================

/// Per-bucket detail for a single projection period.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BucketPeriodDetail {
    /// Bucket identifier.
    pub bucket_id: String,
    /// Bucket kind.
    pub kind: String,
    /// Beginning of period value.
    pub bom_value: f64,
    /// End of period value.
    pub eom_value: f64,
    /// Interest credited this period.
    pub interest_credited: f64,
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn make_holding(value: f64) -> BucketVariant {
        BucketVariant::FixedHolding(FixedHoldingBucket {
            value,
            credited_rate_annual: 0.0,
        })
    }

    fn make_holding_with_rate(value: f64, rate_annual: f64) -> BucketVariant {
        BucketVariant::FixedHolding(FixedHoldingBucket {
            value,
            credited_rate_annual: rate_annual,
        })
    }

    #[expect(clippy::too_many_arguments)] // test helper mirroring IndexSegmentBucket fields
    fn make_segment(
        id: &str,
        deposit: f64,
        deposit_month: u32,
        term_months: u32,
        cap: f64,
        floor: f64,
        par_rate: f64,
        index_id: &str,
    ) -> BucketVariant {
        BucketVariant::IndexSegment(IndexSegmentBucket {
            segment_id: id.to_string(),
            deposit_value: deposit,
            current_value: deposit,
            deposit_month,
            term_months,
            maturity_month: deposit_month + term_months,
            cap,
            par_rate,
            floor,
            index_id: index_id.to_string(),
            settled: false,
            eligible_value_method: EligibleValueMethod::default(),
            monthly_readings: Vec::new(),
        })
    }

    #[test]
    fn fixed_holding_credits_monthly() {
        // Declared rate 2.4% annual → ~0.198% monthly
        let mut bucket = make_holding_with_rate(10_000.0, 0.024);
        let assumptions = BucketAssumptions::default(); // guaranteed = 0

        let interest = bucket.credit_monthly(1, &assumptions);
        let expected_monthly = (1.024_f64).powf(1.0 / 12.0) - 1.0;
        let expected_interest = 10_000.0 * expected_monthly;
        assert!(
            (interest - expected_interest).abs() < 0.01,
            "interest={interest}, expected={expected_interest}"
        );
        assert!((bucket.value() - (10_000.0 + expected_interest)).abs() < 0.01);
    }

    #[test]
    fn fixed_holding_guaranteed_floor_applies() {
        // Declared rate 2%, guaranteed 4% → engine should credit at 4%
        let mut bucket = make_holding_with_rate(10_000.0, 0.02);
        let guaranteed_monthly = (1.04_f64).powf(1.0 / 12.0) - 1.0;
        let assumptions = BucketAssumptions {
            guaranteed_rate_monthly: guaranteed_monthly,
            ..Default::default()
        };

        let interest = bucket.credit_monthly(1, &assumptions);
        let expected = 10_000.0 * guaranteed_monthly;
        assert!(
            (interest - expected).abs() < 0.01,
            "Should use guaranteed rate: interest={interest}, expected={expected}"
        );
    }

    #[test]
    fn fixed_holding_declared_beats_guaranteed() {
        // Declared rate 5%, guaranteed 3% → engine should credit at 5%
        let mut bucket = make_holding_with_rate(10_000.0, 0.05);
        let guaranteed_monthly = (1.03_f64).powf(1.0 / 12.0) - 1.0;
        let assumptions = BucketAssumptions {
            guaranteed_rate_monthly: guaranteed_monthly,
            ..Default::default()
        };

        let interest = bucket.credit_monthly(1, &assumptions);
        let declared_monthly = (1.05_f64).powf(1.0 / 12.0) - 1.0;
        let expected = 10_000.0 * declared_monthly;
        assert!(
            (interest - expected).abs() < 0.01,
            "Should use declared rate: interest={interest}, expected={expected}"
        );
    }

    #[test]
    fn index_segment_no_credit_during_term() {
        let mut bucket = make_segment("seg_1", 5_000.0, 1, 12, 0.10, 0.0, 1.0, "SP500");
        let assumptions = BucketAssumptions::default();

        // During term: zero interest, value stays at deposit
        let interest = bucket.credit_monthly(6, &assumptions);
        assert_eq!(interest, 0.0);
        assert_eq!(bucket.value(), 5_000.0);

        // Not yet matured at month 6
        assert!(!bucket.is_matured(6));
    }

    #[test]
    fn index_segment_maturity_credit() {
        let mut bucket = make_segment("seg_1", 10_000.0, 1, 12, 0.10, 0.0, 1.0, "SP500");
        let mut assumptions = BucketAssumptions::default();
        assumptions.index_returns.insert("SP500".to_string(), 0.08); // 8% return

        assert!(bucket.is_matured(13));

        let matured = bucket.process_maturity(13, &assumptions).unwrap();
        assert!(matured.is_some());
        let val = matured.unwrap();
        // credit = 10000 * min(0.10, max(0.0, 1.0 * 0.08)) = 10000 * 0.08 = 800
        assert!((val - 10_800.0).abs() < 0.01);
    }

    #[test]
    fn index_segment_floor_protection() {
        let mut bucket = make_segment("seg_1", 10_000.0, 1, 12, 0.10, 0.0, 1.0, "SP500");
        let mut assumptions = BucketAssumptions::default();
        assumptions.index_returns.insert("SP500".to_string(), -0.15); // -15% return

        let matured = bucket.process_maturity(13, &assumptions).unwrap().unwrap();
        // floor = 0.0, so credit = 10000 * max(0.0, -0.15) = 0
        assert!((matured - 10_000.0).abs() < 0.01);
    }

    #[test]
    fn index_segment_cap_binding() {
        let mut bucket = make_segment("seg_1", 10_000.0, 1, 12, 0.10, 0.0, 1.0, "SP500");
        let mut assumptions = BucketAssumptions::default();
        assumptions.index_returns.insert("SP500".to_string(), 0.25); // 25% return

        let matured = bucket.process_maturity(13, &assumptions).unwrap().unwrap();
        // cap = 0.10, so credit = 10000 * min(0.10, 0.25) = 1000
        assert!((matured - 11_000.0).abs() < 0.01);
    }

    #[test]
    fn charge_deduction_pro_rata() {
        let mut buckets = vec![make_holding(6_000.0), make_holding(4_000.0)];

        let strategy = ChargeDeductionStrategy::ProRata;
        let deducted = strategy.deduct(&mut buckets, 1_000.0);

        assert!((deducted - 1_000.0).abs() < 0.01);
        // 6000/10000 * 1000 = 600 deducted from first
        assert!((buckets[0].value() - 5_400.0).abs() < 0.01);
        // 4000/10000 * 1000 = 400 deducted from second
        assert!((buckets[1].value() - 3_600.0).abs() < 0.01);
    }

    #[test]
    fn charge_deduction_fixed_first() {
        let mut buckets = vec![
            make_holding(500.0),
            make_segment("seg_1", 3_000.0, 1, 12, 0.10, 0.0, 1.0, "SP500"),
        ];

        let strategy = ChargeDeductionStrategy::FixedFirst;
        let deducted = strategy.deduct(&mut buckets, 700.0);

        assert!((deducted - 700.0).abs() < 0.01);
        // Fixed holding drained first: 500 → 0, remaining 200 from segment
        assert!((buckets[0].value() - 0.0).abs() < 0.01);
        assert!((buckets[1].value() - 2_800.0).abs() < 0.01);
    }

    #[test]
    fn charge_deduction_ordered() {
        let mut buckets = vec![
            make_segment("seg_1", 2_000.0, 1, 12, 0.10, 0.0, 1.0, "SP500"), // priority 150
            make_holding(3_000.0),                                          // priority 50
        ];

        let strategy = ChargeDeductionStrategy::Ordered;
        let deducted = strategy.deduct(&mut buckets, 3_500.0);

        assert!((deducted - 3_500.0).abs() < 0.01);
        // Priority 50 (holding at index 1) deducted first: 3000 → 0
        // Then priority 150 (segment at index 0): 2000 → 1500
        assert!((buckets[1].value() - 0.0).abs() < 0.01);
        assert!((buckets[0].value() - 1_500.0).abs() < 0.01);
    }

    fn make_new_money(value: f64, deposit_month: u32) -> BucketVariant {
        BucketVariant::NewMoneyRate(NewMoneyRateBucket {
            value,
            credited_rate_annual: 0.0,
            deposit_month,
            guarantee_months: 12,
            expiration_month: deposit_month + 12,
            rolled: false,
        })
    }

    #[test]
    fn charge_deduction_fifo_oldest_first() {
        // Fixed holding is vintage 0 (oldest) → charged first, then oldest →
        // newest dated segments.
        let mut buckets = vec![
            make_holding(1_000.0),                                         // vintage 0
            make_segment("old", 2_000.0, 3, 12, 0.10, 0.0, 1.0, "SP500"),  // vintage 3
            make_segment("new", 2_000.0, 10, 12, 0.10, 0.0, 1.0, "SP500"), // vintage 10
        ];

        let deducted = ChargeDeductionStrategy::Fifo.deduct(&mut buckets, 2_500.0);

        assert!((deducted - 2_500.0).abs() < 0.01);
        assert!(
            (buckets[0].value() - 0.0).abs() < 0.01,
            "fixed (v0) drained first"
        );
        // fixed 1000 + 1500 from the oldest segment = 2500; oldest 2000 → 500.
        assert!(
            (buckets[1].value() - 500.0).abs() < 0.01,
            "oldest segment partially drained"
        );
        assert!(
            (buckets[2].value() - 2_000.0).abs() < 0.01,
            "newest segment untouched"
        );
    }

    #[test]
    fn charge_deduction_lifo_newest_first() {
        // Newest → oldest dated segments, then the fixed holding (vintage 0) last.
        let mut buckets = vec![
            make_holding(1_000.0),                                         // vintage 0
            make_segment("old", 2_000.0, 3, 12, 0.10, 0.0, 1.0, "SP500"),  // vintage 3
            make_segment("new", 2_000.0, 10, 12, 0.10, 0.0, 1.0, "SP500"), // vintage 10
        ];

        let deducted = ChargeDeductionStrategy::Lifo.deduct(&mut buckets, 2_500.0);

        assert!((deducted - 2_500.0).abs() < 0.01);
        assert!(
            (buckets[2].value() - 0.0).abs() < 0.01,
            "newest segment drained first"
        );
        assert!(
            (buckets[1].value() - 1_500.0).abs() < 0.01,
            "older segment partially drained"
        );
        assert!(
            (buckets[0].value() - 1_000.0).abs() < 0.01,
            "fixed (v0) charged last, untouched"
        );
    }

    #[test]
    fn charge_deduction_fifo_orders_new_money_by_vintage() {
        // NewMoneyRate is a dated vintage like an index segment (just a different
        // crediting mechanism), so it sorts by deposit_month between the fixed
        // holding (v0) and a later segment (v8).
        let mut buckets = vec![
            make_segment("seg_late", 1_000.0, 8, 12, 0.10, 0.0, 1.0, "SP500"), // vintage 8
            make_new_money(1_000.0, 2),                                        // vintage 2
            make_holding(1_000.0),                                             // vintage 0
        ];

        let deducted = ChargeDeductionStrategy::Fifo.deduct(&mut buckets, 1_500.0);

        assert!((deducted - 1_500.0).abs() < 0.01);
        assert!((buckets[2].value() - 0.0).abs() < 0.01, "fixed (v0) first");
        assert!(
            (buckets[1].value() - 500.0).abs() < 0.01,
            "new-money (v2) next, partial"
        );
        assert!(
            (buckets[0].value() - 1_000.0).abs() < 0.01,
            "segment (v8) untouched"
        );
    }

    #[test]
    fn charge_deduction_fifo_skips_zeroed_and_ties_keep_insertion_order() {
        // A matured (zeroed) bucket persists in the append-only Vec; it must be
        // skipped even though its vintage is the oldest. Same-vintage live buckets
        // tiebreak by insertion order (stable sort).
        let mut buckets = vec![
            make_segment("matured", 0.0, 1, 12, 0.10, 0.0, 1.0, "SP500"), // v1 but value 0
            make_segment("a", 1_000.0, 5, 12, 0.10, 0.0, 1.0, "SP500"),   // v5, index 1
            make_segment("b", 1_000.0, 5, 12, 0.10, 0.0, 1.0, "SP500"),   // v5, index 2
        ];

        let deducted = ChargeDeductionStrategy::Fifo.deduct(&mut buckets, 1_500.0);

        assert!((deducted - 1_500.0).abs() < 0.01);
        assert!(
            (buckets[0].value() - 0.0).abs() < 0.01,
            "zeroed bucket skipped, stays 0"
        );
        assert!(
            (buckets[1].value() - 0.0).abs() < 0.01,
            "first same-vintage bucket drained"
        );
        assert!(
            (buckets[2].value() - 500.0).abs() < 0.01,
            "second same-vintage bucket partial"
        );
    }

    #[test]
    fn charge_strategy_serde_roundtrip_fifo_lifo() {
        use serde::{Deserialize, Serialize};
        #[derive(Serialize, Deserialize)]
        struct Wrap {
            strategy: ChargeDeductionStrategy,
        }
        // TOML spelling is the PascalCase variant name (no rename_all on the enum).
        let f: Wrap = toml::from_str(r#"strategy = "Fifo""#).expect("parse Fifo");
        assert_matches!(f.strategy, ChargeDeductionStrategy::Fifo);
        let l: Wrap = toml::from_str(r#"strategy = "Lifo""#).expect("parse Lifo");
        assert_matches!(l.strategy, ChargeDeductionStrategy::Lifo);
        let out = toml::to_string(&Wrap {
            strategy: ChargeDeductionStrategy::Lifo,
        })
        .expect("serialize");
        assert!(out.contains("\"Lifo\""), "serialized: {out}");
    }

    #[test]
    fn bucketed_av_total_value() {
        let mut bav = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
        bav.add_bucket(make_holding(5_000.0));
        bav.add_bucket(make_segment(
            "seg_1", 3_000.0, 1, 12, 0.10, 0.0, 1.0, "SP500",
        ));

        assert!((bav.total_value() - 8_000.0).abs() < 0.01);
    }

    #[test]
    fn apply_premium_routes_to_holding() {
        let mut bav = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
        bav.add_bucket(make_holding(1_000.0));
        bav.add_bucket(make_segment(
            "seg_1", 2_000.0, 1, 12, 0.10, 0.0, 1.0, "SP500",
        ));

        bav.apply_premium(500.0);

        assert!((bav.total_value() - 3_500.0).abs() < 0.01);
        // Premium went to holding bucket
        assert!((bav.buckets()[0].value() - 1_500.0).abs() < 0.01);
        // Segment unchanged
        assert!((bav.buckets()[1].value() - 2_000.0).abs() < 0.01);
    }

    #[test]
    fn maturity_redistributes_to_holding() {
        let mut bav = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
        bav.add_bucket(make_holding(1_000.0));
        bav.add_bucket(make_segment(
            "seg_1", 5_000.0, 1, 12, 0.10, 0.0, 1.0, "SP500",
        ));

        let mut assumptions = BucketAssumptions::default();
        assumptions.index_returns.insert("SP500".to_string(), 0.05); // 5% return

        let matured = bav.process_maturities(13, &assumptions).unwrap();
        // Matured value = 5000 + 5000*0.05 = 5250
        assert!((matured - 5_250.0).abs() < 0.01);
        // Holding = 1000 + 5250 = 6250
        assert!((bav.buckets()[0].value() - 6_250.0).abs() < 0.01);
        // Settled segment evicted so bucket list stays bounded to live holdings
        assert_eq!(bav.buckets().len(), 1);
        assert_eq!(bav.settled_count(), 1);
    }

    #[test]
    fn buy_in_creates_new_segment() {
        let mut bav = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
        bav.segment_config = Some(IndexSegmentConfig {
            term_months: 12,
            cap: 0.10,
            par_rate: 1.0,
            floor: 0.0,
            index_id: "SP500".to_string(),
            buy_in_delay_months: 1,
            eligible_value_method: EligibleValueMethod::default(),
        });
        bav.add_bucket(make_holding(5_000.0));

        // Record that 3000 of premium arrived in month 1
        bav.record_pending_buy_in(1, 3_000.0);

        // Month 1: buy-in delay not met yet (need month >= 1 + 1 = 2)
        bav.process_buy_ins(1);
        assert_eq!(bav.buckets().len(), 1); // No new segment yet

        // Month 2: delay met
        bav.process_buy_ins(2);
        assert_eq!(bav.buckets().len(), 2); // New segment created

        // Holding = 5000 - 3000 = 2000
        assert!((bav.buckets()[0].value() - 2_000.0).abs() < 0.01);
        // New segment = 3000
        assert!((bav.buckets()[1].value() - 3_000.0).abs() < 0.01);
        assert_eq!(bav.buckets()[1].bucket_id(), "seg_1");

        if let BucketVariant::IndexSegment(ref s) = bav.buckets()[1] {
            assert_eq!(s.deposit_month, 2);
            assert_eq!(s.maturity_month, 14);
            assert_eq!(s.index_id, "SP500");
        } else {
            panic!("Expected IndexSegment");
        }
    }

    #[test]
    fn index_assumptions_for_month() {
        let returns = vec![0.01, 0.02, 0.03, 0.04];
        let assumptions = IndexAssumptions {
            monthly_by_index: HashMap::new(),
            returns_by_index: {
                let mut m = HashMap::new();
                m.insert("SP500".to_string(), returns.as_slice());
                m
            },
        };

        let ba = assumptions.for_month(1);
        assert!((ba.index_returns["SP500"] - 0.01).abs() < 1e-10);

        let ba3 = assumptions.for_month(3);
        assert!((ba3.index_returns["SP500"] - 0.03).abs() < 1e-10);

        // guaranteed_rate_monthly defaults to 0.0 — caller fills from product
        assert_eq!(ba.guaranteed_rate_monthly, 0.0);
    }

    #[test]
    fn test_eligible_value_deposit_amount() {
        // Default method: eligible value = deposit amount
        let mut seg = IndexSegmentBucket {
            segment_id: "test".to_string(),
            deposit_value: 10_000.0,
            current_value: 10_000.0,
            deposit_month: 1,
            term_months: 12,
            maturity_month: 13,
            cap: 1.0,
            par_rate: 0.90,
            floor: 0.0,
            index_id: "SP500".to_string(),
            settled: false,
            eligible_value_method: EligibleValueMethod::DepositAmount,
            monthly_readings: Vec::new(),
        };

        // Simulate charges reducing current_value during the term
        seg.current_value = 9_000.0; // charges ate $1000

        // At maturity with 10% index return:
        // eligible = deposit = 10000, credit = 10000 * 0.90 * 0.10 = 900
        // final = current_value + credit = 9000 + 900 = 9900
        let mut assumptions = BucketAssumptions::default();
        assumptions.index_returns.insert("SP500".to_string(), 0.10);

        let result = seg.process_maturity(13, &assumptions).unwrap();
        assert!(result.is_some());
        assert!(
            (result.unwrap() - 9900.0).abs() < 0.01,
            "Deposit method: 9000 + 900 = 9900, got {}",
            result.unwrap()
        );
    }

    #[test]
    fn test_eligible_value_average_monthly() {
        // Average method: eligible value = average of monthly readings
        let mut seg = IndexSegmentBucket {
            segment_id: "test_avg".to_string(),
            deposit_value: 10_000.0,
            current_value: 10_000.0,
            deposit_month: 1,
            term_months: 12,
            maturity_month: 13,
            cap: 1.0,
            par_rate: 0.90,
            floor: 0.0,
            index_id: "SP500".to_string(),
            settled: false,
            eligible_value_method: EligibleValueMethod::AverageMonthly,
            monthly_readings: Vec::new(),
        };

        // Simulate 12 months of readings declining due to charges
        // Starting at 10000, losing ~100/month
        for month_val in (9100..=10000).rev().step_by(100) {
            seg.current_value = month_val as f64;
            seg.record_monthly_reading();
        }
        // Readings: 10000, 9900, 9800, ..., 9100 (10 readings from the step_by)
        // Actually let me be precise
        assert_eq!(seg.monthly_readings.len(), 10);

        // Average of 10000, 9900, 9800, ..., 9100 = (10000+9100)/2 = 9550
        let expected_avg: f64 =
            seg.monthly_readings.iter().sum::<f64>() / seg.monthly_readings.len() as f64;

        // Set current_value to last reading for maturity
        seg.current_value = 9100.0;

        // At maturity with 10% index return:
        // eligible = average ≈ 9550, credit = 9550 * 0.90 * 0.10 = 859.50
        // final = current_value + credit = 9100 + 859.50 = 9959.50
        let mut assumptions = BucketAssumptions::default();
        assumptions.index_returns.insert("SP500".to_string(), 0.10);

        let result = seg.process_maturity(13, &assumptions).unwrap();
        assert!(result.is_some());
        let expected_credit = expected_avg * 0.90 * 0.10;
        let expected_final = 9100.0 + expected_credit;
        assert!(
            (result.unwrap() - expected_final).abs() < 0.01,
            "Average method: expected {:.2}, got {:.2}",
            expected_final,
            result.unwrap()
        );
    }

    #[test]
    fn test_eligible_value_average_less_credit_than_deposit() {
        // When charges reduce segment value during the term, the average
        // eligible value is less than the deposit amount. So the average
        // method produces LESS index credit than the deposit method.
        let mut assumptions = BucketAssumptions::default();
        assumptions.index_returns.insert("SP500".to_string(), 0.10);

        // Deposit method — eligible = 10000 (ignores charge erosion)
        let mut seg_deposit = IndexSegmentBucket {
            segment_id: "deposit".to_string(),
            deposit_value: 10_000.0,
            current_value: 8_000.0, // charges reduced it
            deposit_month: 1,
            term_months: 12,
            maturity_month: 13,
            cap: 1.0,
            par_rate: 1.0,
            floor: 0.0,
            index_id: "SP500".to_string(),
            settled: false,
            eligible_value_method: EligibleValueMethod::DepositAmount,
            monthly_readings: Vec::new(),
        };
        // Deposit credit = 10000 * 1.0 * 0.10 = 1000

        // Average method — same setup with explicit readings
        let mut seg_avg = IndexSegmentBucket {
            segment_id: "average".to_string(),
            deposit_value: 10_000.0,
            current_value: 10_000.0,
            deposit_month: 1,
            term_months: 12,
            maturity_month: 13,
            cap: 1.0,
            par_rate: 1.0,
            floor: 0.0,
            index_id: "SP500".to_string(),
            settled: false,
            eligible_value_method: EligibleValueMethod::AverageMonthly,
            monthly_readings: Vec::new(),
        };

        // Simulate 12 months: value declines from 10000 to 8000
        for i in 0..12 {
            seg_avg.current_value = 10_000.0 - (i as f64 + 1.0) * (2000.0 / 12.0);
            seg_avg.record_monthly_reading();
        }
        // Average ≈ 9000, so credit = 9000 * 0.10 = 900
        // Set final current_value to match deposit segment
        seg_avg.current_value = 8_000.0;

        let deposit_credit = seg_deposit
            .process_maturity(13, &assumptions)
            .unwrap()
            .unwrap()
            - 8_000.0; // subtract pre-maturity value
        let avg_credit = seg_avg.process_maturity(13, &assumptions).unwrap().unwrap() - 8_000.0;

        assert!(
            deposit_credit > avg_credit,
            "Deposit credit ({:.2}) should exceed average credit ({:.2})",
            deposit_credit,
            avg_credit
        );
        // Deposit credits on 10000, average credits on ~9000
        assert!(
            (deposit_credit - 1_000.0).abs() < 1.0,
            "Deposit credit ≈ 1000"
        );
        assert!(avg_credit < 1_000.0, "Average credit should be < 1000");
    }

    // ---- new-money-crediting Slice 1: dynamic cohort lifecycle ----------

    #[test]
    fn new_money_cohort_deposits_credits_at_locked_rate_then_rolls() {
        // General-account-style: a fixed (portfolio) holding + dynamic new-money cohorts.
        let mut av = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
        av.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
            value: 0.0,
            credited_rate_annual: 0.03, // portfolio 3%
        }));
        // Deposit 1,000 of new money at month 1: 5% locked, 12-month guarantee.
        av.deposit_new_money(1_000.0, 0.05, 1, 12);

        let assumptions = BucketAssumptions {
            guaranteed_rate_monthly: 0.0,
            index_returns: HashMap::new(),
            index_monthly: HashMap::new(),
            guaranteed_basis: false,
            index_assumptions_configured: false,
        };

        // Month 2: the cohort credits the locked 5%, NOT the 3% portfolio rate.
        let credited = av.credit_all(2, &assumptions);
        let new_money_monthly = (1.05_f64).powf(1.0 / 12.0) - 1.0;
        assert!(
            (credited - 1_000.0 * new_money_monthly).abs() < 1e-6,
            "credited {credited}"
        );

        // Before expiry, the cohort does not roll.
        assert_eq!(av.process_maturities(6, &assumptions).unwrap(), 0.0);

        // At/after expiry (month 13) it rolls: value moves to the fixed holding and is
        // zeroed in the cohort (the roll-fix) — so the total is conserved (no double count).
        let total_before = av.total_value();
        let rolled = av.process_maturities(13, &assumptions).unwrap();
        assert!(
            rolled > 1_000.0,
            "rolled {rolled} includes the credited interest"
        );
        assert!(
            (av.total_value() - total_before).abs() < 1e-9,
            "total conserved across the roll: {} vs {total_before}",
            av.total_value()
        );

        // After the roll the value lives in the fixed holding and now credits the 3%
        // portfolio rate; the rolled cohort earns nothing.
        let after = av.credit_all(14, &assumptions);
        let portfolio_monthly = (1.03_f64).powf(1.0 / 12.0) - 1.0;
        assert!(
            (after - rolled * portfolio_monthly).abs() < 1e-6,
            "after-roll credit {after} should be portfolio-rate on the rolled value"
        );
    }

    #[test]
    fn deposit_new_money_ignores_nonpositive() {
        let mut av = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
        av.deposit_new_money(0.0, 0.05, 1, 12);
        av.deposit_new_money(-5.0, 0.05, 1, 12);
        assert!((av.total_value()).abs() < 1e-12);
    }

    // ── spec/iul-indexed-crediting: the multi-strategy ladder ──────────

    fn strategy(term_months: u32, cap: f64, par_rate: f64) -> IndexSegmentConfig {
        IndexSegmentConfig {
            term_months,
            cap,
            par_rate,
            floor: 0.0,
            index_id: "SP500".to_string(),
            buy_in_delay_months: 1,
            eligible_value_method: EligibleValueMethod::default(),
        }
    }

    fn two_strategy_ladder() -> BucketedAccountValue {
        BucketedAccountValue::for_product(
            0.025,
            ChargeDeductionStrategy::ProRata,
            &[
                (strategy(12, 0.085, 1.0), 0.6),
                (strategy(24, 1.0e9, 0.75), 0.4),
            ],
            0.0,
        )
    }

    fn segments(av: &BucketedAccountValue) -> Vec<&IndexSegmentBucket> {
        av.buckets()
            .iter()
            .filter_map(|b| match b {
                BucketVariant::IndexSegment(s) => Some(s),
                _ => None,
            })
            .collect()
    }

    fn monthly_series(r: f64, months: usize) -> BucketAssumptions {
        BucketAssumptions {
            guaranteed_rate_monthly: 0.0,
            index_returns: HashMap::new(),
            index_monthly: HashMap::from([("SP500".to_string(), Arc::new(vec![r; months]))]),
            guaranteed_basis: false,
            index_assumptions_configured: true,
        }
    }

    /// FR-3: one sweep buys one segment per strategy, split by allocation.
    #[test]
    fn sweep_buys_one_segment_per_strategy_by_allocation() {
        let mut av = two_strategy_ladder();
        av.apply_premium(1000.0);
        av.record_pending_buy_in(1, 1000.0);

        av.process_buy_ins(1);
        assert!(segments(&av).is_empty(), "the delay is one month");

        av.process_buy_ins(2);
        let segs = segments(&av);
        assert_eq!(segs.len(), 2);
        assert!((segs[0].deposit_value - 600.0).abs() < 1e-12);
        assert_eq!((segs[0].term_months, segs[0].maturity_month), (12, 14));
        assert!((segs[0].cap - 0.085).abs() < 1e-12);
        assert!((segs[1].deposit_value - 400.0).abs() < 1e-12);
        assert_eq!((segs[1].term_months, segs[1].maturity_month), (24, 26));
        assert!((segs[1].par_rate - 0.75).abs() < 1e-12);
        assert!(
            (av.total_value() - 1000.0).abs() < 1e-12,
            "the sweep is exact"
        );
    }

    /// FR-3: the rounding residue goes to the last strategy so the sweep is
    /// exact to the cent and beyond.
    #[test]
    fn sweep_residue_goes_to_the_last_strategy() {
        let third = 1.0 / 3.0;
        let mut av = BucketedAccountValue::for_product(
            0.025,
            ChargeDeductionStrategy::ProRata,
            &[
                (strategy(12, 0.085, 1.0), third),
                (strategy(12, 0.085, 1.0), third),
                (strategy(12, 0.085, 1.0), 1.0 - 2.0 * third),
            ],
            0.0,
        );
        av.apply_premium(100.0);
        av.record_pending_buy_in(1, 100.0);
        av.process_buy_ins(2);
        let segs = segments(&av);
        assert_eq!(segs.len(), 3);
        let swept: f64 = segs.iter().map(|s| s.deposit_value).sum();
        assert_eq!(swept, 100.0, "exact, not to a tolerance");
        assert_eq!(av.total_value(), 100.0);
    }

    /// FR-3: matured value returns to the holding and re-buys on the next
    /// sweep, one segment per strategy again.
    #[test]
    fn maturity_requeues_matured_value_for_the_next_sweep() {
        let mut av = two_strategy_ladder();
        av.apply_premium(1000.0);
        av.record_pending_buy_in(1, 1000.0);
        av.process_buy_ins(2);

        let ba = monthly_series(0.01, 40);
        assert_eq!(av.process_maturities(13, &ba).unwrap(), 0.0);
        let matured = av.process_maturities(14, &ba).unwrap();
        // 600 × min(0.085, 1.01^12 − 1) = 51.0
        assert!((matured - 651.0).abs() < 1e-9, "matured {matured}");
        assert!((av.total_value() - 1051.0).abs() < 1e-9);

        av.process_buy_ins(14);
        assert_eq!(
            segments(&av).iter().filter(|s| !s.settled).count(),
            1,
            "delay again"
        );
        av.process_buy_ins(15);
        let live: Vec<&IndexSegmentBucket> =
            segments(&av).into_iter().filter(|s| !s.settled).collect();
        assert_eq!(live.len(), 3);
        assert!((live[1].deposit_value - 0.6 * 651.0).abs() < 1e-9);
        assert_eq!(live[1].maturity_month, 27);
        assert!((live[2].deposit_value - 0.4 * 651.0).abs() < 1e-9);
        assert_eq!(live[2].maturity_month, 39);
        assert!((av.total_value() - 1051.0).abs() < 1e-9);
    }

    /// FR-5: the credit compounds the index's monthly returns over the
    /// segment's own window `(deposit, deposit + term]`, and only that window.
    #[test]
    fn maturity_compounds_the_monthly_series_over_the_segment_window() {
        let mut seg = IndexSegmentBucket {
            segment_id: "s".into(),
            deposit_value: 1000.0,
            current_value: 1000.0,
            deposit_month: 2,
            term_months: 12,
            maturity_month: 14,
            cap: 1.0e9,
            par_rate: 1.0,
            floor: -1.0,
            index_id: "SP500".into(),
            settled: false,
            eligible_value_method: EligibleValueMethod::default(),
            monthly_readings: Vec::new(),
        };
        // Month m returns m/1000: months 1, 2 and 15+ must not count.
        let series: Vec<f64> = (1..=40).map(|m| m as f64 / 1000.0).collect();
        let ba = BucketAssumptions {
            guaranteed_rate_monthly: 0.0,
            index_returns: HashMap::from([("SP500".to_string(), 9.0)]),
            index_monthly: HashMap::from([("SP500".to_string(), Arc::new(series))]),
            guaranteed_basis: false,
            index_assumptions_configured: true,
        };
        let want: f64 = (3..=14).map(|m| 1.0 + m as f64 / 1000.0).product::<f64>() - 1.0;
        let value = seg.process_maturity(14, &ba).unwrap().unwrap();
        assert!(
            (value - 1000.0 * (1.0 + want)).abs() < 1e-9,
            "value {value}"
        );
    }

    /// FR-6: with no monthly series for the index the per-maturity-month map
    /// still applies (the in-force extract path).
    #[test]
    fn maturity_falls_back_to_the_per_month_map_without_a_series() {
        let mut seg = IndexSegmentBucket {
            segment_id: "s".into(),
            deposit_value: 1000.0,
            current_value: 1000.0,
            deposit_month: 2,
            term_months: 12,
            maturity_month: 14,
            cap: 1.0e9,
            par_rate: 1.0,
            floor: 0.0,
            index_id: "SP500".into(),
            settled: false,
            eligible_value_method: EligibleValueMethod::default(),
            monthly_readings: Vec::new(),
        };
        let ba = BucketAssumptions {
            guaranteed_rate_monthly: 0.0,
            index_returns: HashMap::from([("SP500".to_string(), 0.05)]),
            index_monthly: HashMap::from([("NDX".to_string(), Arc::new(vec![0.5; 40]))]),
            guaranteed_basis: false,
            index_assumptions_configured: true,
        };
        assert!((seg.process_maturity(14, &ba).unwrap().unwrap() - 1050.0).abs() < 1e-9);
    }

    /// FR-7: on the guaranteed basis the holding credits the guaranteed rate
    /// alone; a new-money bucket keeps its declared (contractual) rate.
    #[test]
    fn guaranteed_basis_credits_the_holding_at_the_guaranteed_rate_only() {
        let mut av = two_strategy_ladder();
        av.apply_premium(1000.0);
        let g = (1.01_f64).powf(1.0 / 12.0) - 1.0;
        let mut ba = monthly_series(0.0, 1);
        ba.guaranteed_rate_monthly = g;
        ba.guaranteed_basis = true;
        let credited = av.credit_all(1, &ba);
        assert!((credited - 1000.0 * g).abs() < 1e-12, "credited {credited}");

        ba.guaranteed_basis = false;
        let m = (1.025_f64).powf(1.0 / 12.0) - 1.0;
        let credited = av.credit_all(2, &ba);
        assert!((credited - 1000.0 * (1.0 + g) * m).abs() < 1e-12);
    }

    /// Acceptance 5: extract buckets are the starting state; the product's
    /// strategies decide the next sweep.
    #[test]
    fn in_force_buckets_take_the_products_strategies_for_the_next_sweep() {
        // The extract: a holding, one live single-config segment, and the
        // loader's single config.
        let mut av = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
        av.segment_config = Some(strategy(12, 0.10, 1.0));
        av.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
            value: 500.0,
            credited_rate_annual: 0.02,
        }));
        av.add_bucket(BucketVariant::IndexSegment(IndexSegmentBucket {
            segment_id: "extract_1".into(),
            deposit_value: 2000.0,
            current_value: 2000.0,
            deposit_month: 8,
            term_months: 12,
            maturity_month: 20,
            cap: 0.10,
            par_rate: 1.0,
            floor: 0.0,
            index_id: "SP500".into(),
            settled: false,
            eligible_value_method: EligibleValueMethod::default(),
            monthly_readings: Vec::new(),
        }));
        av.set_strategies(&[
            (strategy(12, 0.085, 1.0), 0.6),
            (strategy(24, 1.0e9, 0.75), 0.4),
        ]);

        av.record_pending_buy_in(13, 500.0);
        av.process_buy_ins(14);
        let segs = segments(&av);
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].segment_id, "extract_1");
        assert!((segs[0].deposit_value - 2000.0).abs() < 1e-12, "untouched");
        assert!((segs[1].deposit_value - 300.0).abs() < 1e-12);
        assert!((segs[1].cap - 0.085).abs() < 1e-12);
        assert!((segs[2].deposit_value - 200.0).abs() < 1e-12);
        assert_eq!(segs[2].term_months, 24);
        assert!((av.total_value() - 2500.0).abs() < 1e-12);
    }

    #[test]
    fn process_maturity_errors_on_truncated_monthly_series() {
        let mut seg = make_segment("s_short", 10_000.0, 2, 12, 0.10, 0.0, 1.0, "SP500");
        // Window is months 3..=14, but series only covers 10 months.
        let ba = monthly_series(0.01, 10);
        let err = seg
            .process_maturity(14, &ba)
            .expect_err("truncated monthly return series must fail loudly");
        assert_matches!(err, ActuarialError::MissingData(_));
        assert!(
            !seg.is_dead(),
            "failed maturity must not mark segment settled"
        );
    }

    #[test]
    fn process_maturity_errors_on_missing_configured_index_id() {
        let mut seg = make_segment("s_missing", 10_000.0, 1, 12, 0.10, 0.0, 1.0, "SP500");
        let returns = vec![0.05; 24];
        let ia = IndexAssumptions {
            returns_by_index: HashMap::from([("NDX".to_string(), returns.as_slice())]),
            monthly_by_index: HashMap::new(),
        };
        let ba = ia.for_month(13);
        let err = seg
            .process_maturity(13, &ba)
            .expect_err("configured index assumptions missing segment's index_id must error");
        assert_matches!(err, ActuarialError::MissingData(_));
    }

    #[test]
    fn process_maturity_errors_on_non_finite_return() {
        let mut seg = make_segment("s_nan", 10_000.0, 1, 12, 0.10, 0.0, 1.0, "SP500");
        let mut series = vec![0.01; 15];
        series[5] = f64::NAN;
        let ba = BucketAssumptions {
            guaranteed_rate_monthly: 0.0,
            index_returns: HashMap::new(),
            index_monthly: HashMap::from([("SP500".to_string(), Arc::new(series))]),
            guaranteed_basis: false,
            index_assumptions_configured: true,
        };
        let err = seg
            .process_maturity(13, &ba)
            .expect_err("non-finite index return must fail loudly");
        assert_matches!(err, ActuarialError::Validation(_));
    }

    #[test]
    fn process_maturity_guaranteed_basis_credits_floor_without_series() {
        let mut seg = make_segment("s_guar", 10_000.0, 1, 12, 0.10, 0.01, 1.0, "SP500");
        let ba = BucketAssumptions {
            guaranteed_rate_monthly: 0.0,
            index_returns: HashMap::new(),
            index_monthly: HashMap::new(),
            guaranteed_basis: true,
            index_assumptions_configured: true,
        };
        let matured = seg
            .process_maturity(13, &ba)
            .expect("FR-7 guaranteed basis succeeds without index series")
            .expect("segment matured");
        assert!((matured - 10_100.0).abs() < 1e-9);
    }

    #[test]
    fn retired_prorata_with_fixed_spillover_is_rejected_in_toml() {
        #[derive(serde::Deserialize)]
        struct Wrap {
            #[allow(dead_code)]
            charge_deduction: crate::product_config::ChargeDeductionName,
        }
        let res: Result<Wrap, _> =
            toml::from_str(r#"charge_deduction = "pro_rata_with_fixed_spillover""#);
        assert!(
            res.is_err(),
            "retired no-op pro_rata_with_fixed_spillover must be rejected"
        );
    }

    #[test]
    fn fifo_lifo_heap_fallback_handles_more_than_32_live_buckets() {
        // 40 live segments (> 32 stack buffer threshold) with interleaved vintages.
        let make_buckets = || {
            let mut v = Vec::with_capacity(41);
            v.push(make_holding(100.0)); // vintage 0
            for m in (1..=40u32).rev() {
                v.push(make_segment(
                    &format!("seg_{m}"),
                    100.0,
                    m,
                    12,
                    0.10,
                    0.0,
                    1.0,
                    "SP500",
                ));
            }
            v
        };

        let mut fifo_b = make_buckets();
        let d_fifo = ChargeDeductionStrategy::Fifo.deduct(&mut fifo_b, 250.0);
        assert!((d_fifo - 250.0).abs() < 1e-9);
        // Drains FixedHolding (vintage 0, idx 0), seg_1 (idx 40), and half of seg_2 (idx 39).
        assert_eq!(fifo_b[0].value(), 0.0);
        assert_eq!(fifo_b[40].value(), 0.0);
        assert!((fifo_b[39].value() - 50.0).abs() < 1e-9);
        assert_eq!(fifo_b[1].value(), 100.0); // seg_40 untouched

        let mut lifo_b = make_buckets();
        let d_lifo = ChargeDeductionStrategy::Lifo.deduct(&mut lifo_b, 250.0);
        assert!((d_lifo - 250.0).abs() < 1e-9);
        // Drains seg_40 (idx 1), seg_39 (idx 2), and half of seg_38 (idx 3); FixedHolding untouched.
        assert_eq!(lifo_b[1].value(), 0.0);
        assert_eq!(lifo_b[2].value(), 0.0);
        assert!((lifo_b[3].value() - 50.0).abs() < 1e-9);
        assert_eq!(lifo_b[0].value(), 100.0);
    }
}
