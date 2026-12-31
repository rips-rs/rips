//! No-Lapse Guarantee types: premium funding, shadow accounts, CG buckets.

use serde::{Deserialize, Serialize};

use super::charges::Charge;
use super::product_config;
use super::types::CoiRateConvention;

/// Maximum number of shadow accounts supported in a single NLG spec.
///
/// This cap lets the engine store per-shadow resolved COI rates as a
/// fixed-size stack array on `CycleContext`, avoiding a per-cycle heap
/// allocation in `build_cycle_context`. Real-world GUL designs use 1–3
/// shadow accounts ("primary" + optional "secondary" + rare "tertiary");
/// 4 is generous headroom. Validated at product build time — exceeding
/// the cap is a configuration error.
pub const MAX_SHADOW_ACCOUNTS: usize = 4;

fn default_true() -> bool {
    true
}

// ============================================================================
// Universal Life Product
// ============================================================================

/// NLG mechanism type.
#[derive(Debug, Clone, Default)]
pub enum NlgType {
    /// Cumulative premium vs. required schedule.
    #[default]
    PremiumFunding,
    /// Parallel shadow account(s) with own charges/rates.
    ShadowAccount,
    /// Premium funding for early years, then shadow account.
    Hybrid {
        /// Use premium funding for policy years 1..=early_years.
        early_years: u32,
    },
}

/// Runtime specification for a single shadow account.
#[derive(Debug, Clone)]
pub struct ShadowAccountSpec {
    /// Human-readable name (e.g., "primary", "secondary").
    pub name: String,
    /// Shadow-specific charges (own fee schedule).
    pub charges: Vec<Charge>,
    /// Registry key for the shadow COI table.
    pub coi_table_name: String,
    /// COI rate convention for this shadow account.
    pub coi_rate_convention: CoiRateConvention,
    /// Duration-graded annual credited rates (index 0 = policy year 1).
    /// For years beyond the vector length, the last entry is used.
    pub credited_rate_schedule: Vec<f64>,
    /// Number of months shadow AV can remain negative before NLG fails.
    /// 0 = fail immediately (standard).
    pub grace_period_months: u32,
}

/// Per-shadow-account state that evolves through the projection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShadowAccountState {
    /// Current shadow account value.
    pub account_value: f64,
    /// Consecutive months the shadow AV has been negative (for grace period).
    pub consecutive_negative_months: u32,
    /// Whether this shadow account's test is currently passing.
    #[serde(default = "default_true")]
    pub passing: bool,
}

/// Runtime specification for a CG (Continuation Guarantee) 3-bucket system.
///
/// The CG is a coordinated 3-bucket shadow account where premium routing
/// and charge deduction follow a waterfall pattern. The NLG test is:
/// CG1 + CG2 + CG3 >= 0, evaluated at premium payment dates.
#[derive(Debug, Clone)]
pub struct CgBucketSpec {
    /// Monthly interest rate for CG1 (pre-converted from annual).
    pub cg1_rate_monthly: f64,
    /// Monthly interest rate for CG2.
    pub cg2_rate_monthly: f64,
    /// Monthly interest rate for CG3 (penalty bucket, typically lower).
    pub cg3_rate_monthly: f64,
    /// Monthly administration fee (flat dollar).
    pub monthly_admin_fee: f64,
    /// Monthly expense charge (flat dollar, duration-limited).
    pub monthly_expense_charge: f64,
    /// Policy years the monthly expense charge applies.
    pub expense_charge_duration_years: u32,
    /// Premium expense charge pct for premiums <= target.
    pub premium_expense_pct_to_target: f64,
    /// Premium expense charge pct for premiums > target.
    pub premium_expense_pct_over_target: f64,
    /// Death benefit discount factor for CG NAAR.
    pub db_discount_factor: f64,
    /// Annual policy fee (flat dollar), deducted via the CG waterfall once per
    /// policy year in the month specified by `annual_charge_month`. Set to 0.0
    /// to disable.
    pub annual_charge: f64,
    /// Month within the policy year (1..=12) at which `annual_charge` is
    /// deducted. 1 = start of each policy year; 12 = end. Values outside 1..=12
    /// never fire.
    pub annual_charge_month: u32,
    /// Registry key for COI Table A (by policy year — when CG3 = 0).
    pub coi_table_a_name: String,
    /// Registry key for COI Table B (by attained age — when CG3 ≠ 0).
    pub coi_table_b_name: String,
}

/// State of the 3-bucket CG system during projection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CgBucketState {
    /// CG1 (base) account value.
    pub cg1: f64,
    /// CG2 (ongoing) account value.
    pub cg2: f64,
    /// CG3 (penalty) account value.
    pub cg3: f64,
    /// Whether CG total was <= 0 at the last policy anniversary.
    /// Controls premium routing for the current year.
    pub negative_at_last_anniversary: bool,
}

impl CgBucketState {
    /// Total CG account value.
    pub fn total(&self) -> f64 {
        self.cg1 + self.cg2 + self.cg3
    }

    /// Deduct a charge from the CG buckets using the waterfall:
    /// CG3 → CG2 → CG1 → CG3 goes negative.
    pub fn deduct_charge(&mut self, mut amount: f64) {
        // CG3 first
        let from_cg3 = amount.min(self.cg3.max(0.0));
        self.cg3 -= from_cg3;
        amount -= from_cg3;

        if amount <= 0.0 {
            return;
        }

        // CG2 next
        let from_cg2 = amount.min(self.cg2.max(0.0));
        self.cg2 -= from_cg2;
        amount -= from_cg2;

        if amount <= 0.0 {
            return;
        }

        // CG1 next
        let from_cg1 = amount.min(self.cg1.max(0.0));
        self.cg1 -= from_cg1;
        amount -= from_cg1;

        if amount <= 0.0 {
            return;
        }

        // Remainder goes to CG3 (negative)
        self.cg3 -= amount;
    }

    /// Route a premium to the appropriate bucket based on policy state.
    ///
    /// - Year 1: premiums → CG1 (if CG > 0), else CG3
    /// - After year 1: → CG2 (if CG was > 0 at last anniversary and CG > 0 now),
    ///   else → CG3
    pub fn route_premium(&mut self, net_premium: f64, policy_year: u32) {
        if policy_year <= 1 {
            if self.total() > 0.0 {
                self.cg1 += net_premium;
            } else {
                self.cg3 += net_premium;
            }
        } else if self.negative_at_last_anniversary || self.total() <= 0.0 {
            self.cg3 += net_premium;
        } else {
            self.cg2 += net_premium;
        }
    }

    /// Credit interest to each bucket at their respective monthly rates.
    pub fn credit_interest(&mut self, cg1_rate: f64, cg2_rate: f64, cg3_rate: f64) {
        self.cg1 += (self.cg1 * cg1_rate).max(0.0);
        self.cg2 += (self.cg2 * cg2_rate).max(0.0);
        self.cg3 += (self.cg3 * cg3_rate).max(0.0);
    }

    /// Record anniversary state — call at each policy anniversary boundary.
    pub fn record_anniversary(&mut self) {
        self.negative_at_last_anniversary = self.total() <= 0.0;
    }

    /// Like `deduct_charge` but returns the per-bucket breakdown for audit output.
    /// Returns `(from_cg3, from_cg2, from_cg1, overflow_to_cg3)`.
    pub fn deduct_charge_detailed(&mut self, mut amount: f64) -> (f64, f64, f64, f64) {
        let from_cg3 = amount.min(self.cg3.max(0.0));
        self.cg3 -= from_cg3;
        amount -= from_cg3;

        if amount <= 0.0 {
            return (from_cg3, 0.0, 0.0, 0.0);
        }

        let from_cg2 = amount.min(self.cg2.max(0.0));
        self.cg2 -= from_cg2;
        amount -= from_cg2;

        if amount <= 0.0 {
            return (from_cg3, from_cg2, 0.0, 0.0);
        }

        let from_cg1 = amount.min(self.cg1.max(0.0));
        self.cg1 -= from_cg1;
        amount -= from_cg1;

        if amount <= 0.0 {
            return (from_cg3, from_cg2, from_cg1, 0.0);
        }

        self.cg3 -= amount;
        (from_cg3, from_cg2, from_cg1, amount)
    }

    /// Premium routing target description for the current state and policy year.
    pub fn premium_routing_target(&self, policy_year: u32) -> &'static str {
        if policy_year <= 1 {
            if self.total() > 0.0 { "CG1" } else { "CG3" }
        } else if self.negative_at_last_anniversary || self.total() <= 0.0 {
            "CG3"
        } else {
            "CG2"
        }
    }
}

/// Detailed intermediate values from a single CG bucket period (audit output).
///
/// Captures the full waterfall computation from the `EvaluateNoLapseGuarantee`
/// step, matching the column structure of the CGA sheet in the Secure Lifetime
/// GUL illustration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CgBucketPeriodDetail {
    // --- BOY state ---
    pub bom_cg1: f64,
    pub bom_cg2: f64,
    pub bom_cg3: f64,
    pub bom_cg_total: f64,

    // --- Premium ---
    pub gross_premium: f64,
    pub net_premium: f64,
    /// Which bucket received the premium: "CG1", "CG2", or "CG3"
    pub premium_routed_to: String,

    // --- Charges ---
    pub admin_fee: f64,
    pub expense_charge: f64,

    // --- COI ---
    /// "A" (by policy year, CG3=0) or "B" (by attained age, CG3≠0)
    pub coi_table_used: String,
    pub cg_coi_rate: f64,
    pub cg_naar: f64,
    pub cg_coi_charge: f64,

    // --- Charge waterfall breakdown ---
    pub total_charges: f64,
    pub charges_from_cg3: f64,
    pub charges_from_cg2: f64,
    pub charges_from_cg1: f64,

    // --- Interest ---
    pub cg1_interest: f64,
    pub cg2_interest: f64,
    pub cg3_interest: f64,

    // --- Annual charge ---
    pub annual_charge: f64,

    // --- EOY state ---
    pub eom_cg1: f64,
    pub eom_cg2: f64,
    pub eom_cg3: f64,
    pub eom_cg_total: f64,

    // --- NLG test ---
    pub nlg_test_performed: bool,
    pub nlg_test_passed: bool,
}

/// Runtime no-lapse guarantee specification (resolved from TOML config).
#[derive(Debug, Clone, Default)]
pub struct NoLapseGuaranteeSpec {
    /// Whether NLG is enabled.
    pub enabled: bool,
    /// NLG mechanism type.
    pub nlg_type: NlgType,
    /// Whether the NLG can restore after a prior failure.
    pub catch_up_allowed: bool,
    /// When to evaluate the test (PremiumFunding/Hybrid).
    pub test_frequency: product_config::NlgTestFrequency,
    /// Whether to accumulate premiums with interest (PremiumFunding/Hybrid).
    pub accumulate_with_interest: bool,
    /// Monthly accumulation rate (pre-converted from annual).
    pub accumulation_rate_monthly: f64,
    /// Registry key for the NLG schedule table (PremiumFunding/Hybrid).
    pub schedule_table_name: String,
    /// Shadow account specifications (ShadowAccount/Hybrid).
    pub shadow_accounts: Vec<ShadowAccountSpec>,
    /// CG bucket system specification (alternative to flat shadow accounts).
    pub cg_buckets: Option<CgBucketSpec>,
    /// Months from issue the guarantee lasts; `None` = to maturity. After
    /// it the guarantee is off and a negative account value lapses the
    /// policy as usual. The product TOML must state it (`guarantee_period`);
    /// `None` here is the Rust-side default for hand-built specs.
    pub guarantee_months: Option<u32>,
}

// ============================================================================
// Basic no-lapse guarantee (Minimum Monthly Premium provision)
// ============================================================================

/// Longest basic guarantee: a longer one is a secondary guarantee and
/// belongs in `[enhanced_no_lapse_guarantee]` (actuary, 2026-09-28).
pub const MAX_BASIC_NLG_MONTHS: u32 = 60;

/// `[basic_no_lapse_guarantee]` on a product: the standard-UL Minimum
/// Monthly Premium provision (wording from the AGLA ICC11 11IUL form).
///
/// During the period, a policy whose credited premiums keep up with the
/// sum of Minimum Monthly Premiums does not lapse on a negative account
/// value. It prevents the grace period and nothing else: voluntary lapse
/// and every secondary-guarantee consumer of `nlg_active` are untouched.
#[derive(Debug, Clone, PartialEq)]
pub struct BasicNoLapseGuaranteeSpec {
    /// Months from issue, 1..=`MAX_BASIC_NLG_MONTHS`.
    pub period_months: u32,
    /// Registry name of the per-$1,000 Minimum Monthly Premium rate table
    /// (by issue age): the fallback when the policy states none.
    pub rate_table_name: Option<String>,
}

/// One policy's Minimum Monthly Premium test.
///
/// The test, per the contract: premiums paid, less partial surrenders and
/// their surrender charges, less any increase in the loan amount, must be
/// at least the sum of Minimum Monthly Premiums from issue through the
/// current month. An inforce policy starts tracking at its current month
/// and is taken to have met the test to date.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasicNlgState {
    pub minimum_monthly_premium: f64,
    pub period_months: u32,
    /// Whether the current month is inside the period (set each month by
    /// `ApplyPremium`).
    pub in_period: bool,
    /// Sum of Minimum Monthly Premiums since tracking began.
    pub required: f64,
    /// Premiums since tracking began, less partial surrenders and their
    /// surrender charges.
    pub credited: f64,
    /// Loan balance when tracking began; the loan increase is measured
    /// from it.
    pub loan_at_start: f64,
}

impl BasicNlgState {
    /// The policy's test state, or `None` when the product has no basic
    /// guarantee or neither the policy nor the product gives a Minimum
    /// Monthly Premium. Policy-level data overrides the product: the
    /// policy's stated amount wins, and the rate table is applied to the
    /// policy's own face. `start_month` is the policy month the projection
    /// opens at, so an inforce policy already past its period is not
    /// protected before its first cycle.
    ///
    /// A Minimum Monthly Premium of zero or less is refused: it would make
    /// the required total 0 and protect the policy at any premium.
    pub fn for_policy(
        spec: Option<&BasicNoLapseGuaranteeSpec>,
        issue_age: u32,
        face_amount: f64,
        policy_mmp: Option<f64>,
        rate_table: Option<&actuarial_math::common::RateTable>,
        loan_balance: f64,
        start_month: u32,
    ) -> Result<Option<Self>, String> {
        let Some(spec) = spec else {
            return Ok(None);
        };
        let Some(minimum_monthly_premium) = policy_mmp.or_else(|| {
            rate_table
                .and_then(|t| t.get(&[issue_age]))
                .map(|rate| rate * face_amount / 1000.0)
        }) else {
            return Ok(None);
        };
        if minimum_monthly_premium.is_nan() || minimum_monthly_premium <= 0.0 {
            return Err(format!(
                "Minimum Monthly Premium {minimum_monthly_premium} is not positive: it would \
                 guarantee the policy at any premium"
            ));
        }
        Ok(Some(Self {
            minimum_monthly_premium,
            period_months: spec.period_months,
            in_period: start_month <= spec.period_months,
            required: 0.0,
            credited: 0.0,
            loan_at_start: loan_balance,
        }))
    }

    /// Whether the guarantee holds the policy in force this month.
    pub fn protects(&self, loan_balance: f64) -> bool {
        self.in_period
            && self.credited - (loan_balance - self.loan_at_start) >= self.required - 1e-9
    }
}
