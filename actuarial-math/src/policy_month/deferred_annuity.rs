//! The deferred annuity on the driver (`spec/va-driver`, phase 4 of ADR-005;
//! `spec/fixed-annuity`).
//!
//! One family for every deferred annuity. Its mechanics are read from the
//! product's declaration at run time: the crediting, the contract charges and
//! the riders. Crediting is the one step whose arithmetic depends on the
//! product (`spec/fixed-annuity` REQ-102), dispatching across VA separate
//! accounts, fixed-annuity / MYGA declared rates, and RILA / FIA indexed
//! segments (`Crediting` / `CreditingTerms`).
//!
//! The month is the old `DeferredAnnuityEngine::step_month`'s body, in its
//! order (REQ-201): the consideration, the free-withdrawal counters, the
//! withdrawal, crediting and the contract charges, the rider fees, depletion
//! and the GLWB payment, then the benefits. The driver takes the decrements,
//! deaths first, and retires the contract.
//!
//! Every amount is per unit in force (Q-1). [`DeferredAnnuityFamily::flows`] scales them by
//! the driver's in-force with the old step's operands in the old order, so the
//! pooled flows are the old step's to the bit (D-5).
//!
//! The old step's arithmetic helpers are free functions here (R-2): the
//! fund factor, the gross monthly return and the rebalancing split.
//!
//! Growth is multiplicative and split (DEC-3): per option
//! `(1 + g_m)(1 − e_m)`, then `1 − (m + α)/12` on the whole account. That is
//! lifelib's unit accrual and JIPF's VA v1, and it is **not** the VUL path's
//! `vul_net_rate` (`(1 + g)/(1 + e) − 1`, an additive net rate on the UL
//! cycle). The two differ at second order; the VA keeps this one so the
//! contract charges stay separable for the ledger, and the VUL path is not
//! touched.

use std::collections::HashMap;

use crate::annuity::{
    BenefitBaseGrowth, Crediting, DeferredAnnuitySpec, FeeBasis, FeeFrequency, GmibSettlement,
    MGSV_PREMIUM_SHARE, SeparateAccountOption, rila,
};
use crate::error::{ActuarialError, ActuarialResult};
use crate::mortality::{
    MortalityAssumptionSet, UnderwritingAdjustments, get_effective_mortality_rate,
};
use crate::scenario::{AssetClass, VulReturnAssumption};

use super::{ContractFamily, ContractMonth, Decrements, Ending, PolicyClock, PremiumDue};

/// The account value at or below which a contract carrying a GLWB is depleted
/// (`spec/glwb-rider` FR-6). Half a cent: the charge cap and the withdrawal
/// cap both drive the account to exactly zero, so the threshold only guards
/// floating point.
pub const AV_DEPLETION_THRESHOLD: f64 = 0.005;

/// One deferred annuity's contract: the product, the policy's crediting terms
/// and the basis's withdrawal utilization (`spec/fixed-annuity` D-3). The
/// crediting terms and the utilization are fields rather than inputs because
/// `validate` checks them on month 1 and takes no inputs.
#[derive(Debug, Clone, Copy)]
pub struct DeferredAnnuityFamily<'a> {
    pub spec: &'a DeferredAnnuitySpec,
    /// What the policy's crediting reads, matching `spec.crediting`.
    pub crediting: CreditingTerms<'a>,
    /// Share of the free allowance taken each month it is available.
    pub withdrawal_utilization: f64,
    /// Optional mortality table used to evaluate GMIB life-annuity factors
    /// `a_x(r)` at maturity (`spec/va-rider-extensions` FR-7). Zero cost when
    /// `spec.gmib.is_none()`.
    pub annuitization_mortality: Option<&'a MortalityAssumptionSet>,
    /// Optional underwriting adjustments paired with `annuitization_mortality`.
    pub annuitization_underwriting: Option<&'a UnderwritingAdjustments>,
    /// Block annual valuation discount rate used for GMIB market annuity factor
    /// `a_T(r_val)` when `GmibSpec::valuation_discount_rate` is `None`.
    pub valuation_discount_rate: f64,
}

impl<'a> DeferredAnnuityFamily<'a> {
    /// Construct a family with no GMIB annuitization mortality attached.
    pub const fn new(
        spec: &'a DeferredAnnuitySpec,
        crediting: CreditingTerms<'a>,
        withdrawal_utilization: f64,
    ) -> Self {
        Self {
            spec,
            crediting,
            withdrawal_utilization,
            annuitization_mortality: None,
            annuitization_underwriting: None,
            valuation_discount_rate: 0.0,
        }
    }
}

/// Life annuity-due factor matching the VAMC benchmark convention:
///
/// `a_x(r) = sum_{k >= 0, k_p_x > 1e-4} k_p_x * exp(-r * k)`
///
/// Survival probabilities are evaluated from `mortality` starting at
/// `(issue_age, start_policy_year, start_calendar_year)`.
///
/// **C2**: Never silently returns `1.0` when `mortality` is absent, and never
/// silently converts an unexpected missing-table lookup into certain death
/// (`q = 1.0`). Only ages past the table's `max_policy_year` at terminal age
/// (`attained_age >= 100`) treat the missing tail entry as `q = 1.0`.
pub fn life_annuity_factor(
    mortality: Option<&MortalityAssumptionSet>,
    underwriting: Option<&UnderwritingAdjustments>,
    issue_age: u32,
    start_policy_year: u32,
    start_calendar_year: Option<u32>,
    discount_rate: f64,
) -> ActuarialResult<f64> {
    life_annuity_factor_and_derivative(
        mortality,
        underwriting,
        issue_age,
        start_policy_year,
        start_calendar_year,
        discount_rate,
    )
    .map(|(factor, _)| factor)
}

/// Life annuity-due factor `a_x(r)` and its exact analytical derivative
/// `da_x(r)/dr = -sum_{k >= 0, k_p_x > 1e-4} k * k_p_x * exp(-r * k)` with
/// respect to the continuously compounded discount rate `r`
/// (`spec/pathwise-ad-greeks` REQ-203).
///
/// Returns `(a_x(r), da_x/dr)` with the primal `a_x(r)` bit-identical to
/// [`life_annuity_factor`].
pub fn life_annuity_factor_and_derivative(
    mortality: Option<&MortalityAssumptionSet>,
    underwriting: Option<&UnderwritingAdjustments>,
    issue_age: u32,
    start_policy_year: u32,
    start_calendar_year: Option<u32>,
    discount_rate: f64,
) -> ActuarialResult<(f64, f64)> {
    life_annuity_factor_and_derivatives(
        mortality,
        underwriting,
        issue_age,
        start_policy_year,
        start_calendar_year,
        discount_rate,
    )
    .map(|(factor, d_dr, _)| (factor, d_dr))
}

/// Life annuity-due factor `a_x(r, s)` and its exact analytical derivatives
/// `(a_x, da_x/dr, da_x/ds)` with respect to:
/// - `r`: continuously compounded discount rate, and
/// - `s`: multiplicative mortality scale (`q_k(s) = clamp(s * q_k, 0, 1)` evaluated at `s = 1.0`,
///   matching [`MortalityAssumptionSet::with_overall_factor`]).
///
/// Primal `a_x` is bit-identical to [`life_annuity_factor`].
pub fn life_annuity_factor_and_derivatives(
    mortality: Option<&MortalityAssumptionSet>,
    underwriting: Option<&UnderwritingAdjustments>,
    issue_age: u32,
    start_policy_year: u32,
    start_calendar_year: Option<u32>,
    discount_rate: f64,
) -> ActuarialResult<(f64, f64, f64)> {
    let mort = mortality.ok_or_else(|| {
        ActuarialError::MissingData(
            "GMIB life_annuity_factor requires annuitization_mortality (no silent 1.0 fallback)"
                .into(),
        )
    })?;
    let max_py = mort.base_table.max_policy_year();
    let mut factor = 0.0;
    let mut d_factor_dr = 0.0;
    let mut d_factor_dmort = 0.0;
    let mut survival = 1.0;
    let mut d_survival_dmort = 0.0;
    let mut k = 0_u32;
    while survival > 1e-4 && k <= 120 {
        let kf = f64::from(k);
        let disc = crate::common::det_math::exp(-discount_rate * kf);
        let term = survival * disc;
        factor += term;
        d_factor_dr -= kf * term;
        d_factor_dmort += d_survival_dmort * disc;
        let py = start_policy_year + k;
        let attained_age = issue_age.saturating_add(py.saturating_sub(1));
        let (q, is_table_entry) = match get_effective_mortality_rate(
            mort,
            underwriting,
            issue_age,
            py,
            start_calendar_year.map(|cy| cy + k),
        ) {
            Some(rate) => (rate, true),
            None if k > 0 && py > max_py && attained_age >= 100 => (1.0, false),
            None => {
                return Err(ActuarialError::MissingData(format!(
                    "GMIB life_annuity_factor mortality lookup missing at issue_age={issue_age}, \
                     policy_year={py}, attained_age={attained_age} (table max_policy_year={max_py})"
                )));
            }
        };
        let surv_step = (1.0 - q).clamp(0.0, 1.0);
        let d_surv_step_dmort = if is_table_entry && q > 0.0 && q < 1.0 {
            -q
        } else {
            0.0
        };
        d_survival_dmort = d_survival_dmort * surv_step + survival * d_surv_step_dmort;
        survival *= surv_step;
        k += 1;
    }
    Ok((factor, d_factor_dr, d_factor_dmort))
}

/// The policy's own terms for its crediting (`spec/fixed-annuity` D-3, `spec/rila`).
#[derive(Debug, Clone, Copy)]
pub enum CreditingTerms<'a> {
    /// Separate-account growth: the policy's allocation (its target weights)
    /// and its gross returns per class, a menu or a scenario path.
    SeparateAccount {
        allocation: &'a HashMap<AssetClass, f64>,
        returns: &'a VulReturnAssumption,
    },
    /// A declared rate: the policy's own terms are in its state.
    Declared,
    /// Index-linked crediting (RILA / NAIC ILVA): optional scenario equity
    /// return series overriding deterministic `index_returns`, and optional
    /// current Market Value Rate (`mvr_t`) for AG 54 interim value MVA.
    IndexLinked {
        scenario_equity: Option<&'a VulReturnAssumption>,
        /// Live annualized Market Value Rate `mvr_t` for the current month
        /// (e.g., `risk_free_rate + credit_spread` from the economic scenario).
        /// When `None`, falls back to the static `Ag54Params::mvr`.
        current_mvr: Option<f64>,
    },
}

/// What a crediting carries between months, beside the shared state
/// (`spec/fixed-annuity` D-4, `spec/rila`).
#[derive(Debug, Clone, PartialEq)]
pub enum CreditState {
    /// Value per subaccount in the options' order; empty on the blended path.
    /// When non-empty it sums to the account value.
    SeparateAccount { subaccounts: Vec<f64> },
    /// A declared rate's policy terms, fixed at load (`spec/fixed-annuity`
    /// D-4): monthly rates, and the guarantee period's last policy month.
    Declared {
        locked_rate_monthly: f64,
        guarantee_end_month: u32,
        nonforfeiture_rate_monthly: f64,
    },
    /// Index-linked term state for RILA / NAIC ILVA (`spec/rila`).
    IndexLinked {
        /// Account value at start of current term (`IA`), scaled proportionally
        /// by mid-term withdrawals under AG 54.
        term_start_av: f64,
        /// Reference index level at start of current term (`I_s`).
        term_start_level: f64,
        /// Current reference index level (`I(t)`).
        current_index_level: f64,
        /// Months elapsed in current term (`0..=term_months`).
        term_elapsed_months: u32,
        /// Zero-based index of the current term (`0, 1, 2, ...`).
        term_index: u32,
        /// Initial derivative asset proxy per unit notional `beta = Pi(I_s, T)`
        /// locked at term start when AG 54 is active (`0.0` otherwise).
        initial_beta: f64,
        /// Market Value Rate locked at the start of the current term (`mvr_0`)
        /// for AG 54 interim value MVA discounting. `None` prior to the first
        /// stepped month of the term (initialized from `current_mvr` or
        /// `ag54.mvr`).
        term_start_mvr: Option<f64>,
        /// Return-of-premium death benefit floor (scaled proportionally by
        /// withdrawals; `0.0` when ROP is off or `issue_age > rop_max_age`).
        rop_base: f64,
        /// Monthly Model #805 nonforfeiture rate (`0.0` when AG 54 is active or
        /// no floor is declared).
        nonforfeiture_rate_monthly: f64,
    },
}

impl CreditState {
    /// A declared rate's terms from annual rates.
    pub fn declared(locked_rate: f64, guarantee_end_month: u32, nonforfeiture_rate: f64) -> Self {
        Self::Declared {
            locked_rate_monthly: monthly_equivalent(locked_rate),
            guarantee_end_month,
            nonforfeiture_rate_monthly: monthly_equivalent(nonforfeiture_rate),
        }
    }

    /// A new-business contract's crediting state under `spec`: an empty
    /// split, the product's declared rate / guarantee / floor, or an
    /// initialized RILA index-linked term state.
    pub fn new_business(spec: &DeferredAnnuitySpec) -> Self {
        match &spec.crediting {
            Crediting::SeparateAccount { .. } => Self::default(),
            Crediting::Declared {
                declared_rate,
                guarantee_years,
                ..
            } => Self::declared(
                *declared_rate,
                guarantee_years * 12,
                spec.floor.map_or(0.0, |f| f.nonforfeiture_rate),
            ),
            Crediting::IndexLinked(rila_spec) => {
                let initial_beta = rila_spec.ag54.map_or(0.0, |ag54| {
                    let (beta, _) = rila::derivative_proxy(
                        rila_spec.strategy,
                        100.0,
                        100.0,
                        f64::from(rila_spec.term_years),
                        ag54,
                    );
                    beta
                });
                let nonforfeiture_rate_monthly = if rila_spec.ag54.is_some() {
                    0.0
                } else {
                    spec.floor
                        .map_or(0.0, |f| monthly_equivalent(f.nonforfeiture_rate))
                };
                Self::IndexLinked {
                    term_start_av: 0.0,
                    term_start_level: 100.0,
                    current_index_level: 100.0,
                    term_elapsed_months: 0,
                    term_index: 0,
                    initial_beta,
                    term_start_mvr: None,
                    rop_base: 0.0,
                    nonforfeiture_rate_monthly,
                }
            }
        }
    }
}

use crate::interest::monthly_equivalent;

// ── The MGSV's three steps (`spec/fixed-annuity` REQ-204, D-6). The month and
//    `mgsv_after` call the same three, so the in-force floor is the model's.

/// The consideration opens the floor at Model #805's share.
pub(super) fn mgsv_open(mgsv: f64, consideration: f64) -> f64 {
    mgsv + MGSV_PREMIUM_SHARE * consideration
}

/// A withdrawal leaves the floor gross (R-1), never below zero.
pub(super) fn mgsv_take(mgsv: f64, withdrawal: f64) -> f64 {
    (mgsv - withdrawal).max(0.0)
}

/// The floor rolls at the nonforfeiture rate.
pub(super) fn mgsv_roll(mgsv: f64, rate_monthly: f64) -> f64 {
    mgsv * (1.0 + rate_monthly)
}

/// The MGSV per unit after `months` policy months from issue (`spec/fixed-
/// annuity` D-6, R-4): the premium's share opened in month 1, each month's
/// withdrawal taken gross in its own month, rolled at the nonforfeiture
/// rate. `withdrawals` are `(policy month, amount per unit)`. The family's
/// month runs the same three steps, so this is the model's floor.
pub fn mgsv_after(premium: f64, rate_monthly: f64, months: u32, withdrawals: &[(u32, f64)]) -> f64 {
    let mut mgsv = 0.0;
    for m in 1..=months {
        if m == 1 {
            mgsv = mgsv_open(mgsv, premium);
        }
        let w: f64 = withdrawals
            .iter()
            .filter(|(at, _)| *at == m)
            .map(|(_, amount)| amount)
            .sum();
        mgsv = mgsv_take(mgsv, w);
        mgsv = mgsv_roll(mgsv, rate_monthly);
    }
    mgsv
}

/// A full surrender in policy year `year`: the charge on the account value
/// above this year's free allowance, and what is paid, floored at the MGSV
/// where one is declared. The family's month and the loader's admin check
/// (`spec/fixed-annuity` D-6) both read it.
pub fn surrender(
    spec: &DeferredAnnuitySpec,
    year: u32,
    account_value: f64,
    free_wd_remaining: f64,
    mgsv: Option<f64>,
) -> (f64, f64) {
    let chargeable = (account_value - free_wd_remaining).max(0.0);
    let charge = spec.surrender_charge_rate(year) * chargeable;
    let mut value = (account_value - charge).max(0.0);
    if let Some(floor) = mgsv {
        value = value.max(floor);
    }
    (charge, value)
}

impl Default for CreditState {
    fn default() -> Self {
        Self::SeparateAccount {
            subaccounts: Vec::new(),
        }
    }
}

/// What a VA carries between months, per unit in force: the old step's
/// `VaPolicyState` less the in-force and the clock, which are the driver's
/// (REQ-202).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeferredAnnuityState {
    pub account_value: f64,
    /// The return-of-premium base; 0 when the rider is not elected.
    pub gmdb_base: f64,
    /// The free-withdrawal base for the current policy year.
    pub free_wd_base: f64,
    /// What is left of this year's free allowance.
    pub free_wd_remaining: f64,
    /// The GLWB/GMWB benefit base (withdrawal-rate base).
    pub gwb: f64,
    /// Remaining cumulative guaranteed withdrawal pool when `glwb.finite_balance`
    /// is `true` (`spec/va-rider-extensions` FR-3); 0 otherwise.
    pub gmwb_balance: f64,
    /// Initial benefit bases at issue/opening, used for roll-up `cap_multiple`.
    pub initial_gmdb_base: f64,
    pub initial_gwb_base: f64,
    /// Optional per-policy roll-up rate override from `inforce_va.rollup_rate`.
    pub per_policy_rollup_rate: Option<f64>,
    /// Optional per-policy withdrawal rate override from `inforce_va.gmwb_withdrawal_rate`.
    pub per_policy_wb_rate: Option<f64>,
    /// GMAB guaranteed accumulation base (`spec/va-rider-extensions` FR-5).
    pub gmab_base: f64,
    /// GMMB guaranteed maturity base (`spec/va-rider-extensions` FR-6).
    pub gmmb_base: f64,
    /// GMIB guaranteed income base (`spec/va-rider-extensions` FR-7).
    pub gmib_base: f64,
    /// Initial GMAB / GMMB / GMIB bases for roll-up `cap_multiple`.
    pub initial_gmab_base: f64,
    pub initial_gmmb_base: f64,
    pub initial_gmib_base: f64,
    /// Policy month at which the contract's maturity / rider reset event fires
    /// (computed from per-policy `maturity_date` or `default_term_years * 12`).
    pub maturity_month: Option<u32>,
    /// Rider term length in months, used for GMAB `auto_renew` rollovers.
    pub rider_term_months: u32,
    /// True once a `GmibSettlement::LifeAnnuityStream` contract has exercised
    /// its GMIB at maturity and entered the life-contingent payout phase.
    pub annuitized: bool,
    /// Policy month when `LifeAnnuityStream` annuitization occurred; subsequent
    /// annual payouts fire every 12 months from this anchor.
    pub annuitization_month: Option<u32>,
    /// Fixed annual life-annuity payment (`gmib_base * r_g`) under
    /// `LifeAnnuityStream`.
    pub annual_annuity_payment: f64,
    /// The guaranteed annual withdrawal amount.
    pub gawa: f64,
    /// What is left of this contract year's guaranteed amount.
    pub gawa_remaining: f64,
    /// The grid's percentage, fixed at the first withdrawal.
    pub gawa_pct: f64,
    pub has_withdrawn: bool,
    /// The account has run out with the GLWB in force. Absorbing.
    pub depleted: bool,
    /// The crediting's own state.
    pub credit: CreditState,
    /// The MGSV per unit (`spec/fixed-annuity` REQ-204); 0 where the product
    /// declares no floor.
    pub mgsv: f64,
}

impl DeferredAnnuityState {
    /// The separate-account split; empty on the blended path.
    pub fn subaccounts(&self) -> &[f64] {
        match &self.credit {
            CreditState::SeparateAccount { subaccounts } => subaccounts,
            CreditState::Declared { .. } | CreditState::IndexLinked { .. } => &[],
        }
    }
}

/// The VA's own per-unit amounts for the month (D-5).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeferredAnnuityMonth {
    /// Before the month's consideration.
    pub bom_account_value: f64,
    /// Gross elective or guaranteed withdrawal.
    pub withdrawal: f64,
    /// The surrender charge on the withdrawal's excess over the allowance.
    pub withdrawal_surrender_charge: f64,
    /// Signed fund growth after the fund expense, before contract charges.
    pub fund_growth: f64,
    /// M&E plus admin.
    pub contract_charges: f64,
    pub gmdb_fee: f64,
    pub glwb_fee: f64,
    /// GMAB rider fee deducted from account value (`spec/va-rider-extensions` FR-5).
    pub gmab_fee: f64,
    /// GMMB rider fee deducted from account value (`spec/va-rider-extensions` FR-6).
    pub gmmb_fee: f64,
    /// GMIB rider fee deducted from account value (`spec/va-rider-extensions` FR-7).
    pub gmib_fee: f64,
    /// Insurer top-up credited into account value when `AV < gmab_base` at GMAB maturity.
    pub gmab_topup: f64,
    /// The insurer's guaranteed payment once the account is gone (scaled by `d.bom` in `flows`).
    pub glwb_payment: f64,
    /// Finite-balance GMWB terminal guarantee shortfall `max(gmwb_balance - AV, 0)`
    /// paid to survivors at maturity (`spec/va-rider-extensions` §2.2, C9; scaled
    /// by `d.eom` into `DeferredAnnuityFlows::glwb_payment`).
    pub glwb_maturity_payment: f64,
    /// GMIB insurer payout (`LumpSumPv` shortfall at maturity, or annual
    /// life-annuity income under `LifeAnnuityStream`; per survivor, scaled by `d.eom`).
    pub gmib_payment: f64,
    /// Account value released when a contract matures or annuitizes (per unit; scaled by `d.eom` in `flows`).
    pub matured_account_value: f64,
    /// The surrender charge a full surrender would pay.
    pub surrender_charge: f64,
    /// At the end of the month.
    pub eom_account_value: f64,
}

/// The VA's flows: [`DeferredAnnuityMonth`] scaled by the month's in-force, the surrender
/// charge by the surrenders. The two account values stay per unit, as the old
/// step reported them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeferredAnnuityFlows {
    /// Per unit.
    pub bom_account_value: f64,
    pub withdrawal: f64,
    pub withdrawal_surrender_charge: f64,
    pub fund_growth: f64,
    pub contract_charges: f64,
    pub gmdb_fee: f64,
    pub glwb_fee: f64,
    pub gmab_fee: f64,
    pub gmmb_fee: f64,
    pub gmib_fee: f64,
    pub gmab_topup: f64,
    pub glwb_payment: f64,
    pub gmib_payment: f64,
    /// Account value released from the policy liability at contract maturity or annuitization.
    pub av_released_at_maturity: f64,
    /// The charge on full surrenders.
    pub surrender_charge_income: f64,
    /// Per unit.
    pub eom_account_value: f64,
}

impl ContractFamily for DeferredAnnuityFamily<'_> {
    type State = DeferredAnnuityState;
    /// The block's credited rate for the product this month, monthly. A
    /// separate-account crediting does not read it (`spec/fixed-annuity` D-3).
    type Inputs = f64;
    type Unit = DeferredAnnuityMonth;
    type Flows = DeferredAnnuityFlows;

    fn product_id(&self) -> &str {
        &self.spec.product_code
    }

    fn issue_age(&self) -> u32 {
        self.spec.issue_age
    }

    fn validate(&self) -> ActuarialResult<()> {
        self.spec.validate()?;
        if self.spec.gmib.is_some() && self.annuitization_mortality.is_none() {
            return Err(ActuarialError::MissingData(format!(
                "{}: GMIB requires annuitization_mortality on DeferredAnnuityFamily (C2)",
                self.spec.product_code
            )));
        }
        match (self.crediting, &self.spec.crediting) {
            (
                CreditingTerms::SeparateAccount { allocation, .. },
                Crediting::SeparateAccount { .. },
            ) => self.spec.validate_allocation(allocation),
            (CreditingTerms::Declared, Crediting::Declared { .. }) => Ok(()),
            (CreditingTerms::IndexLinked { .. }, Crediting::IndexLinked(_)) => Ok(()),
            _ => Err(crediting_mismatch(self.spec)),
        }
    }

    fn contract_month(
        &self,
        clock: &PolicyClock,
        state: &mut DeferredAnnuityState,
        credited_rate_monthly: &f64,
        base_annual_lapse: f64,
        premium: &PremiumDue,
        _annual_mortality: Option<f64>,
    ) -> ActuarialResult<Option<ContractMonth<DeferredAnnuityMonth>>> {
        let spec = self.spec;
        if let (
            CreditingTerms::IndexLinked {
                scenario_equity,
                current_mvr,
            },
            Crediting::IndexLinked(rila_spec),
        ) = (self.crediting, &spec.crediting)
        {
            return self.step_index_linked(
                clock,
                state,
                rila_spec,
                scenario_equity,
                current_mvr,
                base_annual_lapse,
                premium,
            );
        }
        let month = clock.policy_month;
        let year = clock.policy_year();
        let anniversary = clock.is_anniversary();

        // Post-annuitization payout phase (`GmibSettlement::LifeAnnuityStream`):
        // zero account value, zero lapse, zero death benefit, zero fees; pay
        // `annual_annuity_payment` to survivors every 12 months from
        // `annuitization_month` until mortality decrements retire the contract.
        if state.annuitized {
            let gmib_payment = if state
                .annuitization_month
                .is_some_and(|am| month > am && (month - am).is_multiple_of(12))
            {
                state.annual_annuity_payment
            } else {
                0.0
            };
            return Ok(Some(ContractMonth {
                premium_payable: false,
                death_benefit: 0.0,
                surrender_value: 0.0,
                annual_lapse: 0.0,
                ending: None,
                unit: DeferredAnnuityMonth {
                    gmib_payment,
                    ..Default::default()
                },
            }));
        }

        let bom_account_value = state.account_value;
        // Read at the START of the month: a contract that runs out THIS month
        // starts its stream at the next contract year.
        let was_depleted = state.depleted;

        // D-4 — the consideration, payable in policy year 1 under annual mode,
        // so due in month 1 only. It opens the account, the GMDB base and the
        // GWB, as the old step's `premium_this_month` did.
        let premium_payable = year == 1;
        let consideration = if premium_payable { premium.due } else { 0.0 };
        if consideration > 0.0 {
            state.account_value += consideration;
            if spec.gmdb.is_some() {
                state.gmdb_base += consideration;
                if state.initial_gmdb_base <= 0.0 {
                    state.initial_gmdb_base = state.gmdb_base;
                }
            }
            if let Some(glwb) = &spec.glwb {
                state.gwb += consideration;
                if state.initial_gwb_base <= 0.0 {
                    state.initial_gwb_base = state.gwb;
                }
                if glwb.finite_balance {
                    state.gmwb_balance += consideration;
                }
            }
            if let Some(gmab) = &spec.gmab {
                state.gmab_base += consideration;
                if state.initial_gmab_base <= 0.0 {
                    state.initial_gmab_base = state.gmab_base;
                }
                if state.maturity_month.is_none() {
                    let term = gmab.default_term_years * 12;
                    state.maturity_month = Some(term);
                    state.rider_term_months = term;
                }
            }
            if let Some(gmmb) = &spec.gmmb {
                state.gmmb_base += consideration;
                if state.initial_gmmb_base <= 0.0 {
                    state.initial_gmmb_base = state.gmmb_base;
                }
                if state.maturity_month.is_none() {
                    state.maturity_month = Some(gmmb.default_term_years * 12);
                }
            }
            if let Some(gmib) = &spec.gmib {
                state.gmib_base += consideration;
                if state.initial_gmib_base <= 0.0 {
                    state.initial_gmib_base = state.gmib_base;
                }
                if state.maturity_month.is_none() {
                    state.maturity_month = Some(gmib.default_term_years * 12);
                }
            }
            if spec.floor.is_some() {
                state.mgsv = mgsv_open(state.mgsv, consideration);
            }
        }

        // 1. The free-withdrawal counters reset at month 1 and each
        //    anniversary, and the year's guaranteed allowance with them.
        let attained_age = clock.attained_age_months / 12;
        if anniversary {
            state.free_wd_base = state.account_value;
            state.free_wd_remaining = spec.free_withdrawal_pct * state.free_wd_base;
            state.gawa_remaining = state.gawa;
        }

        // 1b. Benefit-base growth (`spec/va-rider-extensions` FR-1, C9/C12):
        //     roll-ups and step-ups fire after month 1 on their configured
        //     cadence, before withdrawals are calculated.
        apply_all_rider_growth(spec, state, month, anniversary, attained_age);

        // 2. The withdrawal: finite-balance GMWB, lifetime GLWB, or elective
        //    share of the free allowance.
        let av_before_wd = state.account_value;
        let mut gmwb_shortfall = 0.0;
        let (w, guaranteed, excess) = match &spec.glwb {
            Some(glwb) if glwb.finite_balance => {
                // `spec/va-rider-extensions` FR-3: GMWB draws against
                // `gmwb_balance` on contract anniversaries; any shortfall over
                // AV is insurer-funded (`glwb_payment`).
                let due_now = anniversary
                    && month > 1
                    && attained_age >= glwb.withdrawal_start_age
                    && state.gmwb_balance > 1e-3
                    && state.gwb > 0.0;
                if due_now {
                    let rate = state
                        .per_policy_wb_rate
                        .filter(|r| *r > 0.0)
                        .unwrap_or_else(|| glwb.gawa_pct_at(attained_age));
                    if !state.has_withdrawn {
                        state.gawa_pct = rate;
                        state.has_withdrawn = true;
                    }
                    let wag = state.gwb * rate;
                    let wa = wag.min(state.gmwb_balance).max(0.0);
                    state.gawa = wag;
                    state.gmwb_balance = (state.gmwb_balance - wa).max(0.0);
                    if state.gmwb_balance < 1e-3 {
                        state.gmwb_balance = 0.0;
                        state.gwb = 0.0;
                    }
                    let from_av = wa.min(av_before_wd).max(0.0);
                    gmwb_shortfall = (wa - from_av).max(0.0);
                    (from_av, from_av, 0.0)
                } else {
                    (0.0, 0.0, 0.0)
                }
            }
            Some(glwb) => {
                let due = !was_depleted
                    && anniversary
                    && attained_age >= glwb.withdrawal_start_age
                    && state.gwb > 0.0;
                if due {
                    // H1 (#495): Also initialize GAWA when an in-force contract
                    // enters with `has_withdrawn == true` and uninitialized `gawa == 0.0`
                    // (e.g., an early withdrawal before `withdrawal_start_age` or a
                    // directly constructed state), so guaranteed withdrawals never stick at $0.
                    if !state.has_withdrawn || state.gawa <= 0.0 {
                        let pct = state
                            .per_policy_wb_rate
                            .filter(|r| *r > 0.0)
                            .unwrap_or_else(|| glwb.gawa_pct_at(attained_age));
                        state.gawa_pct = pct;
                        state.gawa = state.gawa_pct * state.gwb;
                        state.gawa_remaining = state.gawa;
                        state.has_withdrawn = true;
                    }
                    let w = state.gawa_remaining.min(av_before_wd).max(0.0);
                    (w, w, 0.0)
                } else {
                    (0.0, 0.0, 0.0)
                }
            }
            None => {
                let requested = self.withdrawal_utilization * state.free_wd_remaining;
                let w = requested.min(av_before_wd).max(0.0);
                let excess = (w - state.free_wd_remaining).max(0.0);
                (w, 0.0, excess)
            }
        };
        let wd_charge = spec.surrender_charge_rate(year) * excess;
        state.account_value -= w;
        // The guaranteed portion reduces the GWB dollar for dollar first; the
        // excess's factor is against the value after it (GLWB mode only; GMWB
        // decremented `gmwb_balance` above without reducing `gwb`).
        if let Some(glwb) = &spec.glwb
            && !glwb.finite_balance
        {
            let cv_pre = av_before_wd - guaranteed;
            let factor = if excess > 0.0 && cv_pre > 0.0 {
                (1.0 - excess / cv_pre).max(0.0)
            } else {
                1.0
            };
            state.gwb = ((state.gwb - guaranteed) * factor).max(0.0);
            state.gawa *= factor;
            state.gawa_remaining = (state.gawa_remaining - guaranteed).max(0.0);
        }
        state.free_wd_remaining = (state.free_wd_remaining - (w - guaranteed)).max(0.0);
        // C3: Pro-rata withdrawal reduction applies to GMDB, GMAB, GMMB, and GMIB bases.
        if av_before_wd > 0.0 && w > 0.0 {
            let scale = (1.0 - w / av_before_wd).max(0.0);
            if spec.gmdb.is_some() {
                state.gmdb_base *= scale;
            }
            if spec.gmab.is_some() {
                state.gmab_base *= scale;
            }
            if spec.gmmb.is_some() {
                state.gmmb_base *= scale;
            }
            if spec.gmib.is_some() {
                state.gmib_base *= scale;
            }
        }
        if spec.floor.is_some() {
            state.mgsv = mgsv_take(state.mgsv, w);
        }

        // 3. Fund growth, then the contract charges. The blended path is
        //    kept as it was; the split path rescales, resets on the cadence
        //    and grows each subaccount on its own factor.
        let av_before_growth = state.account_value;
        let av_after_fund = match (&self.crediting, &spec.crediting, &mut state.credit) {
            (
                CreditingTerms::SeparateAccount {
                    allocation,
                    returns,
                },
                Crediting::SeparateAccount {
                    options,
                    rebalancing,
                },
                CreditState::SeparateAccount { subaccounts },
            ) => {
                if subaccounts.is_empty() {
                    let fund_factor = fund_factor(options, allocation, returns, month)?;
                    (av_before_growth * fund_factor).max(0.0)
                } else {
                    if subaccounts.len() != options.len() {
                        return Err(ActuarialError::Validation(format!(
                            "{}: subaccounts length ({}) does not match investment options \
                             length ({}) at month {month}",
                            spec.product_code,
                            subaccounts.len(),
                            options.len()
                        )));
                    }
                    rescale_split(subaccounts, av_before_growth);
                    if rebalancing.falls_due(month) {
                        let mut alloc_sum = 0.0;
                        for class in AssetClass::ALL {
                            let Some(&share) = allocation.get(&class) else {
                                continue;
                            };
                            if !share.is_finite() || share < 0.0 {
                                return Err(ActuarialError::Validation(format!(
                                    "{}: invalid rebalancing allocation {share} for {class:?} \
                                     at month {month}",
                                    spec.product_code
                                )));
                            }
                            if share > 0.0 && !options.iter().any(|o| o.class == class) {
                                return Err(ActuarialError::Validation(format!(
                                    "{}: rebalancing allocation includes {class:?} ({share}), \
                                     which is not in the product's investment options at month {month}",
                                    spec.product_code
                                )));
                            }
                            alloc_sum += share;
                        }
                        if (alloc_sum - 1.0).abs() > 1e-9 {
                            return Err(ActuarialError::Validation(format!(
                                "{}: rebalancing allocation sums to {alloc_sum}, not 1.0, \
                                 at month {month}",
                                spec.product_code
                            )));
                        }
                        for (sa, opt) in subaccounts.iter_mut().zip(options) {
                            let share = allocation.get(&opt.class).copied().unwrap_or(0.0);
                            *sa = av_before_growth * share;
                        }
                    }
                    let mut sum = 0.0;
                    for (sa, opt) in subaccounts.iter_mut().zip(options) {
                        let allocated = allocation.get(&opt.class).is_some_and(|&s| s > 0.0);
                        if *sa == 0.0 && !allocated {
                            continue;
                        }
                        let g = checked_gross_monthly_return(
                            returns,
                            opt.class,
                            month,
                            &spec.product_code,
                        )?;
                        let e = monthly_equivalent(opt.expense_annual);
                        let next = (*sa * ((1.0 + g) * (1.0 - e))).max(0.0);
                        *sa = next;
                        sum += next;
                    }
                    sum.max(0.0)
                }
            }
            (
                CreditingTerms::Declared,
                Crediting::Declared { gmir, .. },
                CreditState::Declared {
                    locked_rate_monthly,
                    guarantee_end_month,
                    ..
                },
            ) => {
                // REQ-201, REQ-202: the locked rate through the guarantee
                // period, then the block's, floored at the guaranteed minimum.
                let i = if month <= *guarantee_end_month {
                    *locked_rate_monthly
                } else {
                    *credited_rate_monthly
                };
                // Bernoulli: (1 + r)^(1/12) - 1 <= r / 12 for r >= 0, so skip
                // `powf` whenever `i` already exceeds the upper bound on the floor.
                let i = if *gmir >= 0.0 && i >= *gmir / 12.0 {
                    i
                } else {
                    i.max(monthly_equivalent(*gmir))
                };
                (av_before_growth * (1.0 + i)).max(0.0)
            }
            _ => return Err(crediting_mismatch(spec)),
        };
        let fund_growth = av_after_fund - av_before_growth;
        let charge_factor = 1.0 - (spec.me_rate + spec.admin_rate) / 12.0;
        let av_after_charges = (av_after_fund * charge_factor).max(0.0);
        let contract_charges = av_after_fund - av_after_charges;
        state.account_value = av_after_charges;

        // 4. Rider fees (GMDB, GLWB/GMWB, GMAB, GMMB, GMIB) on their configured
        //    basis and cadence, capped at AV (C12 single helper).
        let gmdb_fee = spec.gmdb.as_ref().map_or(0.0, |g| {
            charge_rider_fee(
                &mut state.account_value,
                month,
                true,
                g.fee_rate,
                g.fee_frequency,
                g.fee_basis,
                state.gmdb_base,
            )
        });
        let glwb_fee = spec.glwb.as_ref().map_or(0.0, |g| {
            let active = !state.depleted
                && (state.gwb > 0.0 || (g.finite_balance && state.gmwb_balance > 0.0));
            charge_rider_fee(
                &mut state.account_value,
                month,
                active,
                g.fee_rate,
                g.fee_frequency,
                g.fee_basis,
                state.gwb,
            )
        });
        // Once a non-renewing GMAB matures (`maturity_month == None`), the rider
        // has terminated and stops charging fees.
        let gmab_fee = spec.gmab.as_ref().map_or(0.0, |g| {
            charge_rider_fee(
                &mut state.account_value,
                month,
                state.maturity_month.is_some(),
                g.fee_rate,
                g.fee_frequency,
                g.fee_basis,
                state.gmab_base,
            )
        });
        let gmmb_fee = spec.gmmb.as_ref().map_or(0.0, |g| {
            charge_rider_fee(
                &mut state.account_value,
                month,
                true,
                g.fee_rate,
                g.fee_frequency,
                g.fee_basis,
                state.gmmb_base,
            )
        });
        let gmib_fee = spec.gmib.as_ref().map_or(0.0, |g| {
            charge_rider_fee(
                &mut state.account_value,
                month,
                true,
                g.fee_rate,
                g.fee_frequency,
                g.fee_basis,
                state.gmib_base,
            )
        });

        // 4b. Depletion, absorbing.
        if spec.glwb.is_some() && !state.depleted && state.account_value <= AV_DEPLETION_THRESHOLD {
            state.depleted = true;
        }

        // 4c. The insurer's payment once the account is gone: under GLWB mode
        //     at the first month of each contract year; under finite-balance
        //     GMWB mode already computed in step 2 (`gmwb_shortfall`).
        let glwb_payment = match &spec.glwb {
            Some(g) if g.finite_balance => gmwb_shortfall,
            Some(g) if was_depleted && anniversary => {
                if spec.issue_age >= g.for_life_min_age {
                    state.gawa
                } else {
                    let pay = state.gawa.min(state.gwb);
                    state.gwb = (state.gwb - pay).max(0.0);
                    pay
                }
            }
            _ => 0.0,
        };

        // 4d. The pro-rata deductions carried to the split in one rescale.
        if let CreditState::SeparateAccount { subaccounts } = &mut state.credit
            && !subaccounts.is_empty()
        {
            rescale_split(subaccounts, state.account_value);
            debug_assert!(
                (subaccounts.iter().sum::<f64>() - state.account_value).abs() < 1e-6,
                "subaccounts {:?} must sum to account_value {} at month {month}",
                subaccounts,
                state.account_value
            );
        }

        // 4e. GMAB maturity event (`spec/va-rider-extensions` FR-5):
        //     if AV < gmab_base, insurer credits top-up into AV and rescales
        //     subaccounts; if AV >= gmab_base and auto_renew, reset base to AV
        //     and roll maturity_month forward by the rider term.
        let mut gmab_topup = 0.0;
        let at_maturity = state.maturity_month.is_some_and(|mm| month >= mm);
        if at_maturity && let Some(gmab) = &spec.gmab {
            if state.account_value < state.gmab_base {
                gmab_topup = state.gmab_base - state.account_value;
                state.account_value = state.gmab_base;
                if let CreditState::SeparateAccount { subaccounts } = &mut state.credit
                    && !subaccounts.is_empty()
                {
                    let sum: f64 = subaccounts.iter().sum();
                    if sum > 1e-4 {
                        rescale_split(subaccounts, state.account_value);
                    } else {
                        let eq = state.account_value / subaccounts.len() as f64;
                        for v in subaccounts.iter_mut() {
                            *v = eq;
                        }
                    }
                }
                // After a GMAB top-up without auto-renewal, clear maturity_month
                // so the top-up does not fire repeatedly every subsequent month.
                state.maturity_month = None;
            } else if gmab.auto_renew {
                state.gmab_base = state.account_value;
                let term = if state.rider_term_months > 0 {
                    state.rider_term_months
                } else {
                    gmab.default_term_years * 12
                };
                state.maturity_month = Some(month + term);
            } else {
                state.maturity_month = None;
            }
        }

        // 5. The benefits. A depleted contract's death benefit is zero.
        //    Where a floor is declared it rolls first, then floors the
        //    surrender value and the death benefit (REQ-204, DQ-2(a)).
        let floor_rate = match (&spec.floor, &state.credit) {
            (
                Some(_),
                CreditState::Declared {
                    nonforfeiture_rate_monthly,
                    ..
                },
            ) => Some(*nonforfeiture_rate_monthly),
            _ => None,
        };
        if let Some(rate) = floor_rate {
            state.mgsv = mgsv_roll(state.mgsv, rate);
        }
        let av = state.account_value;
        let is_finite_gmwb = spec.glwb.as_ref().is_some_and(|g| g.finite_balance);
        let death_benefit = if state.depleted && !is_finite_gmwb {
            0.0
        } else if spec.gmdb.is_some() {
            av.max(state.gmdb_base)
        } else if floor_rate.is_some() {
            av.max(state.mgsv)
        } else {
            av
        };
        let (surrender_charge, surrender_value) = surrender(
            spec,
            year,
            av,
            state.free_wd_remaining,
            floor_rate.map(|_| state.mgsv),
        );

        // 6. Contract maturity (GMMB / GMIB / finite-balance GMWB) or exhaustion
        //    with no guarantee owed (DEC-7, `spec/va-rider-extensions` FR-6/FR-7, C8/C9/C12).
        let settlement = self.settle_maturity_and_exhaustion(
            clock,
            state,
            av,
            at_maturity,
            is_finite_gmwb,
            floor_rate.is_some(),
        )?;

        Ok(Some(ContractMonth {
            premium_payable,
            death_benefit,
            surrender_value,
            annual_lapse: base_annual_lapse,
            ending: settlement.ending,
            unit: DeferredAnnuityMonth {
                bom_account_value,
                withdrawal: w,
                withdrawal_surrender_charge: wd_charge,
                fund_growth,
                contract_charges,
                gmdb_fee,
                glwb_fee,
                gmab_fee,
                gmmb_fee,
                gmib_fee,
                gmab_topup,
                glwb_payment,
                glwb_maturity_payment: settlement.glwb_maturity_payment,
                gmib_payment: settlement.gmib_payment,
                matured_account_value: settlement.matured_account_value,
                surrender_charge,
                eom_account_value: av,
            },
        }))
    }

    fn flows(&self, unit: &DeferredAnnuityMonth, d: &Decrements) -> DeferredAnnuityFlows {
        DeferredAnnuityFlows {
            bom_account_value: unit.bom_account_value,
            withdrawal: d.bom * unit.withdrawal,
            withdrawal_surrender_charge: d.bom * unit.withdrawal_surrender_charge,
            fund_growth: d.bom * unit.fund_growth,
            contract_charges: d.bom * unit.contract_charges,
            gmdb_fee: d.bom * unit.gmdb_fee,
            glwb_fee: d.bom * unit.glwb_fee,
            gmab_fee: d.bom * unit.gmab_fee,
            gmmb_fee: d.bom * unit.gmmb_fee,
            gmib_fee: d.bom * unit.gmib_fee,
            gmab_topup: d.bom * unit.gmab_topup,
            glwb_payment: d.bom * unit.glwb_payment + d.eom * unit.glwb_maturity_payment,
            gmib_payment: d.eom * unit.gmib_payment,
            av_released_at_maturity: d.eom * unit.matured_account_value,
            surrender_charge_income: d.lapses * unit.surrender_charge,
            eom_account_value: unit.eom_account_value,
        }
    }
}

/// Result of step 6 maturity / exhaustion settlement (C12).
struct MaturitySettlement {
    ending: Option<Ending>,
    matured_account_value: f64,
    gmib_payment: f64,
    glwb_maturity_payment: f64,
}

impl DeferredAnnuityFamily<'_> {
    fn settle_maturity_and_exhaustion(
        &self,
        clock: &PolicyClock,
        state: &mut DeferredAnnuityState,
        av: f64,
        at_maturity: bool,
        is_finite_gmwb: bool,
        has_floor: bool,
    ) -> ActuarialResult<MaturitySettlement> {
        let spec = self.spec;
        let month = clock.policy_month;
        let year = clock.policy_year();
        let guarantee_owed = match &spec.glwb {
            Some(g) if g.finite_balance => state.gmwb_balance > 1e-3,
            Some(g) => state.depleted && (spec.issue_age >= g.for_life_min_age || state.gwb > 0.0),
            None => false,
        };
        let mut matured_account_value = 0.0;
        let mut gmib_payment = 0.0;
        let mut glwb_maturity_payment = 0.0;
        let ending = if at_maturity && spec.gmmb.is_some() {
            matured_account_value = av;
            Some(Ending::Matures {
                benefit: av.max(state.gmmb_base),
            })
        } else if at_maturity && let Some(gmib) = &spec.gmib {
            // `spec/va-rider-extensions` FR-7 & C8: at maturity month `T * 12`
            // (end of policy year `T`), attained age is `x + T`, which
            // corresponds to `start_policy_year = year + 1` (since
            // `get_effective_mortality_rate` defines attained age as
            // `issue_age + policy_year - 1`).
            let payout_start_py = year + 1;
            let payout_start_cy = clock.calendar_year().map(|cy| cy + 1);
            let a_guar = life_annuity_factor(
                self.annuitization_mortality,
                self.annuitization_underwriting,
                spec.issue_age,
                payout_start_py,
                payout_start_cy,
                gmib.guaranteed_rate,
            )?;
            let r_val = gmib
                .valuation_discount_rate
                .unwrap_or(self.valuation_discount_rate);
            let a_val = life_annuity_factor(
                self.annuitization_mortality,
                self.annuitization_underwriting,
                spec.issue_age,
                payout_start_py,
                payout_start_cy,
                r_val,
            )?;
            let rg = if a_guar > 0.0 { 1.0 / a_guar } else { 0.0 };
            let v_ib = state.gmib_base * rg * a_val;
            matured_account_value = av;
            match gmib.settlement {
                GmibSettlement::LumpSumPv => {
                    gmib_payment = gmib.election_rate * (v_ib - av).max(0.0);
                    Some(Ending::Matures { benefit: av })
                }
                GmibSettlement::LifeAnnuityStream => {
                    if gmib.election_rate > 0.0 && v_ib > av {
                        let annual_payment = state.gmib_base * rg;
                        state.annuitized = true;
                        state.annuitization_month = Some(month);
                        state.annual_annuity_payment = annual_payment;
                        state.account_value = 0.0;
                        if let CreditState::SeparateAccount { subaccounts } = &mut state.credit {
                            for v in subaccounts.iter_mut() {
                                *v = 0.0;
                            }
                        }
                        gmib_payment = annual_payment;
                        None
                    } else {
                        Some(Ending::Matures { benefit: av })
                    }
                }
            }
        } else if at_maturity && is_finite_gmwb {
            // `docs/specs/va_rider_extensions.md` §2.2 & C9: at contract
            // maturity, policyholder account value settles via `maturity_benefit`
            // and any remaining guarantee shortfall `max(gmwb_balance - AV, 0)`
            // settles via `glwb_payment` (`40517000`).
            glwb_maturity_payment = (state.gmwb_balance - av).max(0.0);
            state.gmwb_balance = 0.0;
            state.gwb = 0.0;
            matured_account_value = av;
            Some(Ending::Matures { benefit: av })
        } else {
            let exhausted = av <= 0.0
                && state.gmdb_base <= 0.0
                && (state.gmab_base <= 0.0 || state.maturity_month.is_none())
                && state.gmmb_base <= 0.0
                && state.gmib_base <= 0.0
                && !guarantee_owed;
            // DQ-2(b): an account emptied while its floor is above zero pays
            // the floor to the month's survivors, then retires.
            if !exhausted {
                None
            } else if has_floor && state.mgsv > 0.0 {
                Some(Ending::Matures {
                    benefit: state.mgsv,
                })
            } else {
                Some(Ending::Expires)
            }
        };
        Ok(MaturitySettlement {
            ending,
            matured_account_value,
            gmib_payment,
            glwb_maturity_payment,
        })
    }
}

/// Apply configured benefit-base growth across all elected riders (C12).
///
/// Under finite-balance GMWB (C9), roll-ups and step-ups that raise `gwb` also
/// increase the remaining guaranteed cumulative pool `gmwb_balance` by the same
/// delta (`new_gwb - prev_gwb`) while the pool is active.
fn apply_all_rider_growth(
    spec: &DeferredAnnuitySpec,
    state: &mut DeferredAnnuityState,
    month: u32,
    anniversary: bool,
    attained_age: u32,
) {
    let apply_one = |growth: BenefitBaseGrowth,
                     base: f64,
                     initial: f64,
                     av: f64,
                     has_wd: bool,
                     override_rate: Option<f64>| {
        growth.apply(
            base,
            av,
            initial,
            month,
            anniversary,
            attained_age,
            has_wd,
            override_rate,
        )
    };
    let av = state.account_value;
    let has_wd = state.has_withdrawn;
    let ov = state.per_policy_rollup_rate;
    if let Some(gmdb) = &spec.gmdb {
        state.gmdb_base = apply_one(
            gmdb.growth,
            state.gmdb_base,
            state.initial_gmdb_base,
            av,
            has_wd,
            ov,
        );
    }
    if let Some(gmab) = &spec.gmab
        && state.maturity_month.is_some()
    {
        state.gmab_base = apply_one(
            gmab.growth,
            state.gmab_base,
            state.initial_gmab_base,
            av,
            has_wd,
            ov,
        );
    }
    if let Some(gmmb) = &spec.gmmb {
        state.gmmb_base = apply_one(
            gmmb.growth,
            state.gmmb_base,
            state.initial_gmmb_base,
            av,
            has_wd,
            ov,
        );
    }
    if let Some(gmib) = &spec.gmib {
        state.gmib_base = apply_one(
            gmib.growth,
            state.gmib_base,
            state.initial_gmib_base,
            av,
            has_wd,
            ov,
        );
    }
    if let Some(glwb) = &spec.glwb {
        let prev_gwb = state.gwb;
        state.gwb = apply_one(
            glwb.growth,
            state.gwb,
            state.initial_gwb_base,
            av,
            has_wd,
            ov,
        );
        if glwb.finite_balance {
            // C9: during deferral (before withdrawals begin), roll-up / step-up
            // grows the guaranteed withdrawal pool alongside `gwb`. Once
            // withdrawals start (`has_withdrawn == true`), the finite pool is
            // locked so it strictly draws down to exhaustion rather than
            // turning into an unbounded perpetual stream.
            if !has_wd && state.gwb > prev_gwb && state.gmwb_balance > 0.0 {
                state.gmwb_balance += state.gwb - prev_gwb;
            }
        } else if has_wd && state.gwb > prev_gwb {
            // Under non-finite GLWB, if step-up/roll-up grew the GWB after
            // withdrawals started, ratchet GAWA in sync.
            state.gawa = state.gawa_pct * state.gwb;
            if anniversary {
                state.gawa_remaining = state.gawa;
            }
        }
    }
}

/// Assess a single rider fee on its configured basis and cadence, capped at AV (C12).
#[inline]
fn charge_rider_fee(
    av: &mut f64,
    month: u32,
    active: bool,
    fee_rate: f64,
    fee_frequency: FeeFrequency,
    fee_basis: FeeBasis,
    benefit_base: f64,
) -> f64 {
    if !active || fee_rate <= 0.0 || !fee_frequency.falls_due(month) {
        return 0.0;
    }
    let base = fee_basis.dollar_base(benefit_base, *av);
    let fee = (fee_rate / fee_frequency.per_year() * base).min(*av);
    *av -= fee;
    fee
}

/// The option's gross monthly return this policy month: the deterministic
/// annual rate to a month, or the scenario's value for the month on the
/// VUL path's indexing (entry `policy_month − 1`).
///
/// Fails loudly with `ActuarialError::MissingData` when `class` is absent or
/// the scenario series ends before `policy_month`, and `ActuarialError::Validation`
/// on non-finite returns or deterministic annual returns `< -1.0`.
pub fn gross_monthly_return(
    returns: &VulReturnAssumption,
    class: AssetClass,
    policy_month: u32,
) -> ActuarialResult<f64> {
    checked_gross_monthly_return(returns, class, policy_month, "separate_account")
}

/// Checked monthly gross return lookup for separate-account and RILA scenario
/// paths: returns `Err(ActuarialError::MissingData)` instead of silently
/// substituting `0.0` when `class` is absent or the scenario series ends before
/// `policy_month`, and `Err(ActuarialError::Validation)` on non-finite values.
pub(super) fn checked_gross_monthly_return(
    returns: &VulReturnAssumption,
    class: AssetClass,
    policy_month: u32,
    product_code: &str,
) -> ActuarialResult<f64> {
    let idx = policy_month.saturating_sub(1) as usize;
    match returns {
        VulReturnAssumption::Deterministic { returns, .. } => {
            let annual = returns.get(&class).copied().ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "{product_code}: missing deterministic return for {class:?} at month {policy_month}"
                ))
            })?;
            if !annual.is_finite() || annual < -1.0 {
                return Err(ActuarialError::Validation(format!(
                    "{product_code}: invalid deterministic annual return ({annual}) for {class:?} \
                     at month {policy_month} (must be finite and >= -1.0)"
                )));
            }
            Ok(monthly_equivalent(annual))
        }
        VulReturnAssumption::Scenario { return_series, .. } => {
            let series = return_series.get(&class).ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "{product_code}: scenario return series missing asset class {class:?}"
                ))
            })?;
            let r = series.get(idx).copied().ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "{product_code}: scenario return series for {class:?} has {} months, \
                     shorter than policy_month {policy_month}",
                    series.len()
                ))
            })?;
            if !r.is_finite() {
                return Err(ActuarialError::Validation(format!(
                    "{product_code}: non-finite scenario monthly return ({r}) for {class:?} \
                     at month {policy_month}"
                )));
            }
            Ok(r)
        }
        VulReturnAssumption::SharedScenario {
            series,
            month_offset,
            ..
        } => {
            let offset_idx = policy_month
                .saturating_sub(1)
                .checked_sub(*month_offset)
                .ok_or_else(|| {
                    ActuarialError::MissingData(format!(
                        "{product_code}: shared scenario lookup at policy_month {policy_month} \
                         precedes month_offset {month_offset}"
                    ))
                })? as usize;
            let s = series.get(class).ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "{product_code}: shared scenario return series missing asset class {class:?}"
                ))
            })?;
            let r = s.get(offset_idx).copied().ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "{product_code}: shared scenario return series for {class:?} has {} months, \
                     shorter than offset index {offset_idx} (policy_month {policy_month}, \
                     month_offset {month_offset})",
                    s.len()
                ))
            })?;
            if !r.is_finite() {
                return Err(ActuarialError::Validation(format!(
                    "{product_code}: non-finite shared scenario monthly return ({r}) for {class:?} \
                     at month {policy_month}"
                )));
            }
            Ok(r)
        }
        VulReturnAssumption::Blended { .. } => Err(ActuarialError::Validation(format!(
            "{product_code}: Blended return path carries no per-class series for {class:?}"
        ))),
    }
}

/// The family's crediting terms disagree with its spec's crediting.
pub(super) fn crediting_mismatch(spec: &DeferredAnnuitySpec) -> ActuarialError {
    ActuarialError::Validation(format!(
        "{}: the policy's crediting terms do not match the product's crediting",
        spec.product_code
    ))
}

/// DEC-3: `Σ alloc × (1 + g_m)(1 − e_m)` over the policy's options.
pub fn fund_factor(
    options: &[SeparateAccountOption],
    allocation: &HashMap<AssetClass, f64>,
    returns: &VulReturnAssumption,
    policy_month: u32,
) -> ActuarialResult<f64> {
    // Summed in a FIXED order — `AssetClass::ALL`, declaration order — not
    // in the allocation map's (avoids HashMap random-seed summation drift).
    let mut exp_by_class = [0.0_f64; AssetClass::COUNT];
    for opt in options.iter().rev() {
        exp_by_class[opt.class.index()] = opt.expense_annual;
    }
    let mut total = 0.0;
    for class in AssetClass::ALL {
        let Some(&share) = allocation.get(&class) else {
            continue;
        };
        if !share.is_finite() {
            return Err(ActuarialError::Validation(format!(
                "non-finite allocation share ({share}) for {class:?} at month {policy_month}"
            )));
        }
        if share == 0.0 {
            continue;
        }
        let g = gross_monthly_return(returns, class, policy_month)?;
        let e = monthly_equivalent(exp_by_class[class.index()]);
        total += share * (1.0 + g) * (1.0 - e);
    }
    Ok(total)
}

/// Scale a split so it sums to `total`, preserving its weights.
///
/// This is what every step of the month except growth does to the account
/// value — the premium, the withdrawal, the contract charges and both
/// rider fees are all pro rata — and it is lifelib's own convention,
/// stated in its `sa_pp_at` docstring: a withdrawal and a unit
/// cancellation both scale the subaccount by `(1 − amount / AV)`, so
/// neither moves the value weights. Doing them as one scale at the end
/// rather than five in sequence is the same arithmetic with one rounding
/// instead of five.
///
/// A split summing to zero cannot be scaled to a non-zero total — there
/// are no weights left to preserve — so it is left alone and the caller's
/// debug assertion catches it. In practice the account is depleted there
/// and `total` is zero too.
fn rescale_split(split: &mut [f64], total: f64) {
    let sum: f64 = split.iter().sum();
    if sum <= 0.0 {
        return;
    }
    let k = total / sum;
    for v in split.iter_mut() {
        *v *= k;
    }
}

#[cfg(test)]
mod tests;
