//! Per-month cycle context (rate lookups and working data).

use super::charges::MAX_BANDED_COI_BANDS;
use super::fund_bucket;
use super::nlg::MAX_SHADOW_ACCOUNTS;
use super::types::{DeathBenefitOption, ProjectionBasis};

/// Context for a single cycle (month) of processing.
///
/// This is a mutable workspace populated in two phases:
///
/// 1. **Rate lookups** (`build_cycle_context`): Fills fields that depend only on
///    issue age, policy year, and attained age — not on intermediate AV. These
///    are: mortality_rate, lapse_rate, coi_rate, credited_rate, corridor_factor,
///    expense_charge, premium_amount, face_amount, db_option.
///
/// 2. **Cycle steps** (`execute_step`): Steps that depend on current AV write
///    their results here. `CalculateDeathBenefit` writes `death_benefit`,
///    `CalculateNAAR` writes `net_amount_at_risk`, etc. Later steps read
///    these values.
///
/// This two-phase design means the product controls *when* AV-dependent values
/// are computed by placing steps in the desired order.
#[derive(Debug, Clone, Default)]
pub struct CycleContext {
    /// Identifier for the policy currently being projected. Populated
    /// when tracing is enabled (used as the record key); empty string
    /// otherwise. Not load-bearing for calculation logic.
    pub policy_id: String,
    /// Projection basis (Current vs Guaranteed). Mirrors
    /// `FlexibleAssumptions.projection_basis`; threaded onto context so
    /// trace records can be keyed by basis without re-reading the
    /// assumptions inside the trace helpers.
    pub basis: ProjectionBasis,
    /// Current policy month (1-indexed)
    pub policy_month: u32,
    /// Current policy year (derived from policy_month)
    pub policy_year: u32,
    /// Attained age in years
    pub attained_age: u32,

    // --- Phase 1: rate lookups (set by build_cycle_context) ---
    /// Premium payment for this month (if any)
    pub premium_amount: f64,
    /// Monthly mortality rate (qx converted to monthly)
    pub mortality_rate: f64,
    /// Monthly lapse rate
    pub lapse_rate: f64,
    /// Optional discrete stochastic decrement draws for this month (`#451`).
    /// `None` preserves exact `ExpectedFractional` survivorship.
    pub decrement_draw: Option<actuarial_math::policy_month::DiscreteDecrementDraws>,
    /// Monthly credited interest rate
    pub credited_rate: f64,
    /// COI rate per $1,000 (monthly, after convention conversion)
    pub coi_rate: f64,
    /// Current face amount
    pub face_amount: f64,
    /// Corridor factor for this month's attained age
    pub corridor_factor: f64,
    /// Death benefit option
    pub db_option: DeathBenefitOption,
    /// Expense charges for this period
    pub expense_charge: f64,
    /// Premium load (the % of premium subset of expense charges). Included
    /// in `expense_charge` as well — this field carries just the subset for
    /// trace emission and any consumer that needs the split.
    pub premium_load: f64,
    /// Funds left this month to collect charges from, per contract: the
    /// opening account value floored at zero, plus the premium once it has
    /// caught up prior uncollectable charges. Each deducting step collects
    /// from it in deduction order (`uncollectable`).
    pub charge_funds: f64,
    /// Surviving full-pay share applied to the scheduled premium this month by
    /// the premium-suspension assumption (`paying_fraction`). `1.0` (neutral)
    /// when suspension is unconfigured or in the actual-march loops that do not
    /// set it. Set by the four UL march loops after `build_cycle_context`;
    /// consumed by the `premium_suspension_factor` trace leaf and to derive
    /// `MonthlyPeriod.premium_suspended_share = 1 − this`.
    pub premium_suspension_factor: f64,
    /// The generational improvement factor this policy year's mortality rate
    /// carries (`spec/generational-mortality-improvement` FR-7): the scale's
    /// cumulative factor at the attained age for the calendar year the policy
    /// year starts in. `None` when the assumption set declares no improvement
    /// scale — so the trace leaf is absent rather than 1.0, and the trace of
    /// every run that declares none is unchanged.
    pub mortality_improvement_factor: Option<f64>,
    /// Surrender charge for this period (if applicable)
    pub surrender_charge: f64,
    /// Guaranteed interest rate converted to monthly (for NAAR discount)
    pub guaranteed_rate_monthly: f64,
    /// Per-period bucket assumptions (populated when `state.buckets.is_some()`)
    pub bucket_assumptions: Option<fund_bucket::BucketAssumptions>,
    /// Dynamic new-money crediting config for this month (mirrors
    /// `FlexibleAssumptions.new_money`); `Some` ⇒ `ApplyPremium` routes the
    /// deposit into a fresh new-money cohort.
    pub new_money: Option<fund_bucket::NewMoneyCrediting>,
    /// NLG required cumulative premium threshold for this period (from schedule table).
    pub nlg_required_threshold: f64,
    /// Shadow account COI rates per $1,000 (monthly, one per shadow account).
    /// Pre-looked-up from shadow COI tables during build_cycle_context.
    ///
    /// Stored as a fixed-size stack array to avoid a per-cycle heap allocation
    /// (see also `banded_coi_rates`). Only the first `shadow_coi_rates_len`
    /// slots are populated — use [`CycleContext::shadow_coi_rates_slice`] to
    /// get a subslice. `shadow_coi_rates_len == 0` means the policy's NLG
    /// spec has no shadow accounts (or NLG isn't configured).
    pub shadow_coi_rates: [f64; MAX_SHADOW_ACCOUNTS],
    /// Number of populated entries in `shadow_coi_rates`. Matches
    /// `product.nlg.as_ref().map(|n| n.shadow_accounts.len()).unwrap_or(0)`.
    pub shadow_coi_rates_len: usize,
    /// Shadow account PercentOfPremium expense charge rates (one per shadow account).
    /// Pre-computed from each shadow account's charge schedule during build_cycle_context.
    ///
    /// Stored as a fixed-size stack array parallel to `shadow_coi_rates`. Only the first
    /// `shadow_coi_rates_len` slots are populated — use
    /// [`CycleContext::shadow_expense_pcts_slice`] to get a subslice.
    /// Used by the lapse-prevention backward-walk to compute the per-account
    /// linear-equation coefficient `A_i`.
    pub(crate) shadow_expense_pcts: [f64; MAX_SHADOW_ACCOUNTS],
    /// Shadow account flat (non-premium-dependent) charges in dollars (one per shadow account).
    /// Pre-computed from each shadow account's charge schedule during build_cycle_context.
    ///
    /// Stored as a fixed-size stack array parallel to `shadow_coi_rates`. Only the first
    /// `shadow_coi_rates_len` slots are populated — use
    /// [`CycleContext::shadow_flat_charges_slice`] to get a subslice.
    /// Used by the lapse-prevention backward-walk to compute the per-account
    /// linear-equation constant `B_i`.
    pub(crate) shadow_flat_charges: [f64; MAX_SHADOW_ACCOUNTS],
    /// Shadow account monthly credited interest rates (one per shadow account).
    /// Duration-graded from each shadow account's `credited_rate_schedule` using
    /// the current policy year. Pre-computed during build_cycle_context.
    ///
    /// Stored as a fixed-size stack array parallel to `shadow_coi_rates`. Only the first
    /// `shadow_coi_rates_len` slots are populated — use
    /// [`CycleContext::shadow_interest_rates_slice`] to get a subslice.
    /// Used by the lapse-prevention backward-walk to compute both `A_i` and `B_i`.
    pub(crate) shadow_interest_rates: [f64; MAX_SHADOW_ACCOUNTS],
    /// Banded COI rates per $1,000 (monthly), positionally aligned with
    /// `product.banded_coi.bands`. Slot `i` holds the pre-looked-up rate from
    /// band `i`'s own rate table when the band's basis is `RateTable`, or
    /// `0.0` otherwise (the slot is ignored for `MultiplyBaseRate` /
    /// `AbsoluteMonthlyPer1000` bands).
    ///
    /// Stored as a fixed-size stack array to avoid a per-cycle heap allocation.
    /// Only the first `banded_coi_rates_len` slots are populated — use
    /// [`CycleContext::banded_coi_rates_slice`] to get a subslice of the
    /// actual rates. `banded_coi_rates_len == 0` means no banded COI is
    /// configured for this product.
    pub banded_coi_rates: [f64; MAX_BANDED_COI_BANDS],
    /// Number of populated entries in `banded_coi_rates`. Matches
    /// `product.banded_coi.as_ref().map(|s| s.bands.len()).unwrap_or(0)`.
    pub banded_coi_rates_len: usize,
    /// CG bucket COI rate per $1,000 (monthly). Selected from Table A or B
    /// based on CG3 state at build_cycle_context time.
    pub cg_coi_rate: f64,
    /// Loan utilization rate for this period (from assumptions).
    pub loan_utilization_rate: f64,
    /// Monthly withdrawal rate (annual rate / 12, from assumptions).
    pub withdrawal_rate_monthly: f64,
    /// Whether this policy is selected for audit detail output.
    pub audit: bool,
    /// Whether to populate optional per-period detail allocations
    /// (`shadow_account_values`, `policy_loan`) on `MonthlyPeriod`. Defaults to
    /// `true` for outer/audit/direct `run_cycle` calls and `false` for
    /// PV-only / solve marches whose collectors discard `MonthlyPeriod`.
    pub(crate) record_period_detail: bool,
    /// Whether to capture a PeriodSnapshot on RecordEndOfPeriod.
    pub capture_snapshots: bool,

    // --- 7702 tax qualification rates (Phase 1 lookups) ---
    /// CVAT: NSP per $1,000 of DB at current attained age (from rate table).
    pub cvat_nsp_rate: f64,
    /// GPT: Guideline Single Premium per $1,000 of DB at issue age.
    pub gpt_gsp_rate: f64,
    /// GPT: Guideline Level Premium per $1,000 of DB at issue age.
    pub gpt_glp_rate: f64,

    // --- Lapse-prevention backward-walk parameters (OQ-5) ---
    /// PercentOfPremium expense charge rate for this period (the rate, not the
    /// dollar amount). Used by the lapse-prevention backward-walk to compute
    /// the linear-equation coefficient A without re-iterating over product
    /// charges. Stored as a `pub(crate)` field; use
    /// [`expense_pct_of_premium()`](CycleContext::expense_pct_of_premium)
    /// to read it.
    pub(crate) expense_pct_of_premium: f64,
    /// Non-premium-dependent (flat) charges for this period in dollars.
    /// Equals `expense_charge - premium_load`. Used by the lapse-prevention
    /// backward-walk to compute the linear-equation constant B. Stored as a
    /// `pub(crate)` field; use
    /// [`flat_charges_this_month()`](CycleContext::flat_charges_this_month)
    /// to read it.
    pub(crate) flat_charges_this_month: f64,

    // --- Phase 2: computed by cycle steps ---
    /// Death benefit (written by CalculateDeathBenefit step)
    pub death_benefit: f64,
    /// Net amount at risk (written by CalculateNAAR step)
    pub net_amount_at_risk: f64,
}

impl CycleContext {
    /// Create a new cycle context
    pub fn new(policy_month: u32) -> Self {
        Self {
            policy_month,
            policy_year: if policy_month == 0 {
                1
            } else {
                policy_month.div_ceil(12)
            },
            record_period_detail: true,
            ..Default::default()
        }
    }

    /// Calculate COI charge from current NAAR and COI rate
    pub fn calculate_coi_charge(&self) -> f64 {
        (self.net_amount_at_risk / 1000.0) * self.coi_rate
    }

    /// Update only the premium-dependent fields (`premium_amount`,
    /// `premium_load`, `expense_charge`, `expense_pct_of_premium`,
    /// `flat_charges_this_month`) when `KeepInForce` or lapse-prevention
    /// top-up changes the month's premium without rebuilding the entire
    /// `CycleContext`.
    pub(crate) fn reprice_for_premium(
        &mut self,
        product: &super::product::UniversalLifeProduct,
        state: &super::state::PolicyState,
        new_premium: f64,
    ) {
        use super::charges::{ChargeBasis, ChargeFrequency};
        let premium_toggled = (new_premium > 0.0) != (self.premium_amount > 0.0);
        let mut premium_load = 0.0;
        let mut other_expense = self.flat_charges_this_month;
        let mut expense_pct_rate = 0.0;
        for charge in &product.charges {
            match charge.basis {
                ChargeBasis::PercentOfPremium => {
                    let amt = charge.calculate(
                        self.policy_month,
                        self.policy_year,
                        new_premium,
                        self.face_amount,
                        state.account_value,
                        self.basis,
                    );
                    premium_load += amt;
                    expense_pct_rate += if new_premium > 0.0 {
                        amt / new_premium
                    } else {
                        charge.calculate(
                            self.policy_month,
                            self.policy_year,
                            1.0,
                            self.face_amount,
                            state.account_value,
                            self.basis,
                        )
                    };
                }
                _ if premium_toggled && matches!(charge.frequency, ChargeFrequency::PerPremium) => {
                    // Non-percentage charges with `PerPremium` frequency toggle on/off
                    // only when premium crosses zero; Monthly/Annual charges are unchanged.
                    if new_premium > 0.0 {
                        other_expense += charge.calculate(
                            self.policy_month,
                            self.policy_year,
                            new_premium,
                            self.face_amount,
                            state.account_value,
                            self.basis,
                        );
                    } else {
                        other_expense -= charge.calculate(
                            self.policy_month,
                            self.policy_year,
                            self.premium_amount,
                            self.face_amount,
                            state.account_value,
                            self.basis,
                        );
                    }
                }
                _ => {}
            }
        }
        self.premium_amount = new_premium;
        self.premium_load = premium_load;
        self.expense_charge = premium_load + other_expense;
        self.expense_pct_of_premium = expense_pct_rate;
        self.flat_charges_this_month = other_expense;
    }

    /// Subslice of the populated banded COI rates (`&[]` when no banded spec).
    pub fn banded_coi_rates_slice(&self) -> &[f64] {
        &self.banded_coi_rates[..self.banded_coi_rates_len]
    }

    /// Subslice of the populated shadow-account COI rates (`&[]` when no NLG
    /// shadow accounts are configured).
    pub fn shadow_coi_rates_slice(&self) -> &[f64] {
        &self.shadow_coi_rates[..self.shadow_coi_rates_len]
    }

    /// Subslice of the populated shadow-account PercentOfPremium expense charge rates.
    ///
    /// Parallel to [`shadow_coi_rates_slice`](CycleContext::shadow_coi_rates_slice).
    /// Used by the lapse-prevention backward-walk to compute per-account `A_i` coefficients.
    /// Returns `&[]` when no shadow accounts are configured.
    pub(crate) fn shadow_expense_pcts_slice(&self) -> &[f64] {
        &self.shadow_expense_pcts[..self.shadow_coi_rates_len]
    }

    /// Subslice of the populated shadow-account flat (non-premium-dependent) charge amounts.
    ///
    /// Parallel to [`shadow_coi_rates_slice`](CycleContext::shadow_coi_rates_slice).
    /// Used by the lapse-prevention backward-walk to compute per-account `B_i` constants.
    /// Returns `&[]` when no shadow accounts are configured.
    pub(crate) fn shadow_flat_charges_slice(&self) -> &[f64] {
        &self.shadow_flat_charges[..self.shadow_coi_rates_len]
    }

    /// Subslice of the populated shadow-account monthly credited interest rates.
    ///
    /// Parallel to [`shadow_coi_rates_slice`](CycleContext::shadow_coi_rates_slice).
    /// Used by the lapse-prevention backward-walk to compute both `A_i` and `B_i`.
    /// Returns `&[]` when no shadow accounts are configured.
    pub(crate) fn shadow_interest_rates_slice(&self) -> &[f64] {
        &self.shadow_interest_rates[..self.shadow_coi_rates_len]
    }

    /// PercentOfPremium expense charge rate for this period.
    ///
    /// Used by the lapse-prevention backward-walk to construct the
    /// linear-equation coefficient `A = (1 - coi_rate_per_dollar - expense_pct) × (1 + i)`.
    /// This is the rate (e.g. 0.05 for a 5% premium load), not the dollar amount.
    ///
    /// 0.0 when no PercentOfPremium charges are configured.
    pub(crate) fn expense_pct_of_premium(&self) -> f64 {
        self.expense_pct_of_premium
    }

    /// Non-premium-dependent (flat) charges for this period in dollars.
    ///
    /// Equals `expense_charge - premium_load`. Used by the lapse-prevention
    /// backward-walk to construct the linear-equation constant
    /// `B = target - (AV_bom - flat_charges - coi_from_bom) × (1 + i)`.
    pub(crate) fn flat_charges_this_month(&self) -> f64 {
        self.flat_charges_this_month
    }
}

// ============================================================================
// Output Structures
