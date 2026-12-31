//! The vocabulary of money-bearing projection quantities, and where each one
//! belongs in the ledger.
//!
//! # Why this exists
//!
//! The projection computes about twenty money flows per policy per month and
//! four of them reach the ledger. The rest are lost twice over: the cash-flow
//! aggregator carries a fixed list of seven onto `BlockCashFlows`, and the
//! transaction generator skips a category with no account mapping **silently**.
//! An item nobody named is therefore invisible from the ledger, from the audit
//! portal and from the run manifest.
//!
//! A [`ProjectionItem`] is the name of one such quantity. The list is
//! **total**: every money-bearing field of the UL cycle's monthly output is
//! either an item here or named in [`EXCLUDED_FIELDS`] with the reason it is
//! not a flow. "Is this a flow?" is a judgment, and it is written down once
//! rather than re-derived by whoever adds the next field.
//!
//! # Why the vocabulary lives in `actuarial-math`
//!
//! Per ADR-004, a type stays here if it is named by non-UL code and is built
//! only from primitives. This is a vocabulary of accounting concepts — premium,
//! claim, charge — named by the transaction generator and the ALM aggregator,
//! and built from two small enums. The **binding** of these names to the UL
//! cycle's output struct is UL mechanics, so the test that proves the list
//! total lives in `flexible-engine` beside `MonthlyPeriod`.
//!
//! See `spec/transaction-account-mapping`.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Which way the money moves, which sets the debit/credit direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemDirection {
    /// Money to the company — premium, a charge deducted, a fee.
    Income,
    /// Money from the company — a benefit paid, an expense incurred.
    Outgo,
    /// Neither: value moving between two of the company's own accounts, such
    /// as account value leaving the liability with a terminating life.
    Movement,
}

/// The other side of the double entry.
///
/// `cash_account` was the single counterpart until reserve movements needed a
/// second (`reserve_expense_account`), *"a reserve change is not a cash flow,
/// so it never posts against `cash_account`"*. Several items below need a
/// third and a fourth, so the counterpart belongs to the item rather than
/// being a field with a growing list of exceptions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Counterpart {
    /// Settles against cash — the company received or paid money.
    Cash,
    /// Settles against the policyholder's account value. A charge deducted is
    /// revenue to the company AND a reduction of what it owes; neither leg is
    /// cash.
    PolicyLiability,
    /// Settles against the policy-loan asset.
    PolicyLoan,
    /// Settles against the premium a dividend buys: par WL's dividends
    /// applied to paid-up additions or one-year term are a dividend expense
    /// and a single premium received, with no cash on either leg
    /// (`spec/par-wl` T-301; statutory counts them as premium).
    DividendsApplied,
}

/// What produced a posting.
///
/// Provenance, not classification — a separate axis from the account and from
/// `sub_account`. The account says what KIND of thing the amount is; the
/// emitter says WHO computed it.
///
/// It replaces a string convention. Block identity used to reach the ledger
/// only by being formatted into `source` — `rips-engine:alm:ul_standard_M_NS_age45`
/// — and parsed back out by readers, while `projection_transactions` carried no
/// `block_id` column at all and `policy_id` was the nil UUID on every one of a
/// block-aggregate run's postings. Nil-as-absent was doing the work a real
/// field should do.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Emitter {
    /// What kind of thing emitted it.
    pub kind: EmitterKind,
    /// Which one — a block id, a policy id, a category name.
    pub id: String,
}

impl Emitter {
    /// An emitter of the given kind and identity.
    pub fn new(kind: EmitterKind, id: impl Into<String>) -> Self {
        Self {
            kind,
            id: id.into(),
        }
    }
}

impl fmt::Display for Emitter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind, self.id)
    }
}

/// The kinds of thing that can emit a posting.
///
/// An enum rather than a free string so the vocabulary cannot drift: a reader
/// grouping by emitter gets a closed set, and adding a kind is a deliberate
/// edit rather than a typo somewhere in a format string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmitterKind {
    /// An ALM block's aggregated policy march.
    AlmBlock,
    /// One policy, on a per-policy run.
    Policy,
    /// Block overhead the orchestrator adds on top of the march — company
    /// expense that belongs to no policy.
    BlockAdjustment,
    /// The asset model: realized gains, forced sales, reinvestment.
    AssetModel,
    /// A reinsurance treaty's ceded flows.
    Reinsurance,
    /// One authored expense category.
    ExpenseCategory,
    /// One authored commission category.
    CommissionCategory,
}

impl fmt::Display for EmitterKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::AlmBlock => "alm_block",
            Self::Policy => "policy",
            Self::BlockAdjustment => "block_adjustment",
            Self::AssetModel => "asset_model",
            Self::Reinsurance => "reinsurance",
            Self::ExpenseCategory => "expense_category",
            Self::CommissionCategory => "commission_category",
        };
        f.write_str(s)
    }
}

/// One money-bearing quantity the projection computes.
///
/// The name matches the `MonthlyPeriod` field it comes from, so the mapping
/// file, the engine and the audit trail all call it the same thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionItem {
    // ── To the company ────────────────────────────────────────────────
    /// Premium collected in the first policy year.
    ///
    /// Premium is split by duration because the chart splits it: a real chart
    /// carries first-year and renewal premium as separate accounts, the way it
    /// already does for commission (`5210` / `5220`). Duration is a property of
    /// the POLICY-MONTH, not of the mapping — one policy's premium is
    /// first-year in month 6 and renewal in month 18 — so no static mapping
    /// entry could express it and the split has to happen before policies of
    /// different durations are summed.
    FirstYearPremium,
    /// Premium collected in the second and later policy years.
    RenewalPremium,
    /// Cost-of-insurance charge deducted from account value. The largest
    /// single revenue item on a UL contract, and dropped by the aggregator
    /// before anything could post it.
    CoiCharge,
    /// Policy expense/admin charges deducted from account value.
    ExpenseCharges,
    /// Interest charged on a policy loan.
    LoanInterest,
    /// Fee charged for a partial withdrawal.
    WithdrawalFee,
    /// Surrender charge applied to the excess over the free withdrawal amount.
    WithdrawalSurrenderCharge,
    /// Lapse-prevention top-up — an imputed premium, the capped amount
    /// actually applied to the cycle.
    LapsePreventionTopUp,
    /// The GMDB rider fee, charged on the death-benefit base.
    ///
    /// Its own item rather than part of `ExpenseCharges`, because a fee on a
    /// guaranteed benefit base is a different charge from one on the account
    /// value (`spec/glwb-rider` FR-7): it buys a guarantee rather than the
    /// administration of a fund, and it posts to the rider-fee account.
    GmdbFee,
    /// The GLWB rider fee, charged on the guaranteed withdrawal balance.
    /// Shares `GmdbFee`'s account, kept apart by `sub_account`.
    GlwbFee,
    /// The GMAB rider fee (`spec/va-rider-extensions` FR-5), deducted from AV.
    GmabFee,
    /// The GMMB rider fee (`spec/va-rider-extensions` FR-6), deducted from AV.
    GmmbFee,
    /// The GMIB rider fee (`spec/va-rider-extensions` FR-7), deducted from AV.
    GmibFee,
    /// Earlier months' uncollectable charges, collected by a later premium
    /// before it pays anything else.
    ///
    /// One amount, not split back into COI and expense charges (actuary,
    /// 2026-09-30): what the charges were is documented when they are
    /// collected in their own month, and the pot is only ever what the
    /// account value owes, `max(−AV, 0)`.
    UncollectableChargesCollected,

    // ── From the company ──────────────────────────────────────────────
    /// Interest credited to account value.
    InterestCredited,
    /// Death benefits paid.
    DeathClaims,
    /// Surrender benefits paid.
    SurrenderBenefits,
    /// Maturity endowment paid.
    MaturityBenefit,
    /// Partial withdrawal paid, gross of fees and surrender charges.
    WithdrawalAmount,
    /// Premium returned because accepting it would have breached the GPT limit.
    PremiumRefund,
    /// Projected company expense the company defers under GAAP.
    AcquisitionExpense,
    /// Projected company expense that is a period cost on both bases.
    MaintenanceExpense,
    /// A guaranteed living-benefit payment: the insurer's own money, paid
    /// under a GLWB rider once the account value is gone.
    ///
    /// Not a withdrawal. A withdrawal moves the policyholder's own balance and
    /// settles against the policy liability; there is no balance left to move,
    /// so this settles against cash (`spec/glwb-rider` D-6).
    GlwbPayment,
    /// Insurer top-up credited into account value when `AV < gmab_base` at
    /// GMAB maturity (`spec/va-rider-extensions` FR-5, D-5). Settles against
    /// `PolicyLiability` (not cash) because the top-up stays in the contract's
    /// account value.
    GmabTopup,
    /// GMIB insurer living-benefit payout (`LumpSumPv` maturity shortfall or
    /// `LifeAnnuityStream` periodic income; `spec/va-rider-extensions` FR-7).
    /// Settles against `Cash`.
    GmibPayment,
    /// The gross premium an ISWL fund is credited with, before its loads and
    /// COI come out (`spec/iswl` T-301): the deposit that makes the fund
    /// liability hold the fund.
    PremiumToFund,

    // ── Between the company's own accounts ────────────────────────────
    /// Account value leaving the liability with dying lives.
    AvReleasedAtDeath,
    /// Account value leaving the liability with lapsing lives.
    AvReleasedAtLapse,
    /// Account value leaving the liability at contract maturity
    /// (`spec/va-rider-extensions` FR-6, D-5).
    AvReleasedAtMaturity,
    /// The premium an ISWL fund paid under the premium offset (`spec/iswl`
    /// REQ-204): out of the fund, not a cash receipt.
    PremiumFromFund,
    /// The change in the charges an ISWL fund was assessed and could not
    /// recognise as income (REQ-106): the month's excess, less the negative
    /// fund a dying or lapsing policy takes with it. Signed. Out of the fund
    /// and into an account that is not income, so the fund liability holds
    /// the fund and a capped charge never reaches P&L.
    UncollectedFundCharges,

    // ── Par WL (`spec/par-wl` D-11, REQ-508) ──────────────────────────
    /// Dividends paid in cash: the anniversary's cash share, the pro-rata
    /// dividend to deaths and the final dividend at maturity.
    DividendPaidCash,
    /// Dividends applied to the deposits: an expense credited to the deposit
    /// liability, not cash.
    DividendToDeposit,
    /// Dividends applied to paid-up additions: an expense that buys a
    /// single-premium addition, not cash.
    DividendToPua,
    /// Dividends applied to one-year term, as `DividendToPua`.
    DividendToOyt,
    /// The deposits paid out with deaths, surrenders and maturity: the
    /// deposit liability paid in cash (DR the liability, CR cash).
    DepositPaid,

    // ── Whole-life policy loans (`spec/policy-loans` D-9, D-10) ───────
    // These settle against cash (O-3, DQ-4). UL's loan posts through them too
    // (`spec/ul-loans` O-1); its cashless `LoanNewBorrowing` / `LoanRepayment`
    // were removed (Q-1).
    /// The month's advances: cash paid out to the loan asset.
    LoanAdvanced,
    /// The month's repayments: cash received against the loan asset.
    LoanRepaid,
    /// The loan settled out of the death benefit: the gross claim less this
    /// is the cash paid.
    LoanReleasedAtDeath,
    /// The loan settled out of a surrender, an overloan's included (DQ-2).
    LoanReleasedAtSurrender,
    /// The loan settled out of the maturity benefit.
    LoanReleasedAtMaturity,
    /// The loan a benefit was too small to settle (Q-2): the cash the floored
    /// payout did not pay, restored as a loss.
    LoanLoss,
}

impl ProjectionItem {
    /// Every item. The mapping must carry an entry for each.
    pub const ALL: &'static [Self] = &[
        Self::FirstYearPremium,
        Self::RenewalPremium,
        Self::CoiCharge,
        Self::ExpenseCharges,
        Self::LoanInterest,
        Self::WithdrawalFee,
        Self::WithdrawalSurrenderCharge,
        Self::LapsePreventionTopUp,
        Self::GmdbFee,
        Self::GlwbFee,
        Self::GmabFee,
        Self::GmmbFee,
        Self::GmibFee,
        Self::UncollectableChargesCollected,
        Self::InterestCredited,
        Self::DeathClaims,
        Self::SurrenderBenefits,
        Self::MaturityBenefit,
        Self::WithdrawalAmount,
        Self::PremiumRefund,
        Self::AcquisitionExpense,
        Self::MaintenanceExpense,
        Self::GlwbPayment,
        Self::GmabTopup,
        Self::GmibPayment,
        Self::AvReleasedAtDeath,
        Self::AvReleasedAtLapse,
        Self::AvReleasedAtMaturity,
        Self::PremiumFromFund,
        Self::PremiumToFund,
        Self::UncollectedFundCharges,
        Self::DividendPaidCash,
        Self::DividendToDeposit,
        Self::DividendToPua,
        Self::DividendToOyt,
        Self::DepositPaid,
        Self::LoanAdvanced,
        Self::LoanRepaid,
        Self::LoanReleasedAtDeath,
        Self::LoanReleasedAtSurrender,
        Self::LoanReleasedAtMaturity,
        Self::LoanLoss,
    ];

    /// The `MonthlyPeriod` field this item is computed from. Also the name the
    /// mapping file uses — one spelling everywhere.
    pub const fn field_name(self) -> &'static str {
        match self {
            Self::FirstYearPremium => "first_year_premium",
            Self::RenewalPremium => "renewal_premium",
            Self::CoiCharge => "coi_charge",
            Self::ExpenseCharges => "expense_charges",
            Self::LoanInterest => "loan_interest",
            Self::WithdrawalFee => "withdrawal_fee",
            Self::WithdrawalSurrenderCharge => "withdrawal_surrender_charge",
            Self::LapsePreventionTopUp => "lapse_prevention_top_up",
            Self::GmdbFee => "gmdb_fee",
            Self::GlwbFee => "glwb_fee",
            Self::GmabFee => "gmab_fee",
            Self::GmmbFee => "gmmb_fee",
            Self::GmibFee => "gmib_fee",
            Self::UncollectableChargesCollected => "uncollectable_charges_collected",
            Self::InterestCredited => "interest_credited",
            Self::DeathClaims => "death_claims",
            Self::SurrenderBenefits => "surrender_benefits",
            Self::MaturityBenefit => "maturity_benefit",
            Self::WithdrawalAmount => "withdrawal_amount",
            Self::PremiumRefund => "premium_refund",
            Self::AcquisitionExpense => "acquisition_expense",
            Self::MaintenanceExpense => "maintenance_expense",
            Self::GlwbPayment => "glwb_payment",
            Self::GmabTopup => "gmab_topup",
            Self::GmibPayment => "gmib_payment",
            Self::AvReleasedAtDeath => "av_released_at_death",
            Self::AvReleasedAtLapse => "av_released_at_lapse",
            Self::AvReleasedAtMaturity => "av_released_at_maturity",
            Self::PremiumFromFund => "premium_from_fund",
            Self::PremiumToFund => "premium_to_fund",
            Self::UncollectedFundCharges => "uncollected_fund_charges",
            Self::DividendPaidCash => "dividend_paid_cash",
            Self::DividendToDeposit => "dividend_to_deposit",
            Self::DividendToPua => "dividend_to_pua",
            Self::DividendToOyt => "dividend_to_oyt",
            Self::DepositPaid => "deposit_paid",
            Self::LoanAdvanced => "loan_advanced",
            Self::LoanRepaid => "loan_repaid",
            Self::LoanReleasedAtDeath => "loan_released_at_death",
            Self::LoanReleasedAtSurrender => "loan_released_at_surrender",
            Self::LoanReleasedAtMaturity => "loan_released_at_maturity",
            Self::LoanLoss => "loan_loss",
        }
    }

    /// The `MonthlyPeriod` field this item draws from.
    ///
    /// Usually its own name. The exception is premium: `first_year_premium` and
    /// `renewal_premium` both read `premium` and **partition** it by policy
    /// duration, so their amounts always sum to it exactly.
    ///
    /// This is what keeps the totality guarantee honest once an item is no
    /// longer 1:1 with a field. The rule was never "one item per field" — it
    /// was "no money-bearing field goes unclassified", and a partition
    /// satisfies that more strictly than a bijection, because it cannot drop
    /// or double-count either.
    pub const fn source_field(self) -> &'static str {
        match self {
            Self::FirstYearPremium | Self::RenewalPremium => "premium",
            other => other.field_name(),
        }
    }

    /// Parse from the name used in the mapping file.
    pub fn from_field_name(name: &str) -> Option<Self> {
        match name {
            "first_year_premium" => Some(Self::FirstYearPremium),
            "renewal_premium" => Some(Self::RenewalPremium),
            "coi_charge" => Some(Self::CoiCharge),
            "expense_charges" => Some(Self::ExpenseCharges),
            "loan_interest" => Some(Self::LoanInterest),
            "withdrawal_fee" => Some(Self::WithdrawalFee),
            "withdrawal_surrender_charge" => Some(Self::WithdrawalSurrenderCharge),
            "lapse_prevention_top_up" => Some(Self::LapsePreventionTopUp),
            "gmdb_fee" => Some(Self::GmdbFee),
            "glwb_fee" => Some(Self::GlwbFee),
            "gmab_fee" => Some(Self::GmabFee),
            "gmmb_fee" => Some(Self::GmmbFee),
            "gmib_fee" => Some(Self::GmibFee),
            "uncollectable_charges_collected" => Some(Self::UncollectableChargesCollected),
            "interest_credited" => Some(Self::InterestCredited),
            "death_claims" => Some(Self::DeathClaims),
            "surrender_benefits" => Some(Self::SurrenderBenefits),
            "maturity_benefit" => Some(Self::MaturityBenefit),
            "withdrawal_amount" => Some(Self::WithdrawalAmount),
            "premium_refund" => Some(Self::PremiumRefund),
            "acquisition_expense" => Some(Self::AcquisitionExpense),
            "maintenance_expense" => Some(Self::MaintenanceExpense),
            "glwb_payment" => Some(Self::GlwbPayment),
            "gmab_topup" => Some(Self::GmabTopup),
            "gmib_payment" => Some(Self::GmibPayment),
            "av_released_at_death" => Some(Self::AvReleasedAtDeath),
            "av_released_at_lapse" => Some(Self::AvReleasedAtLapse),
            "av_released_at_maturity" => Some(Self::AvReleasedAtMaturity),
            "premium_from_fund" => Some(Self::PremiumFromFund),
            "premium_to_fund" => Some(Self::PremiumToFund),
            "uncollected_fund_charges" => Some(Self::UncollectedFundCharges),
            "dividend_paid_cash" => Some(Self::DividendPaidCash),
            "dividend_to_deposit" => Some(Self::DividendToDeposit),
            "dividend_to_pua" => Some(Self::DividendToPua),
            "dividend_to_oyt" => Some(Self::DividendToOyt),
            "deposit_paid" => Some(Self::DepositPaid),
            "loan_advanced" => Some(Self::LoanAdvanced),
            "loan_repaid" => Some(Self::LoanRepaid),
            "loan_released_at_death" => Some(Self::LoanReleasedAtDeath),
            "loan_released_at_surrender" => Some(Self::LoanReleasedAtSurrender),
            "loan_released_at_maturity" => Some(Self::LoanReleasedAtMaturity),
            "loan_loss" => Some(Self::LoanLoss),
            _ => None,
        }
    }

    /// Which way the money moves.
    pub const fn direction(self) -> ItemDirection {
        match self {
            Self::FirstYearPremium
            | Self::RenewalPremium
            | Self::CoiCharge
            | Self::ExpenseCharges
            | Self::LoanInterest
            | Self::WithdrawalFee
            | Self::WithdrawalSurrenderCharge
            | Self::LapsePreventionTopUp
            | Self::GmdbFee
            | Self::GlwbFee
            | Self::GmabFee
            | Self::GmmbFee
            | Self::GmibFee
            | Self::UncollectableChargesCollected
            // Cash back into the assets, out of the loan asset (D-10).
            | Self::LoanRepaid
            | Self::LoanReleasedAtDeath
            | Self::LoanReleasedAtSurrender
            | Self::LoanReleasedAtMaturity => ItemDirection::Income,

            Self::InterestCredited
            | Self::DeathClaims
            | Self::SurrenderBenefits
            | Self::MaturityBenefit
            | Self::WithdrawalAmount
            | Self::PremiumRefund
            | Self::AcquisitionExpense
            | Self::MaintenanceExpense
            | Self::GlwbPayment
            | Self::GmabTopup
            | Self::GmibPayment
            | Self::PremiumToFund
            | Self::DividendPaidCash
            | Self::DividendToDeposit
            | Self::DividendToPua
            | Self::DividendToOyt
            | Self::DepositPaid
            | Self::LoanAdvanced
            | Self::LoanLoss => ItemDirection::Outgo,

            Self::AvReleasedAtDeath
            | Self::AvReleasedAtLapse
            | Self::AvReleasedAtMaturity
            | Self::PremiumFromFund
            | Self::UncollectedFundCharges => ItemDirection::Movement,
        }
    }

    /// The [`CashFlowCategory`](super::CashFlowCategory) this item posts under.
    ///
    /// Four items map onto the standard categories that already post today, so
    /// feeding items to the generator leaves their ledger entries exactly where
    /// they were. The rest become `Custom(field_name)`.
    ///
    /// Written out rather than routed through `CashFlowCategory::from_str_flexible`,
    /// which does **not** recognise `death_claims` or `surrender_benefits` —
    /// its table carries the singular spellings. Passing a field name through
    /// it would quietly turn a death claim into a custom category and move it
    /// off `X5010`.
    pub fn category(self) -> super::CashFlowCategory {
        use super::CashFlowCategory as C;
        match self {
            // Their own categories, so the four premium accounts a real chart
            // carries are reachable as data. Both map to R4010 today, which is
            // where premium posts now — the split is available and unused
            // until someone decides otherwise (D-5).
            Self::FirstYearPremium => C::Custom("first_year_premium".to_string()),
            Self::RenewalPremium => C::Custom("renewal_premium".to_string()),
            Self::DeathClaims => C::DeathClaim,
            Self::SurrenderBenefits => C::SurrenderBenefit,
            Self::MaturityBenefit => C::MaturityBenefit,
            other => C::Custom(other.field_name().to_string()),
        }
    }

    /// Recover the item from the category it posts under — the inverse of
    /// [`Self::category`].
    ///
    /// `None` for a category that is not a projection item at all: block
    /// overhead, a reserve movement, a reinsurance bridge's own custom
    /// category. Those are real categories; they are simply not per-policy
    /// items, and they keep settling the way they always have.
    pub fn from_category(category: &super::CashFlowCategory) -> Option<Self> {
        use super::CashFlowCategory as C;
        match category {
            C::PremiumReceived => None,
            C::DeathClaim => Some(Self::DeathClaims),
            C::SurrenderBenefit => Some(Self::SurrenderBenefits),
            C::MaturityBenefit => Some(Self::MaturityBenefit),
            C::Custom(name) => Self::from_field_name(name),
            C::ReserveChange | C::RealizedCapitalGainLoss => None,
        }
    }

    /// Which side of the entry this item takes: debit its account, or credit it.
    ///
    /// [`ItemDirection`] has three values and a journal entry has two, so
    /// `Movement` has to resolve. Each one below is a statement about which of
    /// the company's own accounts goes up:
    ///
    /// - `AvReleasedAtDeath` / `AvReleasedAtLapse` — account value leaves the
    ///   policy liability with a terminating life, so the liability is
    ///   **debited** (it falls). Same shape as income: DR counterpart, CR the
    ///   item's account.
    /// - `PremiumFromFund` — the fund pays the premium, so the fund liability
    ///   falls: DR counterpart, CR the item's account, which is where the
    ///   gross premium's cash receipt is reversed (`spec/iswl` D-8).
    /// - `UncollectedFundCharges` — a capped charge leaves the fund, so the
    ///   fund liability is debited and the item's (non-income) account
    ///   credited. A negative amount, a negative fund leaving with a
    ///   terminating life, reverses both.
    ///
    /// This is a property of the quantity, not a judgment about accounts, which
    /// is why it lives in code rather than in the mapping file (D-2).
    pub const fn posting_direction(self) -> super::CashFlowDirection {
        use super::CashFlowDirection as D;
        match self.direction() {
            ItemDirection::Income => D::Income,
            ItemDirection::Outgo => D::Outgo,
            ItemDirection::Movement => match self {
                Self::AvReleasedAtDeath
                | Self::AvReleasedAtLapse
                | Self::AvReleasedAtMaturity
                | Self::PremiumFromFund
                | Self::UncollectedFundCharges => D::Income,
                // Unreachable: every Movement item is named above. Stated as a
                // value rather than a panic because this is a const fn, and the
                // test below proves the arm is dead.
                _ => D::Outgo,
            },
        }
    }

    /// The counterpart this item settles against when the mapping does not say.
    ///
    /// A charge deducted from account value is not cash on either leg: the
    /// company books revenue and owes the policyholder less.
    pub const fn default_counterpart(self) -> Counterpart {
        match self {
            // NOT `LoanInterest`. The engine capitalises loan interest onto the
            // LOAN BALANCE — `loan.loan_balance += monthly_interest` under the
            // Advance convention, and the same at anniversary under Arrears —
            // and never touches account value. Declaring the policy liability
            // here would have posted `DR account value / CR income`, reducing
            // the policyholder's balance by interest the engine charged to the
            // loan instead. Balanced, silent, wrong.
            Self::CoiCharge
            | Self::ExpenseCharges
            | Self::WithdrawalFee
            | Self::WithdrawalSurrenderCharge
            | Self::InterestCredited
            | Self::AvReleasedAtDeath
            | Self::AvReleasedAtLapse
            | Self::AvReleasedAtMaturity
            // Rider fees are cancelled out of the account value, exactly
            // as the contract charges are.
            | Self::GmdbFee
            | Self::GlwbFee
            | Self::GmabFee
            | Self::GmmbFee
            | Self::GmibFee
            // GMAB top-up credits the policyholder's account value (no cash moves).
            | Self::GmabTopup
            // Collected out of the premium the account value was just credited
            // with, so it leaves the liability exactly as a charge does.
            | Self::UncollectableChargesCollected
            // ISWL's fund pays the premium: the fund liability falls.
            | Self::PremiumFromFund
            // The premium into ISWL's fund, and the capped charges out of it.
            | Self::PremiumToFund
            | Self::UncollectedFundCharges
            // Par WL's dividends applied to the deposit: what the company
            // owes the policyholder rises; no cash moves.
            | Self::DividendToDeposit => Counterpart::PolicyLiability,

            // Par WL's dividends applied to PUA or OYT buy insurance: the
            // other side is the premium received, and the added reserve
            // books through the reserve change.
            Self::DividendToPua | Self::DividendToOyt => Counterpart::DividendsApplied,

            Self::LoanInterest => Counterpart::PolicyLoan,

            Self::FirstYearPremium
            | Self::RenewalPremium
            | Self::LapsePreventionTopUp
            | Self::DeathClaims
            | Self::SurrenderBenefits
            | Self::MaturityBenefit
            | Self::WithdrawalAmount
            | Self::PremiumRefund
            | Self::AcquisitionExpense
            | Self::MaintenanceExpense
            // The insurer pays it; there is no account value left to reduce.
            | Self::GlwbPayment
            | Self::GmibPayment
            // Par WL's cash dividends, and its deposits paid out.
            | Self::DividendPaidCash
            | Self::DepositPaid
            // Whole-life loans move cash (O-3).
            | Self::LoanAdvanced
            | Self::LoanRepaid
            | Self::LoanReleasedAtDeath
            | Self::LoanReleasedAtSurrender
            | Self::LoanReleasedAtMaturity
            | Self::LoanLoss => Counterpart::Cash,
        }
    }
}

/// The four items that already post must keep landing on the categories that
/// carry them, and every Movement item must resolve to a real DR/CR side.
#[cfg(test)]
mod category_and_direction {
    use super::*;
    use crate::product::{CashFlowCategory as C, CashFlowDirection as D};

    /// If these four drifted onto `Custom`, death claims would stop posting to
    /// X5010 and the ledger would move on a change that is supposed to be
    /// additive. `from_str_flexible` does not know the plural spellings, which
    /// is exactly how that would have happened.
    #[test]
    fn the_three_that_already_post_keep_their_categories() {
        assert_eq!(ProjectionItem::DeathClaims.category(), C::DeathClaim);
        assert_eq!(
            ProjectionItem::SurrenderBenefits.category(),
            C::SurrenderBenefit
        );
        assert_eq!(
            ProjectionItem::MaturityBenefit.category(),
            C::MaturityBenefit
        );
    }

    /// The trap, pinned: the field name alone is not enough to recover the
    /// category, so `category()` cannot be replaced by a string round-trip.
    #[test]
    fn from_str_flexible_does_not_know_the_plural_spellings() {
        assert_ne!(
            C::from_str_flexible(ProjectionItem::DeathClaims.field_name()),
            C::DeathClaim,
            "if this starts passing, from_str_flexible gained the plural and \
             category() could be simplified — check the others too"
        );
        assert_ne!(
            C::from_str_flexible(ProjectionItem::SurrenderBenefits.field_name()),
            C::SurrenderBenefit
        );
    }

    /// Everything else is a custom category named by its field.
    #[test]
    fn the_rest_are_custom_and_named_by_field() {
        assert_eq!(
            ProjectionItem::CoiCharge.category(),
            C::Custom("coi_charge".to_string())
        );
        assert_eq!(
            ProjectionItem::AvReleasedAtDeath.category(),
            C::Custom("av_released_at_death".to_string())
        );
    }

    /// Income and outgo pass straight through.
    #[test]
    fn plain_directions_pass_through() {
        assert_eq!(
            ProjectionItem::FirstYearPremium.posting_direction(),
            D::Income
        );
        assert_eq!(
            ProjectionItem::RenewalPremium.posting_direction(),
            D::Income
        );
        assert_eq!(ProjectionItem::DeathClaims.posting_direction(), D::Outgo);
    }

    /// Loan interest capitalises onto the LOAN, not the account value.
    ///
    /// The engine does `loan.loan_balance += monthly_interest` and never debits
    /// account value. With the policy liability declared here instead, mapping
    /// the item would have posted `DR account value / CR income` — reducing the
    /// policyholder's balance by interest that was charged to the loan.
    /// Balanced, silent, and wrong, which is the combination worth a test.
    #[test]
    fn loan_interest_settles_against_the_loan_not_the_account_value() {
        assert_eq!(
            ProjectionItem::LoanInterest.default_counterpart(),
            Counterpart::PolicyLoan
        );
        assert_ne!(
            ProjectionItem::LoanInterest.default_counterpart(),
            Counterpart::PolicyLiability
        );
    }

    /// Every Movement item is named explicitly in `posting_direction`, so the
    /// catch-all arm is dead. If an item is added with `ItemDirection::Movement`
    /// and no arm, this fails rather than silently defaulting to outgo.
    #[test]
    fn every_movement_item_has_a_stated_side() {
        let stated = [
            (ProjectionItem::AvReleasedAtDeath, D::Income),
            (ProjectionItem::AvReleasedAtLapse, D::Income),
            (ProjectionItem::AvReleasedAtMaturity, D::Income),
            (ProjectionItem::PremiumFromFund, D::Income),
            (ProjectionItem::UncollectedFundCharges, D::Income),
        ];
        let movements: Vec<_> = ProjectionItem::ALL
            .iter()
            .copied()
            .filter(|i| i.direction() == ItemDirection::Movement)
            .collect();
        assert_eq!(
            movements.len(),
            stated.len(),
            "a Movement item is missing an explicit arm in posting_direction: {movements:?}"
        );
        for (item, expected) in stated {
            assert!(movements.contains(&item), "{item} is no longer a Movement");
            assert_eq!(item.posting_direction(), expected, "{item}");
        }
    }
}

/// The serialized spelling and [`ProjectionItem::field_name`] must agree.
///
/// Two ways to spell the same item is how a map key written by one layer stops
/// matching the key read by the next. `rename_all = "snake_case"` happens to
/// produce `field_name()` for every variant today; this test is what keeps that
/// a fact rather than a coincidence.
#[cfg(test)]
mod serde_spelling {
    use super::*;

    #[test]
    fn the_wire_name_is_the_field_name() {
        for item in ProjectionItem::ALL {
            let wire = serde_json::to_string(item).expect("serializes");
            let wire = wire.trim_matches('"');
            assert_eq!(
                wire,
                item.field_name(),
                "{item:?} serializes as '{wire}' but names field '{}'",
                item.field_name()
            );
            let back: ProjectionItem =
                serde_json::from_str(&format!("\"{}\"", item.field_name())).expect("round-trips");
            assert_eq!(back, *item);
        }
    }
}

impl fmt::Display for ProjectionItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.field_name())
    }
}

/// Monthly-output fields that are deliberately **not** items, each with the
/// reason. State and exposure are not flows, and a rate is not an amount.
///
/// This is listed rather than left implicit because "is this a flow?" is the
/// judgment that decides whether a quantity ever reaches the ledger. Writing it
/// down once means the next person to add a field answers the question instead
/// of inheriting an omission.
pub const EXCLUDED_FIELDS: &[(&str, &str)] = &[
    (
        "policy_loan",
        "a whole-life loan's detail (spec/policy-loans D-9): principal, capitalised \
         and accrued interest, loan value and target, which are states; and the \
         overloan's surrender value, a part of surrender_benefits that posts through \
         it. Stored as loan_* columns",
    ),
    (
        "par_wl",
        "par WL's detail (spec/par-wl D-11): splits of the five dividend items, which \
         post through those items; memo quantities (face bought, components, expected \
         expense) posted as memo flows; rates, layers in force and reserve parts, which \
         are states. Stored as par_wl_* columns",
    ),
    (
        "guaranteed_cash_value",
        "ISWL's guaranteed cash value per policy: a contract value, like the death \
         benefit, not a flow. What leaves on surrender is surrender_benefits",
    ),
    (
        "coi_charge_shortfall",
        "an adjustment inside the CoiCharge item: the item posts the collected COI, \
         coi_charge less this shortfall (uncollectable charges)",
    ),
    (
        "expense_charges_shortfall",
        "an adjustment inside the ExpenseCharges item: the item posts the collected \
         charges, expense_charges less this shortfall (uncollectable charges)",
    ),
    ("month", "the period index, not a quantity"),
    (
        "bom_account_value",
        "state: the balance at the start of the month",
    ),
    (
        "eom_account_value",
        "state: the balance at the end of the month",
    ),
    ("bom_inforce", "state: a count of lives, not money"),
    ("eom_inforce", "state: a count of lives, not money"),
    (
        "death_benefit",
        "exposure: the amount at risk, not an amount paid",
    ),
    (
        "surrender_value",
        "exposure: what would be paid on surrender, not what was",
    ),
    (
        "loan_balance",
        "state: the outstanding balance; the flows are the borrowing and repayment",
    ),
    ("mortality_rate", "a rate, not an amount"),
    ("lapse_rate", "a rate, not an amount"),
    ("nlg_active", "a flag"),
    ("overloan", "a flag"),
    (
        "realized_decrement",
        "state/classifier: realized discrete decrement outcome (expected_fractional/survived/died/lapsed), not a money flow",
    ),
    (
        "premium_suspended_share",
        "a share of premium, not an amount",
    ),
    ("present_value", "a derived valuation, not a period flow"),
    (
        "cvat_db_increase",
        "a death-benefit increase to hold the CVAT corridor: it changes exposure, not cash",
    ),
    (
        "lapse_prevention_gap",
        "diagnostic: the uncapped shortfall. The amount actually applied is lapse_prevention_top_up",
    ),
    ("tax_7702_qualifies", "a flag: §7702 test outcome"),
    ("tax_7702_limit", "§7702 test limit, a diagnostic"),
    ("tax_7702_actual", "§7702 test actual, a diagnostic"),
    ("tax_7702_excess", "§7702 test excess, a diagnostic"),
    // ── Structured fields: not scalars, and each has its own storage ──────
    //
    // These six carry `skip_serializing_if` and are empty at `Default`, so for
    // a while they were invisible to this very check — it ran against
    // `MonthlyPeriod::default()` and never saw them. They are listed here as a
    // decision rather than an omission. The gate is now
    // `fully_populated_monthly_period()`, a complete struct literal, so a new
    // field cannot hide the same way.
    (
        "reserves",
        "grouped by basis: its own narrow table, because reserves fire at the \
         valuation cadence and an absent row is not a zero",
    ),
    (
        "expenses_by_category",
        "grouped by category: a Map column on policy_monthly_period, so the \
         category list is data rather than schema",
    ),
    (
        "commissions_by_category",
        "grouped by category: a Map column on policy_monthly_period, alongside \
         the expense one and for the same reason",
    ),
    (
        "bucket_detail",
        "nested per-bucket IUL detail, carried on the period snapshot",
    ),
    (
        "shadow_account_values",
        "a vector of NLG shadow accounts, not one quantity",
    ),
    (
        "cg_detail",
        "nested CG waterfall, stored as cg_detail rows in policy_reserve_breakdown",
    ),
    (
        "snapshot",
        "a nested record with its own table, policy_snapshots",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for item in ProjectionItem::ALL {
            assert_eq!(
                ProjectionItem::from_field_name(item.field_name()),
                Some(*item),
                "{item} must parse back from its own field name"
            );
        }
    }

    #[test]
    fn names_are_unique_and_no_field_is_both_item_and_excluded() {
        let mut names: Vec<&str> = ProjectionItem::ALL.iter().map(|i| i.field_name()).collect();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(before, names.len(), "item field names must be unique");

        for (excluded, _) in EXCLUDED_FIELDS {
            assert!(
                ProjectionItem::from_field_name(excluded).is_none(),
                "'{excluded}' is listed as excluded and also as an item"
            );
        }
    }

    /// A charge deducted from account value settles against the liability, not
    /// cash. Getting this wrong books a cash movement that never happened.
    #[test]
    fn account_value_charges_do_not_settle_against_cash() {
        for item in [
            ProjectionItem::CoiCharge,
            ProjectionItem::ExpenseCharges,
            ProjectionItem::InterestCredited,
        ] {
            assert_eq!(
                item.default_counterpart(),
                Counterpart::PolicyLiability,
                "{item} moves against the policyholder's account value"
            );
        }
        assert_eq!(
            ProjectionItem::FirstYearPremium.default_counterpart(),
            Counterpart::Cash
        );
        assert_eq!(
            ProjectionItem::RenewalPremium.default_counterpart(),
            Counterpart::Cash
        );
    }

    #[test]
    fn every_item_has_a_direction_and_a_counterpart() {
        for item in ProjectionItem::ALL {
            let _ = item.direction();
            let _ = item.default_counterpart();
        }
    }
}
