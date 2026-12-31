//! Projection output structures.

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::category_map::CategoryMap;

use super::fund_bucket;
use super::nlg::CgBucketPeriodDetail;

// ============================================================================

/// Monthly projection output for a single period
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MonthlyPeriod {
    /// Policy month (1-indexed)
    pub month: u32,
    /// Beginning of month account value
    pub bom_account_value: f64,
    /// Beginning of month in-force
    pub bom_inforce: f64,
    /// Premium collected
    pub premium: f64,
    /// COI charge deducted
    pub coi_charge: f64,
    /// Assessed COI the account value could not pay this month; pool-level.
    /// Collected COI = `coi_charge − coi_charge_shortfall`, which is what
    /// posts as income (`item_amount`).
    #[serde(default)]
    pub coi_charge_shortfall: f64,
    /// The same for premium loads and expense charges.
    #[serde(default)]
    pub expense_charges_shortfall: f64,
    /// Uncollectable charges a premium collected this month — prior months'
    /// shortfall, one pot, not re-split by charge (actuary, 2026-09-30);
    /// pool-level.
    #[serde(default)]
    pub uncollectable_charges_collected: f64,
    /// Expense charges deducted: M&E and administration, the charges on the
    /// account value itself.
    ///
    /// A rider fee is **not** here. It is charged on a guaranteed benefit base
    /// rather than on the account value, posts to its own account, and is
    /// carried by `gmdb_fee` / `glwb_fee` (`spec/glwb-rider` FR-7). Until
    /// 2026-09-17 the VA's period summed the GMDB fee into this field.
    pub expense_charges: f64,
    /// The GMDB rider fee: the annual rate on the death-benefit base, this
    /// month's share, in force applied. Zero on a contract with no such rider,
    /// which is every product but the variable annuity.
    #[serde(default)]
    pub gmdb_fee: f64,
    /// The GLWB rider fee: the annual rate on the guaranteed withdrawal
    /// balance, this month's share, in force applied.
    #[serde(default)]
    pub glwb_fee: f64,
    /// A guaranteed living-benefit payment — the insurer's own money, paid
    /// under a GLWB rider once the account value is gone.
    #[serde(default)]
    pub glwb_payment: f64,
    /// The GMAB rider fee deducted from account value (`spec/va-rider-extensions` FR-5).
    #[serde(default)]
    pub gmab_fee: f64,
    /// The GMMB rider fee deducted from account value (`spec/va-rider-extensions` FR-6).
    #[serde(default)]
    pub gmmb_fee: f64,
    /// The GMIB rider fee deducted from account value (`spec/va-rider-extensions` FR-7).
    #[serde(default)]
    pub gmib_fee: f64,
    /// Insurer top-up credited into account value when `AV < gmab_base` at GMAB maturity.
    #[serde(default)]
    pub gmab_topup: f64,
    /// GMIB insurer living-benefit payout (`LumpSumPv` maturity shortfall or
    /// `LifeAnnuityStream` periodic income; `spec/va-rider-extensions` FR-7).
    #[serde(default)]
    pub gmib_payment: f64,
    /// Projected **company** expense for the month that is a candidate for
    /// GAAP capitalization — the rows flagged `deferrable`.
    ///
    /// Not to be confused with `expense_charges`, which is the charge deducted
    /// from the policyholder's account value. That is the company's revenue
    /// under GAAP and neither revenue nor benefit under statutory; this is what
    /// the company actually spends. Zero unless the resolved assumptions carry
    /// an expense component.
    #[serde(default)]
    pub acquisition_expense: f64,
    /// Projected company expense for the month that is a period cost on both
    /// bases — everything not flagged `deferrable`.
    #[serde(default)]
    pub maintenance_expense: f64,
    /// Interest credited
    pub interest_credited: f64,
    /// Death benefit for this period
    pub death_benefit: f64,
    /// Death claims paid (mortality * db)
    pub death_claims: f64,
    /// Surrender value
    pub surrender_value: f64,
    /// Surrender benefits paid (lapse * sv)
    pub surrender_benefits: f64,
    /// End of month account value
    pub eom_account_value: f64,
    /// End of month in-force
    pub eom_inforce: f64,
    /// Monthly mortality rate applied this period
    pub mortality_rate: f64,
    /// Monthly lapse rate applied this period
    pub lapse_rate: f64,
    /// Account value released at death (pool AV exiting with dying lives)
    pub av_released_at_death: f64,
    /// Account value released at lapse (pool AV exiting with lapsing lives)
    pub av_released_at_lapse: f64,
    /// Account value released at contract maturity (`spec/va-rider-extensions` FR-6)
    #[serde(default)]
    pub av_released_at_maturity: f64,
    /// Present value of net cash flows
    pub present_value: f64,
    /// Inner loop reserve values by basis name (e.g., "statutory" → 12345.67).
    /// Empty when no inner loops are configured.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub reserves: HashMap<String, f64>,
    /// Projected company expense by **category** — one entry per category,
    /// which is one per ledger account, which is one per accounting treatment.
    ///
    /// Grouped for the same reason `reserves` is: a column per category would
    /// hardcode the category list into every struct and table it passes
    /// through.
    /// `acquisition_expense` and `maintenance_expense` remain the GAAP split
    /// summed from these; this is the detail beneath them.
    ///
    /// Empty when the assumption is authored as rows rather than categories.
    #[serde(default, skip_serializing_if = "CategoryMap::is_empty")]
    pub expenses_by_category: CategoryMap,
    /// Commission paid by **category** — first year, renewal — one entry per
    /// `[[commissions.categories]]`, which is one per ledger account.
    ///
    /// Grouped for the same reason `expenses_by_category` is. Empty until a
    /// bundle states categories; the row form was never computed at all, so
    /// there is no scalar predecessor to keep in step.
    #[serde(default, skip_serializing_if = "CategoryMap::is_empty")]
    pub commissions_by_category: CategoryMap,
    /// Per-bucket detail for this period (IUL reporting).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bucket_detail: Vec<fund_bucket::BucketPeriodDetail>,
    /// Whether the no-lapse guarantee is active this period.
    #[serde(default)]
    pub nlg_active: bool,
    /// Shadow account values at end of period (one per shadow account).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shadow_account_values: Vec<f64>,
    /// The loan owed at the end of the period, accrued interest included,
    /// pool-level: what the loan asset carries. Whole life and UL alike
    /// (`spec/policy-loans` D-9, `spec/ul-loans` REQ-501).
    #[serde(default)]
    pub loan_balance: f64,
    /// Loan interest charged this period, pool-level. Capitalised onto the
    /// loan, not cash.
    #[serde(default)]
    pub loan_interest: f64,
    /// The month the loan passed its notice threshold and the policy was
    /// surrendered for it (`spec/ul-loans` REQ-401, `spec/policy-loans` Q-7).
    #[serde(default)]
    pub overloan: bool,
    /// Realized discrete decrement outcome under `DecrementMode::DiscreteStochastic`;
    /// `ExpectedFractional` (default, omitted from JSON) under fractional survivorship (`#451`).
    #[serde(
        default,
        skip_serializing_if = "actuarial_math::policy_month::RealizedDecrement::is_expected_fractional"
    )]
    pub realized_decrement: actuarial_math::policy_month::RealizedDecrement,
    /// Maturity benefit paid this period, gross: the loan it settles is in
    /// `loan_released_at_maturity` (`spec/ul-loans` REQ-303).
    #[serde(default)]
    pub maturity_benefit: f64,
    /// Withdrawal amount this period (gross, before fees and surrender charges).
    #[serde(default)]
    pub withdrawal_amount: f64,
    /// Surrender charge applied to the withdrawal (on excess over free amount).
    #[serde(default)]
    pub withdrawal_surrender_charge: f64,
    /// Fee charged for the withdrawal.
    #[serde(default)]
    pub withdrawal_fee: f64,
    /// CG bucket waterfall detail (audit policies only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cg_detail: Option<Box<CgBucketPeriodDetail>>,
    /// IRC §7702 tax qualification: whether the policy passes this period.
    #[serde(default)]
    pub tax_7702_qualifies: bool,
    /// 7702 test limit: NSP limit (CVAT) or premium limit (GPT).
    #[serde(default)]
    pub tax_7702_limit: f64,
    /// 7702 test actual: cash value (CVAT) or cumulative premiums (GPT).
    #[serde(default)]
    pub tax_7702_actual: f64,
    /// 7702 excess amount (actual - limit, 0 if passing).
    #[serde(default)]
    pub tax_7702_excess: f64,
    /// Premium returned to the policyholder this month because accepting
    /// it would have violated the GPT limit (per-contract, pool-level).
    /// Zero for CVAT products and for any month where the requested
    /// premium fit within the GPT corridor.
    #[serde(default)]
    pub premium_refund: f64,
    /// The part of `premium` an ISWL fund paid under the premium offset
    /// (vanishing premium), pool-level (`spec/iswl` REQ-204). A transfer out
    /// of the fund, not cash. Zero when the policyholder paid, and for every
    /// product other than ISWL.
    #[serde(default)]
    pub premium_from_fund: f64,
    /// The gross premium an ISWL fund was credited with this month,
    /// pool-level, before its loads and COI (`spec/iswl` T-301). Includes a
    /// premium the fund itself paid. Zero for every product other than ISWL.
    #[serde(default)]
    pub premium_to_fund: f64,
    /// The change in the charges an ISWL fund was assessed and could not
    /// recognise as income, pool-level and signed (`spec/iswl` REQ-106,
    /// T-301): the month's COI and load excess, less the negative fund that
    /// dying and lapsing policies take with them. Zero for every product
    /// other than ISWL.
    #[serde(default)]
    pub uncollected_fund_charges: f64,
    /// ISWL's guaranteed cash value per policy in force this month
    /// (`spec/iswl` REQ-202): a rate, as `death_benefit` is. The surrender
    /// value is `max(GCV, fund)`. Zero for every product other than ISWL.
    #[serde(default)]
    pub guaranteed_cash_value: f64,
    /// Amount by which the specified death benefit was raised this
    /// month to keep the CVAT corridor satisfied after the incoming
    /// premium is applied. Zero for GPT products and for months where
    /// no adjustment was required.
    #[serde(default)]
    pub cvat_db_increase: f64,
    /// Additional premium applied this month by the lapse-prevention feature
    /// above the stated premium from the active `PremiumStrategy`.
    ///
    /// Zero when the feature is off (`lapse_prevention = None` on assumptions),
    /// zero when the policy would not lapse without top-up, or the computed
    /// top-up after applying the configured cap.
    ///
    /// The value recorded here is the CAPPED amount actually applied to the
    /// cycle. When the cap is binding, `lapse_prevention_gap > lapse_prevention_top_up`
    /// and shortfall = `lapse_prevention_gap - lapse_prevention_top_up`.
    #[serde(default)]
    pub lapse_prevention_top_up: f64,
    /// Raw lapse-prevention gap before the cap is applied.
    ///
    /// Zero when the feature is off, when no top-up is needed this month,
    /// or when the computed gap is zero. When non-zero, the cap was binding
    /// if and only if `lapse_prevention_gap > lapse_prevention_top_up`.
    ///
    /// Shortfall (budget shortfall due to the cap) = `lapse_prevention_gap -
    /// lapse_prevention_top_up`. Populated by the engine from the second
    /// element of `compute_lapse_prevention_top_up`'s return tuple.
    #[serde(default)]
    pub lapse_prevention_gap: f64,
    /// Fraction of the scheduled premium withheld this month by the
    /// premium-suspension behavior assumption (`1 − paying_fraction`).
    ///
    /// Zero (the neutral default) when premium suspension is unconfigured or
    /// the policy is in its full-pay durations; `1.0` when the scheduled
    /// premium is fully suspended. The remitted scheduled premium is
    /// `scheduled × (1 − premium_suspended_share)` (before any lapse-prevention
    /// top-up). See `spec/premium-suspension`.
    #[serde(default)]
    pub premium_suspended_share: f64,
    /// Par WL's dividends paid in cash this month, pool-level (`spec/par-wl`
    /// D-11): the cash share at the anniversary, the pro-rata dividend to
    /// deaths and the final dividend at maturity. Cash leaving the assets.
    /// Zero for every other product.
    #[serde(default)]
    pub dividend_paid_cash: f64,
    /// Par WL's dividends applied to the two deposits (premium reduction and
    /// accumulate), pool-level: dividend expense credited to a deposit
    /// liability, not cash. Zero for every other product.
    #[serde(default)]
    pub dividend_to_deposit: f64,
    /// Par WL's dividends applied to paid-up additions, pool-level: dividend
    /// expense that is also a single premium. Zero for every other product.
    #[serde(default)]
    pub dividend_to_pua: f64,
    /// Par WL's dividends applied to one-year term, pool-level, as
    /// `dividend_to_pua`. Zero for every other product.
    #[serde(default)]
    pub dividend_to_oyt: f64,
    /// Par WL's deposits paid out with deaths, surrenders and maturity,
    /// pool-level: the deposit liability paid in cash, on top of the
    /// insurance benefit (REQ-407). Zero for every other product.
    #[serde(default)]
    pub deposit_paid: f64,
    /// Par WL's month in detail (`spec/par-wl` D-11, REQ-507): the splits of
    /// the five items above, the dividend's components, the memo quantities,
    /// the layers in force and the reserve parts. Boxed so no other product's
    /// period carries its size. `None` for every other product.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub par_wl: Option<Box<ParWlPeriodDetail>>,
    /// A loan's advances this month, pool-level (`spec/policy-loans` D-9,
    /// `spec/ul-loans` O-1): cash out to the loan asset. Whole life and UL
    /// alike; zero for a product without loans.
    #[serde(default)]
    pub loan_advanced: f64,
    /// A whole-life loan's repayments this month, pool-level: cash in. Zero
    /// for every other product.
    #[serde(default)]
    pub loan_repaid: f64,
    /// The loan settled out of the month's death claims, pool-level. The
    /// claim is gross; the cash paid is the claim less this, plus any
    /// `loan_loss`. Zero for every other product.
    #[serde(default)]
    pub loan_released_at_death: f64,
    /// The loan settled out of the month's surrenders, an overloan's included
    /// (DQ-2), pool-level. Zero for every other product.
    #[serde(default)]
    pub loan_released_at_surrender: f64,
    /// The loan settled out of the maturity benefit, pool-level. Zero for
    /// every other product.
    #[serde(default)]
    pub loan_released_at_maturity: f64,
    /// The loan a benefit was too small to settle (Q-2), pool-level: cash the
    /// floored payout did not pay. Zero for every other product.
    #[serde(default)]
    pub loan_loss: f64,
    /// A loan's month in detail (`spec/policy-loans` D-9; UL's per
    /// `spec/ul-loans` Q-2, with its balance in `capitalised_interest` and its
    /// CSV in `value`). Boxed, as `par_wl`, so no other product's period
    /// carries its size. `None` for a policy with no loan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_loan: Option<Box<LoanPeriodDetail>>,
    /// End-of-period state snapshot for checkpointing and persistence.
    /// Only populated when `capture_snapshots` is enabled on assumptions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Box<PeriodSnapshot>>,
}

/// A whole-life loan's month in detail (`spec/policy-loans` D-9).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LoanPeriodDetail {
    /// The balance's three parts at the end of the month, per policy:
    /// advanced and not repaid, interest capitalised at past anniversaries,
    /// interest accrued since the last (REQ-102).
    pub principal: f64,
    pub capitalised_interest: f64,
    pub accrued_interest: f64,
    /// The month's loan value and target principal, per policy (REQ-203,
    /// REQ-202). Zero when no reset ran.
    pub value: f64,
    pub target: f64,
    /// At overloan, the gross surrender value paid to the survivors,
    /// pool-level: the part of `surrender_benefits` an overloan paid (DQ-2).
    pub overloan_surrender_benefit: f64,
}

/// Par WL's month in detail (`spec/par-wl` D-11, REQ-507), pool-level unless
/// it says otherwise. Each split sums exactly to its `MonthlyPeriod` item.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ParWlPeriodDetail {
    /// `dividend_paid_cash`'s parts: the anniversary's cash share, the
    /// pro-rata dividend to deaths (REQ-406), the final dividend at maturity.
    pub dividend_cash_at_anniversary: f64,
    pub dividend_at_death: f64,
    pub dividend_at_maturity: f64,
    /// `dividend_to_deposit`'s parts.
    pub dividend_to_premium_reduction: f64,
    pub dividend_to_accumulate: f64,
    /// `deposit_paid`'s parts.
    pub deposit_paid_at_death: f64,
    pub deposit_paid_at_lapse: f64,
    pub deposit_paid_at_maturity: f64,
    /// Face bought this month: memo quantities, not money (REQ-508).
    pub pua_face_bought: f64,
    pub oyt_bought: f64,
    /// The dividend paid this month by component, before the floors.
    pub interest_component: f64,
    pub mortality_component: f64,
    pub expense_component: f64,
    /// The same, each floored at zero (REQ-107).
    pub interest_component_floored: f64,
    pub mortality_component_floored: f64,
    pub expense_component_floored: f64,
    /// The month's expense on the dividend bundle (D-9): memo, never a
    /// statement item. The actual is `acquisition_expense` +
    /// `maintenance_expense`.
    pub expected_expense: f64,
    /// The scale the policy has taken up: rates, not scaled.
    pub scale_interest_rate: f64,
    pub scale_expense_per_unit: f64,
    /// Per policy, not scaled: the layers in force.
    pub pua_face_in_force: f64,
    pub pua_cash_value: f64,
    pub oyt_in_force: f64,
    /// The reserve parts after the month (D-12); the base is in `reserves`.
    pub reserve_pua: f64,
    pub reserve_oyt: f64,
    /// The dividend earned so far this year (REQ-603): its own liability.
    pub dividend_liability: f64,
}

// ============================================================================
// Period State Snapshot
// ============================================================================

/// Serializable end-of-month state snapshot for a single policy.
///
/// Captures the minimal state needed to restart a projection from this month
/// or to answer point-in-time queries. Not a full clone of `PolicyState` —
/// a clean, purpose-built checkpoint.
///
/// Generated by `PolicyState::snapshot()` during `RecordEndOfPeriod` when
/// `capture_snapshots` is enabled.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PeriodSnapshot {
    pub policy_month: u32,
    pub attained_age_months: u32,
    pub account_value: f64,
    pub cumulative_premiums: f64,
    pub tax_basis: f64,
    pub death_benefit: f64,
    pub surrender_value: f64,
    pub inforce: f64,
    // Loan state
    #[serde(default)]
    pub loan_balance: f64,
    #[serde(default)]
    pub loaned_av: f64,
    // NLG state
    #[serde(default)]
    pub nlg_active: bool,
    #[serde(default)]
    pub nlg_ever_failed: bool,
    #[serde(default)]
    pub nlg_accumulated_value: f64,
    // Tax qualification
    #[serde(default)]
    pub tax_7702_qualifies: bool,
    #[serde(default)]
    pub tax_7702_cumulative_glp: f64,
    // Bucket values (compact representation)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bucket_values: Vec<BucketSnapshotEntry>,
    /// Issue year for a generational mortality table; absent when the
    /// state has none, so older snapshots read back unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_year: Option<u32>,
}

/// Compact bucket state for a snapshot — just the identity and value.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BucketSnapshotEntry {
    pub bucket_id: String,
    pub kind: String,
    pub value: f64,
}

impl MonthlyPeriod {
    /// This period's amount for one [`ProjectionItem`].
    ///
    /// The binding between the accounting vocabulary and the UL cycle's output
    /// struct. It lives here rather than beside `ProjectionItem` because which
    /// field holds which quantity is UL mechanics (ADR-004).
    ///
    /// Total by construction: the match has an arm per item, so an item added
    /// to the vocabulary fails to compile until it is bound to a field. That
    /// is the property the aggregator relies on — it can ask for every item
    /// without carrying a list of its own.
    pub fn item_amount(&self, item: actuarial_math::product::ProjectionItem) -> f64 {
        use actuarial_math::product::ProjectionItem as I;
        match item {
            // The partition. `month` is the POLICY month, 1-indexed, so the
            // first policy year is months 1-12. These two always sum to
            // `premium`, which the coverage test checks at the boundaries.
            I::FirstYearPremium if self.month <= 12 => self.premium,
            I::FirstYearPremium => 0.0,
            I::RenewalPremium if self.month > 12 => self.premium,
            I::RenewalPremium => 0.0,
            // Collected, not assessed: charges the account value could not
            // pay are uncollectable, not income.
            I::CoiCharge => self.coi_charge - self.coi_charge_shortfall,
            I::ExpenseCharges => self.expense_charges - self.expense_charges_shortfall,
            I::GmdbFee => self.gmdb_fee,
            I::GlwbFee => self.glwb_fee,
            I::GmabFee => self.gmab_fee,
            I::GmmbFee => self.gmmb_fee,
            I::GmibFee => self.gmib_fee,
            I::UncollectableChargesCollected => self.uncollectable_charges_collected,
            I::GlwbPayment => self.glwb_payment,
            I::GmabTopup => self.gmab_topup,
            I::GmibPayment => self.gmib_payment,
            I::LoanInterest => self.loan_interest,
            I::WithdrawalFee => self.withdrawal_fee,
            I::WithdrawalSurrenderCharge => self.withdrawal_surrender_charge,
            I::LapsePreventionTopUp => self.lapse_prevention_top_up,
            I::InterestCredited => self.interest_credited,
            I::DeathClaims => self.death_claims,
            I::SurrenderBenefits => self.surrender_benefits,
            I::MaturityBenefit => self.maturity_benefit,
            I::WithdrawalAmount => self.withdrawal_amount,
            I::PremiumRefund => self.premium_refund,
            I::AcquisitionExpense => self.acquisition_expense,
            I::MaintenanceExpense => self.maintenance_expense,
            I::AvReleasedAtDeath => self.av_released_at_death,
            I::AvReleasedAtLapse => self.av_released_at_lapse,
            I::AvReleasedAtMaturity => self.av_released_at_maturity,
            I::PremiumFromFund => self.premium_from_fund,
            I::PremiumToFund => self.premium_to_fund,
            I::UncollectedFundCharges => self.uncollected_fund_charges,
            I::DividendPaidCash => self.dividend_paid_cash,
            I::DividendToDeposit => self.dividend_to_deposit,
            I::DividendToPua => self.dividend_to_pua,
            I::DividendToOyt => self.dividend_to_oyt,
            I::DepositPaid => self.deposit_paid,
            I::LoanAdvanced => self.loan_advanced,
            I::LoanRepaid => self.loan_repaid,
            I::LoanReleasedAtDeath => self.loan_released_at_death,
            I::LoanReleasedAtSurrender => self.loan_released_at_surrender,
            I::LoanReleasedAtMaturity => self.loan_released_at_maturity,
            I::LoanLoss => self.loan_loss,
        }
    }

    /// Create a new period with initial values
    pub fn new(month: u32, bom_account_value: f64, bom_inforce: f64) -> Self {
        Self {
            month,
            bom_account_value,
            bom_inforce,
            ..Default::default()
        }
    }

    /// Calculate net cash flow for this period: premium in, every benefit
    /// out (death, surrender, and the maturity endowment on the final period).
    pub fn net_cash_flow(&self) -> f64 {
        self.premium - self.death_claims - self.surrender_benefits - self.maturity_benefit
    }
}

/// Complete projection results for a flexible product
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FlexibleProjection {
    /// Product identifier
    pub product_id: String,
    /// Monthly periods
    pub periods: Vec<MonthlyPeriod>,
    /// Total present value of premiums
    pub pv_premiums: f64,
    /// Total present value of death claims
    pub pv_death_claims: f64,
    /// Total present value of surrender benefits
    pub pv_surrender_benefits: f64,
    /// Total present value of the maturity endowment (zero unless the
    /// projection reached `maturity_age`).
    #[serde(default)]
    pub pv_maturity_benefits: f64,
    /// Net present value: premiums − death claims − surrenders − maturity
    pub npv: f64,
    /// Final account value
    pub final_account_value: f64,
    /// Termination reason (if policy terminated)
    pub termination_reason: Option<String>,
    /// When `PremiumStrategy::SolveToMaturity` was active and the planned
    /// premium was zero, this field holds the solved annual premium. `None`
    /// when: (a) the strategy was not SolveToMaturity, (b) the planned
    /// premium was non-zero (no solve was needed), or (c) solve failed
    /// and fell back to Level.
    ///
    /// The ALM / engine wiring layer reads this to confirm the solve ran
    /// and to record the solved premium for audit purposes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solved_premium: Option<f64>,
    /// `true` when `PremiumStrategy::SolveToMaturity` ran but the endowment
    /// target (CV ≥ DB at maturity) was unreachable within the IRC §7702 cap.
    /// The engine fell back to `Level` (using the planned premium or 0).
    /// The caller should emit `DiagnosticCategory::EndowmentNotAchievable`.
    #[serde(default)]
    pub endowment_not_achievable: bool,
}

impl FlexibleProjection {
    /// Create a new projection.
    ///
    /// Use [`with_capacity`] when the projection horizon is known —
    /// otherwise the periods Vec grows through 10+ reallocations
    /// (0→1→2→…→512→horizon) and copies all accumulated periods at
    /// each step. The hot-loop callers in `engine.rs` always know the
    /// horizon up front; they should call `with_capacity`.
    ///
    /// [`with_capacity`]: Self::with_capacity
    pub fn new(product_id: impl Into<String>) -> Self {
        Self {
            product_id: product_id.into(),
            ..Default::default()
        }
    }

    /// Create a new projection with `periods` pre-allocated to the
    /// requested capacity. Eliminates intermediate `Vec` reallocations
    /// during the per-month projection loop. Profiler-driven fix —
    /// the unallocated path showed up as ~35% of sequential samples
    /// in `RawVec::grow_one` + memmove.
    pub fn with_capacity(product_id: impl Into<String>, capacity: usize) -> Self {
        Self {
            product_id: product_id.into(),
            periods: Vec::with_capacity(capacity),
            ..Default::default()
        }
    }

    /// Add a period. `#[inline]`: avoids an extra per-month move of the large
    /// `MonthlyPeriod` struct (664 bytes on 64-bit targets; `spec/ul-march`).
    #[inline]
    pub fn add_period(&mut self, period: MonthlyPeriod) {
        self.periods.push(period);
    }

    /// Get the number of months projected
    pub fn num_months(&self) -> usize {
        self.periods.len()
    }

    /// Get final in-force probability
    pub fn final_inforce(&self) -> f64 {
        self.periods.last().map(|p| p.eom_inforce).unwrap_or(1.0)
    }

    /// Finalize projection totals.
    ///
    /// **Profiler-driven rewrite**: pre-fix this method made four
    /// sequential passes over `periods` — one for `present_value` (using
    /// a running pv_factor) and three more for the summary PVs (each
    /// calling `(1 + r).powi(-i)` per period). For 600 months × 3 passes
    /// × 10K policies, that was ~18M `powi` calls just in finalize.
    ///
    /// The single-pass version uses one running `pv_factor` (starts at
    /// 1.0, divides by `(1 + r)` each step) — equivalent to `(1 + r)^(-i)`
    /// at month i — and accumulates the four totals in lockstep with
    /// the per-period `present_value` assignment.
    pub fn finalize(&mut self, discount_rate_monthly: f64) {
        let mut pv_factor = 1.0;
        let mut pv_p = 0.0;
        let mut pv_dc = 0.0;
        let mut pv_sb = 0.0;
        let mut pv_mb = 0.0;
        let one_plus_r = 1.0 + discount_rate_monthly;

        for period in &mut self.periods {
            period.present_value = period.net_cash_flow() * pv_factor;
            pv_p += period.premium * pv_factor;
            pv_dc += period.death_claims * pv_factor;
            pv_sb += period.surrender_benefits * pv_factor;
            pv_mb += period.maturity_benefit * pv_factor;
            pv_factor /= one_plus_r;
        }

        self.pv_premiums = pv_p;
        self.pv_death_claims = pv_dc;
        self.pv_surrender_benefits = pv_sb;
        self.pv_maturity_benefits = pv_mb;
        self.npv = pv_p - pv_dc - pv_sb - pv_mb;

        if let Some(last) = self.periods.last() {
            self.final_account_value = last.eom_account_value;
        }
    }
}

// ============================================================================
// Solve-only projection result
// ============================================================================

/// Minimal result from a solve-only projection trial.
///
/// Returned by [`FlexibleProductEngine::project_ul_for_solve`]. Contains
/// only the maturity-month state that the bisection objective function
/// (`cv_minus_db_at_maturity`) needs to evaluate whether a trial premium
/// produces endowment. All per-month output bookkeeping is skipped.
///
/// # Fields
///
/// - `reached_maturity`: `true` when the projection reached the product's
///   maturity age. `false` when the policy lapsed (negative AV) or was
///   decremented out of force before maturity.
/// - `surrender_value`: cash value at the maturity month (EOM, net of
///   surrender charge and loan balance). Meaningful only when
///   `reached_maturity` is `true`.
/// - `death_benefit`: death benefit at the maturity month. Meaningful only
///   when `reached_maturity` is `true`.
#[derive(Debug, Clone)]
pub struct SolveMaturityState {
    /// Whether the projection reached the maturity age.
    pub reached_maturity: bool,
    /// Surrender value (CV) at the last month projected.
    pub surrender_value: f64,
    /// Death benefit at the last month projected.
    pub death_benefit: f64,
}

/// A `MonthlyPeriod` with **every** field populated, for the coverage tests.
///
/// Written as a complete struct literal with no `..Default::default()`, on
/// purpose. That makes it the compile-time gate on adding a field: a new field
/// fails to build here until someone fills it in, and only then does it become
/// visible to the classification and mirror tests that decide where it is
/// stored.
///
/// `MonthlyPeriod::default()` cannot do this job. Six fields carry
/// `skip_serializing_if` and are empty at default — `reserves`,
/// `expenses_by_category`, `bucket_detail`, `shadow_account_values`,
/// `cg_detail`, `snapshot` — so they vanish from the serialized form entirely.
/// Both totality tests ran against `default()` and were therefore blind to all
/// six. `expenses_by_category` was added in the expense-category work and
/// slipped past the very test written to catch it.
///
/// Deliberately `pub` rather than `#[cfg(test)] pub(crate)` — the pattern
/// `expenses::cycle_tests_support` uses — because the two checks it feeds live
/// in **different crates**: the classification test here, and the storage
/// mirror test in `insurance-core`. A crate-local fixture would mean two
/// fixtures, and two fixtures drift, which is the failure being fixed.
pub fn fully_populated_monthly_period() -> MonthlyPeriod {
    MonthlyPeriod {
        month: 1,
        bom_account_value: 1.0,
        bom_inforce: 1.0,
        premium: 1.0,
        coi_charge: 1.0,
        // Half uncollected, so the collected charge (the ledger item) stays
        // non-zero.
        coi_charge_shortfall: 0.5,
        expense_charges_shortfall: 0.5,
        uncollectable_charges_collected: 1.0,
        expense_charges: 1.0,
        gmdb_fee: 1.0,
        glwb_fee: 1.0,
        glwb_payment: 1.0,
        gmab_fee: 1.0,
        gmmb_fee: 1.0,
        gmib_fee: 1.0,
        gmab_topup: 1.0,
        gmib_payment: 1.0,
        acquisition_expense: 1.0,
        maintenance_expense: 1.0,
        interest_credited: 1.0,
        death_benefit: 1.0,
        death_claims: 1.0,
        surrender_value: 1.0,
        surrender_benefits: 1.0,
        eom_account_value: 1.0,
        eom_inforce: 1.0,
        mortality_rate: 1.0,
        lapse_rate: 1.0,
        av_released_at_death: 1.0,
        av_released_at_lapse: 1.0,
        av_released_at_maturity: 1.0,
        present_value: 1.0,
        reserves: HashMap::from([("k".to_string(), 1.0)]),
        expenses_by_category: CategoryMap::from([(Arc::from("k"), 1.0)]),
        commissions_by_category: CategoryMap::from([(Arc::from("k"), 1.0)]),
        bucket_detail: vec![Default::default()],
        nlg_active: true,
        shadow_account_values: vec![1.0],
        loan_balance: 1.0,
        loan_interest: 1.0,
        overloan: true,
        realized_decrement: actuarial_math::policy_month::RealizedDecrement::Died,
        maturity_benefit: 1.0,
        withdrawal_amount: 1.0,
        withdrawal_surrender_charge: 1.0,
        withdrawal_fee: 1.0,
        cg_detail: Some(Box::default()),
        tax_7702_qualifies: true,
        tax_7702_limit: 1.0,
        tax_7702_actual: 1.0,
        tax_7702_excess: 1.0,
        premium_refund: 1.0,
        premium_from_fund: 1.0,
        premium_to_fund: 1.0,
        uncollected_fund_charges: 1.0,
        guaranteed_cash_value: 1.0,
        cvat_db_increase: 1.0,
        lapse_prevention_top_up: 1.0,
        lapse_prevention_gap: 1.0,
        premium_suspended_share: 1.0,
        dividend_paid_cash: 1.0,
        dividend_to_deposit: 1.0,
        dividend_to_pua: 1.0,
        dividend_to_oyt: 1.0,
        deposit_paid: 1.0,
        par_wl: Some(Box::default()),
        loan_advanced: 1.0,
        loan_repaid: 1.0,
        loan_released_at_death: 1.0,
        loan_released_at_surrender: 1.0,
        loan_released_at_maturity: 1.0,
        loan_loss: 1.0,
        policy_loan: Some(Box::default()),
        snapshot: Some(Box::default()),
    }
}

/// The item inventory must cover every field of [`MonthlyPeriod`].
///
/// `ProjectionItem` (in `actuarial-math`) names the money-bearing quantities;
/// `EXCLUDED_FIELDS` names the rest with the reason each is not a flow. The
/// binding between that vocabulary and this struct is UL mechanics, so the
/// proof lives here rather than beside the vocabulary (ADR-004).
///
/// See `spec/transaction-account-mapping` REQ-101/104.
#[cfg(test)]
mod projection_item_coverage {
    use actuarial_math::product::{EXCLUDED_FIELDS, ProjectionItem};

    /// `item_amount` reads the field the item names, for every item.
    ///
    /// Checked against the serialized struct rather than against a second
    /// hand-written table, so the match arms are compared with the field names
    /// themselves. A copy-paste arm — `CoiCharge => self.expense_charges` —
    /// fails here, and that is the mistake this kind of match invites.
    #[test]
    fn item_amount_reads_the_field_the_item_names() {
        // Every item field gets its OWN value first. The shared fixture sets
        // 1.0 everywhere, and against that a swapped arm —
        // `CoiCharge => self.expense_charges` — passes, which is the one
        // mistake this kind of match invites.
        let mut value =
            serde_json::to_value(super::fully_populated_monthly_period()).expect("serializes");
        let object = value.as_object_mut().expect("a JSON object");
        for (n, item) in ProjectionItem::ALL.iter().enumerate() {
            let distinct = 1_000.0 + n as f64;
            let slot = object.get_mut(item.source_field()).unwrap_or_else(|| {
                panic!("'{}' is not a MonthlyPeriod field", item.source_field())
            });
            *slot = serde_json::json!(distinct);
        }

        let mut period: super::MonthlyPeriod = serde_json::from_value(value).expect("deserializes");
        // Mapping only: with nothing uncollectable, collected = assessed.
        period.coi_charge_shortfall = 0.0;
        period.expense_charges_shortfall = 0.0;

        for (n, item) in ProjectionItem::ALL.iter().enumerate() {
            // Items that share a source field PARTITION it, so no single one
            // equals the field. Their sum does — checked separately below.
            if shares_source(*item) {
                continue;
            }
            assert_eq!(
                period.item_amount(*item),
                1_000.0 + n as f64,
                "item_amount({item:?}) does not read '{}'",
                item.source_field()
            );
        }
    }

    /// Charge income posts what was collected: the assessed charge less what
    /// the account value could not pay (uncollectable charges).
    #[test]
    fn charge_items_post_the_collected_amount() {
        let mut period = super::fully_populated_monthly_period();
        period.coi_charge = 120.0;
        period.coi_charge_shortfall = 10.0;
        period.expense_charges = 5.0;
        period.expense_charges_shortfall = 5.0; // not even the loads
        period.uncollectable_charges_collected = 7.0;
        assert_eq!(period.item_amount(ProjectionItem::CoiCharge), 110.0);
        assert_eq!(period.item_amount(ProjectionItem::ExpenseCharges), 0.0);
        // A catch-up is its own item; it never returns to the charge items.
        assert_eq!(
            period.item_amount(ProjectionItem::UncollectableChargesCollected),
            7.0
        );
    }

    /// Whether another item draws from the same `MonthlyPeriod` field.
    fn shares_source(item: ProjectionItem) -> bool {
        ProjectionItem::ALL
            .iter()
            .filter(|o| o.source_field() == item.source_field())
            .count()
            > 1
    }

    /// Items sharing a source field must PARTITION it: their amounts sum to
    /// the field exactly, in every month. Nothing dropped, nothing counted
    /// twice — a stricter guarantee than one-item-per-field, not a weaker one.
    #[test]
    fn items_sharing_a_field_partition_it() {
        use std::collections::BTreeMap;

        let mut by_source: BTreeMap<&str, Vec<ProjectionItem>> = BTreeMap::new();
        for item in ProjectionItem::ALL {
            by_source
                .entry(item.source_field())
                .or_default()
                .push(*item);
        }
        assert!(
            by_source.values().any(|v| v.len() > 1),
            "no field is partitioned; this test would be vacuous"
        );

        // 12 and 13 straddle the first-year boundary. If a partition leaks, it
        // leaks at a boundary.
        for month in [1_u32, 6, 12, 13, 24, 400] {
            let mut period = super::fully_populated_monthly_period();
            period.month = month;
            period.premium = 1_234.56;

            let value = serde_json::to_value(&period).expect("serializes");
            let object = value.as_object().expect("a JSON object");

            for (source, items) in &by_source {
                if items.len() < 2 {
                    continue;
                }
                let field = object
                    .get(*source)
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or_else(|| panic!("'{source}' is not a MonthlyPeriod field"));
                let summed: f64 = items.iter().map(|i| period.item_amount(*i)).sum();
                assert_eq!(
                    summed, field,
                    "month {month}: {items:?} do not partition '{source}'"
                );
            }
        }
    }

    /// And the split lands on the right side of the boundary.
    #[test]
    fn the_first_policy_year_is_months_one_to_twelve() {
        let at = |month: u32, item: ProjectionItem| {
            let mut p = super::fully_populated_monthly_period();
            p.month = month;
            p.premium = 100.0;
            p.item_amount(item)
        };
        assert_eq!(at(1, ProjectionItem::FirstYearPremium), 100.0);
        assert_eq!(at(12, ProjectionItem::FirstYearPremium), 100.0);
        assert_eq!(at(13, ProjectionItem::FirstYearPremium), 0.0);
        assert_eq!(at(12, ProjectionItem::RenewalPremium), 0.0);
        assert_eq!(at(13, ProjectionItem::RenewalPremium), 100.0);
    }

    /// Every field of `MonthlyPeriod` is classified: an item, or excluded with
    /// a reason.
    ///
    /// This is the check that makes the defect class impossible rather than
    /// merely fixed. A new money-bearing field added without a decision about
    /// where it belongs fails here, instead of being silently dropped by the
    /// aggregator and never reaching the ledger — which is exactly how
    /// `coi_charge` came to be invisible.
    #[test]
    fn every_monthly_period_field_is_classified() {
        let value = serde_json::to_value(super::fully_populated_monthly_period())
            .expect("MonthlyPeriod serializes");
        let fields: Vec<String> = value
            .as_object()
            .expect("MonthlyPeriod is a JSON object")
            .keys()
            .cloned()
            .collect();

        let unclassified: Vec<&String> = fields
            .iter()
            .filter(|f| {
                // By SOURCE field, not by name: two items may partition one
                // field, and the field is classified either way.
                !ProjectionItem::ALL
                    .iter()
                    .any(|i| i.source_field() == f.as_str())
                    && !EXCLUDED_FIELDS.iter().any(|(name, _)| *name == f.as_str())
            })
            .collect();

        assert!(
            unclassified.is_empty(),
            "MonthlyPeriod fields with no decision about the ledger: {unclassified:?}\n\
             Add each to ProjectionItem (a money flow — give it a direction and a \
             counterpart) or to EXCLUDED_FIELDS (state, a rate or a flag — give the \
             reason). See spec/transaction-account-mapping."
        );
    }

    /// And nothing is classified that no longer exists. A renamed or deleted
    /// field would otherwise leave a mapping entry pointing at nothing.
    #[test]
    fn every_classified_name_is_a_real_field() {
        let value = serde_json::to_value(super::fully_populated_monthly_period())
            .expect("MonthlyPeriod serializes");
        let object = value.as_object().expect("MonthlyPeriod is a JSON object");

        for item in ProjectionItem::ALL {
            assert!(
                object.contains_key(item.source_field()),
                "ProjectionItem::{item:?} draws from '{}', which is not a MonthlyPeriod field",
                item.source_field()
            );
        }
        for (name, _) in EXCLUDED_FIELDS {
            assert!(
                object.contains_key(*name),
                "EXCLUDED_FIELDS names '{name}', which is not a MonthlyPeriod field"
            );
        }
    }

    /// The count is stated so the split is visible in the test output: this is
    /// the "twenty computed, four posted" gap the spec is about.
    ///
    /// Counted by DISTINCT SOURCE FIELD rather than by item, because premium is
    /// partitioned into first-year and renewal — two items, one field. The
    /// property being checked is that every field is accounted for exactly
    /// once, which a partition satisfies; item count is not the same thing.
    #[test]
    fn the_inventory_is_the_whole_struct() {
        use std::collections::BTreeSet;

        let value = serde_json::to_value(super::fully_populated_monthly_period()).unwrap();
        let total = value.as_object().unwrap().len();
        let sources: BTreeSet<&str> = ProjectionItem::ALL
            .iter()
            .map(|i| i.source_field())
            .collect();
        assert_eq!(
            sources.len() + EXCLUDED_FIELDS.len(),
            total,
            "item source fields ({}) + excluded ({}) must equal MonthlyPeriod's {total} fields",
            sources.len(),
            EXCLUDED_FIELDS.len()
        );
    }

    #[test]
    fn monthly_period_boxes_rare_details_and_shrinks_by_at_least_320_bytes() {
        use super::{MonthlyPeriod, PeriodSnapshot};
        use crate::nlg::CgBucketPeriodDetail;
        use std::mem::size_of;

        let unboxed_baseline_delta = (size_of::<Option<CgBucketPeriodDetail>>()
            - size_of::<Option<Box<CgBucketPeriodDetail>>>())
            + (size_of::<Option<PeriodSnapshot>>() - size_of::<Option<Box<PeriodSnapshot>>>());
        assert!(
            unboxed_baseline_delta >= 320,
            "expected >= 320 byte reduction from boxing cg_detail + snapshot, got {unboxed_baseline_delta}"
        );
        // Pre-MATH-5 size on 64-bit targets was 968 bytes; boxing `cg_detail`
        // and `snapshot` shrank it by 352 bytes to 616 bytes, VA rider
        // extensions Phase 2 added 4 `f64` fields (+32 -> 648), and Phase 3
        // added `gmib_fee` + `gmib_payment` (+16 -> 664).
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<MonthlyPeriod>(), 664);
    }
}
