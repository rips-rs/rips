//! Pure per-policy-month contract value, policy loan, guarantee base,
//! lapse-prevention, and inter-fund transfer reconciliation (`#634` AV-01..03).

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::numerical::{
    CohortBiasAccumulator, CohortBiasSummary, DeterministicPointOutcome, DeterministicRule,
    ExactF64Sum, NumericalPolicy, check_consistent_policy_hashes, compare_deterministic_value,
    copy_str_reuse, evaluate_cohort_bias_by, merge_cohort_bias_summaries, try_for_each_canonical,
};
use crate::policy_month::conventions::INFORCE_FLOOR;

pub const CONTRACT_VALUE_EVIDENCE_KEY: &str = "contract_value_reconciliation";
pub const CONTRACT_VALUE_COHORT_ID: &str = "contract_value_reconciliation";
pub const ACCOUNT_VALUE_METRIC_ID: &str = "account_value";
pub const MAX_STORED_CONTRACT_VALUE_EXCEPTIONS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContractValueProductFamily {
    UniversalLife,
    DeferredAnnuity,
    Iswl,
    ParWl,
    Fixed,
}

impl ContractValueProductFamily {
    #[inline]
    pub const fn supports_account_or_fund(self) -> bool {
        !matches!(self, Self::Fixed)
    }
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum BalanceKind {
    #[default]
    AccountValue,
    SideFund,
    DividendDeposit,
    PolicyLoan,
    GuaranteeBase,
    LapsePrevention,
    InterFundTransfer,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContractValueEventStep {
    pub seq: u32,
    pub event_name: String,
    pub delta: f64,
    #[serde(default)]
    pub is_noncash: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountRollForwardObservation {
    pub balance_id: String,
    pub balance_kind: BalanceKind,
    pub opening: f64,
    pub allocated_premium: f64,
    pub net_transfers: f64,
    pub interest_or_return: f64,
    pub charges: f64,
    pub withdrawals: f64,
    pub claims_released: f64,
    pub surrender_released: f64,
    pub maturity_released: f64,
    #[serde(default)]
    pub noncash_adjustment: f64,
    pub closing: f64,
    pub inforce_weight: f64,
    pub inforce_weighted_closing: f64,
    pub unit_basis: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<ContractValueEventStep>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PolicyLoanObservation {
    pub opening_principal: f64,
    pub opening_capitalised_interest: f64,
    pub opening_accrued_interest: f64,
    pub advances: f64,
    pub interest_accrued: f64,
    pub interest_capitalised: f64,
    pub repayments: f64,
    pub settled_at_death: f64,
    pub settled_at_surrender: f64,
    pub settled_at_maturity: f64,
    pub loan_loss: f64,
    pub closing_balance: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loan_limit: Option<f64>,
    #[serde(default)]
    pub is_overloan: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuaranteeBaseKind {
    Gmdb,
    Gwb,
    GmwbBalance,
    Gmab,
    Gmmb,
    Gmib,
    ShadowAccount,
    Mgsv,
    GuaranteedCashValue,
}

impl GuaranteeBaseKind {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gmdb => "gmdb",
            Self::Gwb => "gwb",
            Self::GmwbBalance => "gmwb_balance",
            Self::Gmab => "gmab",
            Self::Gmmb => "gmmb",
            Self::Gmib => "gmib",
            Self::ShadowAccount => "shadow_account",
            Self::Mgsv => "mgsv",
            Self::GuaranteedCashValue => "guaranteed_cash_value",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuaranteeBaseObservation {
    pub kind: GuaranteeBaseKind,
    pub base_id: String,
    pub opening: f64,
    pub rollup_or_credit: f64,
    pub reset_adjustment: f64,
    pub withdrawal_adjustment: f64,
    pub fee_or_amortization: f64,
    pub floor_cap_adjustment: f64,
    pub closing: f64,
    #[serde(default)]
    pub is_noncash: bool,
    #[serde(default)]
    pub floor_applied: bool,
    #[serde(default)]
    pub cap_applied: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LapsePreventionObservation {
    pub raw_gap: f64,
    pub applied_top_up: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap: Option<f64>,
    pub budget_shortfall: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TransferLeg {
    pub account_id: String,
    pub signed_amount: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InterFundTransferObservation {
    pub transfer_id: String,
    pub legs: Vec<TransferLeg>,
    #[serde(default)]
    pub fee_deducted: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpectedGuaranteePresence {
    pub kind: GuaranteeBaseKind,
    pub base_id: String,
    pub value: f64,
}

/// Independent per-policy-month balance-presence evidence captured from source
/// contract state rather than observed output rows (`#827`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContractValueExpectedPresence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_balance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_fund: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_loan: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guarantees: Vec<ExpectedGuaranteePresence>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyMonthContractValueObservation {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub policy_id: String,
    pub product_family: ContractValueProductFamily,
    pub is_exited: bool,
    pub eom_inforce: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<AccountRollForwardObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loan: Option<PolicyLoanObservation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guarantees: Vec<GuaranteeBaseObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lapse_prevention: Option<LapsePreventionObservation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transfers: Vec<InterFundTransferObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_presence: Option<ContractValueExpectedPresence>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportedBlockValueTotals {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub reported_account_value: f64,
    pub reported_policy_loans: f64,
    pub reported_side_fund: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContractValueExceptionKind {
    RollForwardMismatch,
    NonFiniteValue,
    UnitWeightedInconsistency,
    LoanBalanceMismatch,
    LoanLimitExceeded,
    GuaranteeBaseMismatch,
    LapsePreventionMismatch,
    TransferImbalance,
    ContinuityGap,
    PostExitBalanceRecreation,
    BlockRollupMismatch,
    DuplicatePolicyMonth,
    MissingInteriorMonth,
    OmittedBalance,
}

impl ContractValueExceptionKind {
    const fn is_av01(self) -> bool {
        matches!(
            self,
            Self::RollForwardMismatch | Self::NonFiniteValue | Self::UnitWeightedInconsistency
        )
    }

    const fn is_av02(self) -> bool {
        matches!(
            self,
            Self::LoanBalanceMismatch
                | Self::LoanLimitExceeded
                | Self::GuaranteeBaseMismatch
                | Self::LapsePreventionMismatch
                | Self::TransferImbalance
        )
    }

    pub const fn control_id(self) -> &'static str {
        if self.is_av01() {
            "AV-01"
        } else if self.is_av02() {
            "AV-02"
        } else {
            "AV-03"
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContractValueException {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub policy_id: String,
    pub balance_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_seq: Option<u32>,
    pub kind: ContractValueExceptionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abs_diff: Option<f64>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContractValueScopeSummary {
    pub scenario_id: usize,
    pub block_id: String,
    pub policy_month_count: usize,
    #[serde(default)]
    pub account_observations_checked: usize,
    pub closing_account_value_sum: f64,
    pub closing_policy_loans_sum: f64,
    pub closing_side_fund_sum: f64,
    pub abs_residual_sum: f64,
    pub exception_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContractValueVerificationReport {
    pub numerical_policy_hash: String,
    pub applicable_policies_checked: usize,
    pub policy_month_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub block_scopes: Vec<ContractValueScopeSummary>,
    pub cohort_bias: CohortBiasSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_differing_event: Option<ContractValueException>,
    pub total_exception_count: usize,
    pub exceptions_truncated: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub exception_counts_by_kind: BTreeMap<ContractValueExceptionKind, usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exceptions: Vec<ContractValueException>,
    pub av01_passed: bool,
    pub av02_passed: bool,
    pub av03_passed: bool,
}

impl ContractValueVerificationReport {
    #[inline]
    pub const fn all_passed(&self) -> bool {
        self.av01_passed && self.av02_passed && self.av03_passed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ContinuityTag<'d> {
    Account(&'d str),
    SideFund(&'d str),
    Loan,
    Guarantee(GuaranteeBaseKind, &'d str),
}

impl ContinuityTag<'_> {
    #[inline]
    const fn domain(self) -> u8 {
        match self {
            Self::Account(_) => 0,
            Self::SideFund(_) => 1,
            Self::Loan => 2,
            Self::Guarantee(_, _) => 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ContinuityKey {
    Account(Box<str>),
    SideFund(Box<str>),
    Loan,
    Guarantee(GuaranteeBaseKind, Box<str>),
}

impl ContinuityKey {
    #[inline]
    const fn domain(&self) -> u8 {
        match self {
            Self::Account(_) => 0,
            Self::SideFund(_) => 1,
            Self::Loan => 2,
            Self::Guarantee(_, _) => 3,
        }
    }

    #[inline]
    fn matches(&self, tag: ContinuityTag<'_>) -> bool {
        match (self, tag) {
            (Self::Account(a), ContinuityTag::Account(b)) => a.as_ref() == b,
            (Self::SideFund(a), ContinuityTag::SideFund(b)) => a.as_ref() == b,
            (Self::Loan, ContinuityTag::Loan) => true,
            (Self::Guarantee(ka, a), ContinuityTag::Guarantee(kb, b)) => {
                *ka == kb && a.as_ref() == b
            }
            _ => false,
        }
    }

    fn from_tag(tag: ContinuityTag<'_>) -> Self {
        match tag {
            ContinuityTag::Account(s) => Self::Account(Box::<str>::from(s)),
            ContinuityTag::SideFund(s) => Self::SideFund(Box::<str>::from(s)),
            ContinuityTag::Loan => Self::Loan,
            ContinuityTag::Guarantee(k, s) => Self::Guarantee(k, Box::<str>::from(s)),
        }
    }

    #[inline]
    fn label(&self) -> BalanceLabel<'_> {
        match self {
            Self::Account(s) | Self::SideFund(s) => BalanceLabel::Borrowed(s.as_ref()),
            Self::Loan => BalanceLabel::Borrowed("policy_loan"),
            Self::Guarantee(k, s) => BalanceLabel::Guarantee(*k, s.as_ref()),
        }
    }

    #[inline]
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Account(s) | Self::SideFund(s) | Self::Guarantee(_, s) => s.len(),
            Self::Loan => 0,
        }
    }
}

/// Per-balance continuity state (`#812`, `#819`, `#827`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct ContinuitySlot {
    last_valid: Option<(u32, f64, bool)>,
    first_invalid_after_valid: Option<u32>,
    pending_omit_month: Option<u32>,
    last_observed_month: Option<u32>,
}

impl ContinuitySlot {
    fn mark_pending_omission(&mut self, month: u32) {
        self.record_invalid_after_valid(month);
        self.pending_omit_month = Some(month);
    }

    fn mark_expected_invalid(&mut self, month: u32) {
        self.record_invalid_after_valid(month);
    }

    #[inline]
    fn record_invalid_after_valid(&mut self, month: u32) {
        if self.last_valid.is_none_or(|(vm, _, _)| month > vm) {
            self.first_invalid_after_valid = Some(
                self.first_invalid_after_valid
                    .map_or(month, |m| m.min(month)),
            );
        }
    }

    fn mark_invalid(&mut self, month: u32) -> bool {
        self.last_observed_month = Some(self.last_observed_month.map_or(month, |m| m.max(month)));
        let resolved = self.pending_omit_month == Some(month);
        if resolved {
            self.pending_omit_month = None;
        }
        self.record_invalid_after_valid(month);
        resolved
    }

    fn set_valid(&mut self, month: u32, closing: f64, exited: bool) -> bool {
        self.last_observed_month = Some(self.last_observed_month.map_or(month, |m| m.max(month)));
        let resolved = self.pending_omit_month == Some(month);
        self.last_valid = Some((month, closing, exited));
        self.first_invalid_after_valid = None;
        self.pending_omit_month = None;
        resolved
    }
}

/// Owned per-policy continuity state retained across months in inline mode (`#791`).
///
/// Keys allocate `Box<str>` only on first observation of a new account or guarantee
/// base for that policy; steady-state months perform zero heap allocations.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContractValueCursor {
    continuity: Vec<(ContinuityKey, ContinuitySlot)>,
    last_month: Option<u32>,
    last_valid_inforce_month: Option<u32>,
    prev_valid_inforce: Option<(u32, bool)>,
    exited: bool,
    applicable: bool,
}

impl ContractValueCursor {
    /// Owned heap bytes held by this cursor (`Vec` capacity + boxed key strings).
    #[inline]
    pub fn heap_bytes(&self) -> usize {
        self.continuity.capacity() * std::mem::size_of::<(ContinuityKey, ContinuitySlot)>()
            + self
                .continuity
                .iter()
                .map(|(k, _)| k.heap_bytes())
                .sum::<usize>()
    }
}

#[derive(Clone, Copy)]
enum BalanceLabel<'d> {
    Borrowed(&'d str),
    Guarantee(GuaranteeBaseKind, &'d str),
}

impl std::fmt::Display for BalanceLabel<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Borrowed(s) => f.write_str(s),
            Self::Guarantee(kind, base_id) => write!(f, "guarantee:{}:{base_id}", kind.as_str()),
        }
    }
}

impl From<BalanceLabel<'_>> for String {
    fn from(label: BalanceLabel<'_>) -> Self {
        label.to_string()
    }
}

impl<'d> ContinuityTag<'d> {
    #[inline]
    fn label(self) -> BalanceLabel<'d> {
        match self {
            Self::Account(s) | Self::SideFund(s) => BalanceLabel::Borrowed(s),
            Self::Loan => BalanceLabel::Borrowed("policy_loan"),
            Self::Guarantee(k, s) => BalanceLabel::Guarantee(k, s),
        }
    }
}

trait PolicyContinuityState<'d> {
    fn last_month(&self) -> Option<u32>;
    fn set_last_month(&mut self, month: u32);
    fn last_valid_inforce_month(&self) -> Option<u32>;
    fn prev_valid_inforce(&self) -> Option<(u32, bool)>;
    fn advance_valid_inforce(&mut self, month: u32, exited_now: bool);
    fn exited(&self) -> bool;
    fn applicable(&self) -> bool;
    fn set_applicable(&mut self, applicable: bool);
    fn get_slot(&self, tag: ContinuityTag<'d>) -> Option<ContinuitySlot>;
    fn slot_mut(&mut self, tag: ContinuityTag<'d>) -> &mut ContinuitySlot;
    fn mark_slot_invalid(&mut self, tag: ContinuityTag<'d>, month: u32) -> bool;
    fn mark_slot_pending_omission(&mut self, tag: ContinuityTag<'d>, month: u32) {
        self.slot_mut(tag).mark_pending_omission(month);
    }
    fn mark_slot_expected_invalid(&mut self, tag: ContinuityTag<'d>, month: u32) {
        self.slot_mut(tag).mark_expected_invalid(month);
    }
    fn set_slot_valid(
        &mut self,
        tag: ContinuityTag<'d>,
        month: u32,
        closing: f64,
        exited: bool,
    ) -> bool;
    fn for_each_slot_mut(&mut self, f: impl FnMut(u8, BalanceLabel<'_>, &mut ContinuitySlot));
}

#[derive(Default)]
struct PolicyGroupState<'d> {
    continuity: Vec<(ContinuityTag<'d>, ContinuitySlot)>,
    last_month: Option<u32>,
    last_valid_inforce_month: Option<u32>,
    prev_valid_inforce: Option<(u32, bool)>,
    exited: bool,
    applicable: bool,
}

impl PolicyGroupState<'_> {
    fn reset(&mut self) {
        self.continuity.clear();
        self.last_month = None;
        self.last_valid_inforce_month = None;
        self.prev_valid_inforce = None;
        self.exited = false;
        self.applicable = false;
    }
}

impl<'d> PolicyContinuityState<'d> for PolicyGroupState<'d> {
    #[inline]
    fn last_month(&self) -> Option<u32> {
        self.last_month
    }
    #[inline]
    fn set_last_month(&mut self, month: u32) {
        self.last_month = Some(month);
    }
    #[inline]
    fn last_valid_inforce_month(&self) -> Option<u32> {
        self.last_valid_inforce_month
    }
    #[inline]
    fn prev_valid_inforce(&self) -> Option<(u32, bool)> {
        self.prev_valid_inforce
    }
    #[inline]
    fn advance_valid_inforce(&mut self, month: u32, exited_now: bool) {
        self.prev_valid_inforce = self.last_valid_inforce_month.map(|m| (m, self.exited));
        if exited_now {
            self.exited = true;
        }
        self.last_valid_inforce_month = Some(month);
    }
    #[inline]
    fn exited(&self) -> bool {
        self.exited
    }
    #[inline]
    fn applicable(&self) -> bool {
        self.applicable
    }
    #[inline]
    fn set_applicable(&mut self, applicable: bool) {
        self.applicable = applicable;
    }
    fn get_slot(&self, tag: ContinuityTag<'d>) -> Option<ContinuitySlot> {
        self.continuity
            .iter()
            .find(|(k, _)| *k == tag)
            .map(|(_, slot)| *slot)
    }
    fn slot_mut(&mut self, tag: ContinuityTag<'d>) -> &mut ContinuitySlot {
        if let Some(i) = self.continuity.iter().position(|(k, _)| *k == tag) {
            return &mut self.continuity[i].1;
        }
        self.continuity.push((tag, ContinuitySlot::default()));
        &mut self.continuity.last_mut().unwrap().1
    }
    fn mark_slot_invalid(&mut self, tag: ContinuityTag<'d>, month: u32) -> bool {
        if let Some((_, slot)) = self.continuity.iter_mut().find(|(k, _)| *k == tag) {
            slot.mark_invalid(month)
        } else {
            let mut slot = ContinuitySlot::default();
            let resolved = slot.mark_invalid(month);
            self.continuity.push((tag, slot));
            resolved
        }
    }
    fn set_slot_valid(
        &mut self,
        tag: ContinuityTag<'d>,
        month: u32,
        closing: f64,
        exited: bool,
    ) -> bool {
        if let Some((_, slot)) = self.continuity.iter_mut().find(|(k, _)| *k == tag) {
            slot.set_valid(month, closing, exited)
        } else {
            let mut slot = ContinuitySlot::default();
            let resolved = slot.set_valid(month, closing, exited);
            self.continuity.push((tag, slot));
            resolved
        }
    }
    fn for_each_slot_mut(&mut self, mut f: impl FnMut(u8, BalanceLabel<'_>, &mut ContinuitySlot)) {
        for (tag, slot) in &mut self.continuity {
            f(tag.domain(), tag.label(), slot);
        }
    }
}

impl<'d> PolicyContinuityState<'d> for ContractValueCursor {
    #[inline]
    fn last_month(&self) -> Option<u32> {
        self.last_month
    }
    #[inline]
    fn set_last_month(&mut self, month: u32) {
        self.last_month = Some(month);
    }
    #[inline]
    fn last_valid_inforce_month(&self) -> Option<u32> {
        self.last_valid_inforce_month
    }
    #[inline]
    fn prev_valid_inforce(&self) -> Option<(u32, bool)> {
        self.prev_valid_inforce
    }
    #[inline]
    fn advance_valid_inforce(&mut self, month: u32, exited_now: bool) {
        self.prev_valid_inforce = self.last_valid_inforce_month.map(|m| (m, self.exited));
        if exited_now {
            self.exited = true;
        }
        self.last_valid_inforce_month = Some(month);
    }
    #[inline]
    fn exited(&self) -> bool {
        self.exited
    }
    #[inline]
    fn applicable(&self) -> bool {
        self.applicable
    }
    #[inline]
    fn set_applicable(&mut self, applicable: bool) {
        self.applicable = applicable;
    }
    fn get_slot(&self, tag: ContinuityTag<'d>) -> Option<ContinuitySlot> {
        self.continuity
            .iter()
            .find(|(k, _)| k.matches(tag))
            .map(|(_, slot)| *slot)
    }
    fn slot_mut(&mut self, tag: ContinuityTag<'d>) -> &mut ContinuitySlot {
        if let Some(i) = self.continuity.iter().position(|(k, _)| k.matches(tag)) {
            return &mut self.continuity[i].1;
        }
        self.continuity
            .push((ContinuityKey::from_tag(tag), ContinuitySlot::default()));
        &mut self.continuity.last_mut().unwrap().1
    }
    fn mark_slot_invalid(&mut self, tag: ContinuityTag<'d>, month: u32) -> bool {
        if let Some((_, slot)) = self.continuity.iter_mut().find(|(k, _)| k.matches(tag)) {
            slot.mark_invalid(month)
        } else {
            let mut slot = ContinuitySlot::default();
            let resolved = slot.mark_invalid(month);
            self.continuity.push((ContinuityKey::from_tag(tag), slot));
            resolved
        }
    }
    fn set_slot_valid(
        &mut self,
        tag: ContinuityTag<'d>,
        month: u32,
        closing: f64,
        exited: bool,
    ) -> bool {
        if let Some((_, slot)) = self.continuity.iter_mut().find(|(k, _)| k.matches(tag)) {
            slot.set_valid(month, closing, exited)
        } else {
            let mut slot = ContinuitySlot::default();
            let resolved = slot.set_valid(month, closing, exited);
            self.continuity.push((ContinuityKey::from_tag(tag), slot));
            resolved
        }
    }
    fn for_each_slot_mut(&mut self, mut f: impl FnMut(u8, BalanceLabel<'_>, &mut ContinuitySlot)) {
        for (key, slot) in &mut self.continuity {
            f(key.domain(), key.label(), slot);
        }
    }
}

#[derive(Default)]
struct PolicyMonthTotals {
    account_observations_checked: usize,
    closing_account_value_sum: f64,
    closing_policy_loans_sum: f64,
    closing_side_fund_sum: f64,
    abs_residual_sum: f64,
    newly_applicable: bool,
}

trait CvSink<'d> {
    fn push_raw(&mut self, scenario_id: usize, block_id: &'d str, exc: ContractValueException);
    fn push_pending_omission(
        &mut self,
        scenario_id: usize,
        block_id: &'d str,
        domain: u8,
        from_expected: bool,
        exc: ContractValueException,
    );
    fn resolve_pending_omission(
        &mut self,
        obs: &'d PolicyMonthContractValueObservation,
        domain: u8,
        bal: BalanceLabel<'_>,
    );
    fn record_bias(
        &mut self,
        obs: &'d PolicyMonthContractValueObservation,
        balance_id: &'d str,
        expected: f64,
        actual: f64,
        passed: bool,
    );
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn emit_cv_err<'d>(
    sink: &mut impl CvSink<'d>,
    scenario_id: usize,
    block_id: &'d str,
    month: u32,
    policy_id: &str,
    balance_id: impl Into<String>,
    event_seq: Option<u32>,
    kind: ContractValueExceptionKind,
    expected: Option<f64>,
    actual: Option<f64>,
    reason: String,
) {
    let abs_diff = expected.zip(actual).map(|(e, a)| (a - e).abs());
    sink.push_raw(
        scenario_id,
        block_id,
        ContractValueException {
            scenario_id,
            block_id: block_id.to_string(),
            month,
            policy_id: policy_id.to_string(),
            balance_id: balance_id.into(),
            event_seq,
            kind,
            expected,
            actual,
            abs_diff,
            reason,
        },
    );
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn obs_cv_err<'d>(
    sink: &mut impl CvSink<'d>,
    obs: &'d PolicyMonthContractValueObservation,
    bal: impl Into<String>,
    seq: Option<u32>,
    kind: ContractValueExceptionKind,
    expected: Option<f64>,
    actual: Option<f64>,
    reason: String,
) {
    emit_cv_err(
        sink,
        obs.scenario_id,
        &obs.block_id,
        obs.month,
        &obs.policy_id,
        bal,
        seq,
        kind,
        expected,
        actual,
        reason,
    );
}

#[allow(clippy::too_many_arguments)]
fn check_continuity_and_exit<'d>(
    rule: &DeterministicRule,
    sink: &mut impl CvSink<'d>,
    obs: &'d PolicyMonthContractValueObservation,
    group: &mut impl PolicyContinuityState<'d>,
    ckey: ContinuityTag<'d>,
    bal: BalanceLabel<'d>,
    opening: f64,
    closing: f64,
    active_closing: f64,
    enforce_exit_zero: bool,
    seq: Option<u32>,
    already_exited: bool,
    exited_now: bool,
    balance_valid: bool,
) {
    let tol0 = rule.effective_tolerance(0.0);
    let prev_slot = group.get_slot(ckey);
    let prev_valid = prev_slot.and_then(|s| s.last_valid);
    let first_invalid = prev_slot.and_then(|s| s.first_invalid_after_valid);

    let prior_valid = if group.last_valid_inforce_month() == Some(obs.month) {
        group.prev_valid_inforce()
    } else {
        group
            .last_valid_inforce_month()
            .map(|m| (m, group.exited()))
    };
    if prev_valid.is_none()
        && !first_invalid.is_some_and(|im| im < obs.month)
        && balance_valid
        && let Some(prev_m) = obs.month.checked_sub(1)
        && prior_valid == Some((prev_m, false))
        && opening.abs() > tol0
    {
        obs_cv_err(
            sink,
            obs,
            bal,
            None,
            ContractValueExceptionKind::OmittedBalance,
            Some(opening),
            None,
            format!("omitted prior m{prev_m} balance `{bal}` (opening {opening:.6})"),
        );
    }
    // Compare against the last valid closing when this row is a new month (not a duplicate
    // of `vm`) and no invalid observation of this balance occurred in a strictly intervening
    // month (so true interior gaps still compare, while invalid middle months do not trigger
    // stale comparisons against an older month, even across an invalid-first valid duplicate).
    if let Some((vm, prev_close, _)) = prev_valid
        && obs.month > vm
        && !first_invalid.is_some_and(|im| im < obs.month)
        && let Ok((false, _)) = check_det(rule, prev_close, opening)
    {
        obs_cv_err(
            sink,
            obs,
            bal,
            None,
            ContractValueExceptionKind::ContinuityGap,
            Some(prev_close),
            Some(opening),
            format!("opening {opening:.6} != prior {prev_close:.6} on `{bal}`"),
        );
    }
    if prev_slot.is_some()
        && (already_exited || prev_valid.is_some_and(|(_, _, prev_ex)| prev_ex))
        && (closing.abs() > tol0 || active_closing.abs() > tol0)
    {
        obs_cv_err(
            sink,
            obs,
            bal,
            seq,
            ContractValueExceptionKind::PostExitBalanceRecreation,
            Some(0.0),
            Some(closing),
            format!("post-exit recreated active {closing:.6} on `{bal}`"),
        );
    }
    if exited_now && enforce_exit_zero && active_closing.abs() > tol0 {
        obs_cv_err(
            sink,
            obs,
            bal,
            seq,
            ContractValueExceptionKind::PostExitBalanceRecreation,
            Some(0.0),
            Some(active_closing),
            format!("exited policy retained {active_closing:.6} on `{bal}`"),
        );
    }

    // First valid observation for this balance in a month establishes continuity state;
    // invalid observations record the earliest invalid month after `last_valid` so a later
    // valid duplicate can still fill the missing slot without losing intervening-invalid evidence.
    if balance_valid {
        if prev_valid.is_none_or(|(vm, _, _)| obs.month > vm)
            && group.set_slot_valid(ckey, obs.month, closing, already_exited || exited_now)
        {
            sink.resolve_pending_omission(obs, ckey.domain(), bal);
        }
    } else if group.mark_slot_invalid(ckey, obs.month) {
        sink.resolve_pending_omission(obs, ckey.domain(), bal);
    }
}

struct BatchSink<'d> {
    exceptions: Vec<ContractValueException>,
    pending_omissions: Vec<(&'d str, u8, bool, ContractValueException)>,
    resolved_omissions: Vec<(usize, &'d str, u32, &'d str, u8, String)>,
    scope_exceptions: BTreeMap<(usize, &'d str), usize>,
    bias_records: Vec<(
        &'d PolicyMonthContractValueObservation,
        &'d str,
        f64,
        f64,
        bool,
    )>,
    worst: CvWorstRecord,
}

impl<'d> CvSink<'d> for BatchSink<'d> {
    fn push_raw(&mut self, scenario_id: usize, block_id: &'d str, exc: ContractValueException) {
        *self
            .scope_exceptions
            .entry((scenario_id, block_id))
            .or_insert(0) += 1;
        self.exceptions.push(exc);
    }

    fn push_pending_omission(
        &mut self,
        _scenario_id: usize,
        block_id: &'d str,
        domain: u8,
        from_expected: bool,
        exc: ContractValueException,
    ) {
        self.pending_omissions
            .push((block_id, domain, from_expected, exc));
    }

    fn resolve_pending_omission(
        &mut self,
        obs: &'d PolicyMonthContractValueObservation,
        domain: u8,
        bal: BalanceLabel<'_>,
    ) {
        self.resolved_omissions.push((
            obs.scenario_id,
            obs.block_id.as_str(),
            obs.month,
            obs.policy_id.as_str(),
            domain,
            bal.to_string(),
        ));
    }

    fn record_bias(
        &mut self,
        obs: &'d PolicyMonthContractValueObservation,
        balance_id: &'d str,
        expected: f64,
        actual: f64,
        passed: bool,
    ) {
        self.bias_records
            .push((obs, balance_id, expected, actual, passed));
        self.worst
            .observe((actual - expected).abs(), obs, balance_id);
    }
}

fn pending_omission_replaces(
    cand_exp: bool,
    cand: &ContractValueException,
    cur_exp: bool,
    cur: &ContractValueException,
) -> bool {
    cand_exp
        .cmp(&cur_exp)
        .then_with(|| {
            cand.expected
                .map_or(0.0, f64::abs)
                .total_cmp(&cur.expected.map_or(0.0, f64::abs))
        })
        .then_with(|| cv_exception_sort_key(cur).cmp(&cv_exception_sort_key(cand)))
        .is_gt()
}

fn insert_best_pending_omission<K: Ord>(
    best: &mut BTreeMap<K, (bool, ContractValueException)>,
    key: K,
    from_expected: bool,
    exc: ContractValueException,
) {
    match best.entry(key) {
        std::collections::btree_map::Entry::Vacant(v) => {
            v.insert((from_expected, exc));
        }
        std::collections::btree_map::Entry::Occupied(mut o) => {
            if pending_omission_replaces(from_expected, &exc, o.get().0, &o.get().1) {
                o.insert((from_expected, exc));
            }
        }
    }
}

fn cv_exception_sort_key(e: &ContractValueException) -> impl Ord + '_ {
    (
        e.scenario_id,
        e.block_id.as_str(),
        e.month,
        e.policy_id.as_str(),
        e.balance_id.as_str(),
        e.event_seq,
        e.kind,
        e.reason.as_str(),
    )
}

fn trim_cv_exceptions(excs: &mut Vec<ContractValueException>, limit: usize) {
    if excs.len() > limit {
        excs.sort_by(|a, b| cv_exception_sort_key(a).cmp(&cv_exception_sort_key(b)));
        excs.truncate(limit);
    }
}

#[derive(Debug, Clone, Default)]
struct CvExceptionCounters {
    total_count: usize,
    counts_by_kind: BTreeMap<ContractValueExceptionKind, usize>,
    av01_failed: bool,
    av02_failed: bool,
    av03_failed: bool,
    preview: Vec<ContractValueException>,
}

impl CvExceptionCounters {
    fn push(&mut self, exc: ContractValueException) {
        self.total_count += 1;
        *self.counts_by_kind.entry(exc.kind).or_insert(0) += 1;
        if exc.kind.is_av01() {
            self.av01_failed = true;
        } else if exc.kind.is_av02() {
            self.av02_failed = true;
        } else {
            self.av03_failed = true;
        }
        self.preview.push(exc);
        trim_cv_exceptions(&mut self.preview, MAX_STORED_CONTRACT_VALUE_EXCEPTIONS * 2);
    }

    fn merge(&mut self, other: Self) {
        self.total_count += other.total_count;
        self.av01_failed |= other.av01_failed;
        self.av02_failed |= other.av02_failed;
        self.av03_failed |= other.av03_failed;
        for (k, v) in other.counts_by_kind {
            *self.counts_by_kind.entry(k).or_insert(0) += v;
        }
        self.preview.extend(other.preview);
        trim_cv_exceptions(&mut self.preview, MAX_STORED_CONTRACT_VALUE_EXCEPTIONS * 2);
    }
}

/// Canonical worst-record tie-breaker matching `(scenario_id, block_id, policy_id, month, balance_id)`.
#[derive(Debug, Clone, Default)]
struct CvWorstRecord {
    max_abs_error: f64,
    has_key: bool,
    scenario_id: usize,
    block_id: String,
    policy_id: String,
    month: u32,
    balance_id: String,
}

impl CvWorstRecord {
    #[inline]
    fn observe_key(&mut self, abs_err: f64, key: (usize, &str, &str, u32, &str)) {
        let replace = !self.has_key
            || abs_err > self.max_abs_error
            || (abs_err == self.max_abs_error
                && key
                    < (
                        self.scenario_id,
                        self.block_id.as_str(),
                        self.policy_id.as_str(),
                        self.month,
                        self.balance_id.as_str(),
                    ));
        if replace {
            self.max_abs_error = abs_err;
            self.has_key = true;
            self.scenario_id = key.0;
            copy_str_reuse(&mut self.block_id, key.1);
            copy_str_reuse(&mut self.policy_id, key.2);
            self.month = key.3;
            copy_str_reuse(&mut self.balance_id, key.4);
        }
    }

    #[inline]
    fn observe(
        &mut self,
        abs_err: f64,
        obs: &PolicyMonthContractValueObservation,
        balance_id: &str,
    ) {
        self.observe_key(
            abs_err,
            (
                obs.scenario_id,
                obs.block_id.as_str(),
                obs.policy_id.as_str(),
                obs.month,
                balance_id,
            ),
        );
    }

    fn merge(&mut self, other: Self) {
        if other.has_key {
            self.observe_key(
                other.max_abs_error,
                (
                    other.scenario_id,
                    &other.block_id,
                    &other.policy_id,
                    other.month,
                    &other.balance_id,
                ),
            );
        }
    }

    fn format_id(&self) -> Option<String> {
        self.has_key.then(|| {
            format!(
                "s{}/{}/m{}/{}/{}",
                self.scenario_id, self.block_id, self.month, self.policy_id, self.balance_id
            )
        })
    }
}

#[derive(Debug, Clone, Default)]
struct CvScopeExact {
    policy_month_count: usize,
    account_observations_checked: usize,
    exception_count: usize,
    sums: [ExactF64Sum; 4],
}

impl CvScopeExact {
    fn add_totals(&mut self, t: &PolicyMonthTotals) {
        self.account_observations_checked += t.account_observations_checked;
        self.sums[0].add(t.closing_account_value_sum);
        self.sums[1].add(t.closing_policy_loans_sum);
        self.sums[2].add(t.closing_side_fund_sum);
        self.sums[3].add(t.abs_residual_sum);
    }

    fn merge_from(&mut self, other: &Self) {
        self.policy_month_count += other.policy_month_count;
        self.account_observations_checked += other.account_observations_checked;
        self.exception_count += other.exception_count;
        for (dst, src) in self.sums.iter_mut().zip(&other.sums) {
            dst.merge(src);
        }
    }

    fn to_summary(&self, scenario_id: usize, block_id: String) -> ContractValueScopeSummary {
        ContractValueScopeSummary {
            scenario_id,
            block_id,
            policy_month_count: self.policy_month_count,
            account_observations_checked: self.account_observations_checked,
            closing_account_value_sum: self.sums[0].to_f64(),
            closing_policy_loans_sum: self.sums[1].to_f64(),
            closing_side_fund_sum: self.sums[2].to_f64(),
            abs_residual_sum: self.sums[3].to_f64(),
            exception_count: self.exception_count,
        }
    }
}

struct ChunkSink<'a> {
    exceptions: &'a mut CvExceptionCounters,
    pending_omissions: &'a mut Vec<(u8, bool, ContractValueException)>,
    resolved_omissions: &'a mut Vec<(String, u8, String)>,
    scope_exception_count: &'a mut usize,
    bias: &'a mut CohortBiasAccumulator,
    worst: &'a mut CvWorstRecord,
}

impl<'d> CvSink<'d> for ChunkSink<'_> {
    fn push_raw(&mut self, _scenario_id: usize, _block_id: &'d str, exc: ContractValueException) {
        *self.scope_exception_count += 1;
        self.exceptions.push(exc);
    }

    fn push_pending_omission(
        &mut self,
        _scenario_id: usize,
        _block_id: &'d str,
        domain: u8,
        from_expected: bool,
        exc: ContractValueException,
    ) {
        self.pending_omissions.push((domain, from_expected, exc));
    }

    fn resolve_pending_omission(
        &mut self,
        obs: &'d PolicyMonthContractValueObservation,
        domain: u8,
        bal: BalanceLabel<'_>,
    ) {
        self.resolved_omissions
            .push((obs.policy_id.clone(), domain, bal.to_string()));
    }

    fn record_bias(
        &mut self,
        obs: &'d PolicyMonthContractValueObservation,
        balance_id: &'d str,
        expected: f64,
        actual: f64,
        passed: bool,
    ) {
        self.bias.push(expected, actual, passed, String::new);
        self.worst
            .observe((actual - expected).abs(), obs, balance_id);
    }
}

struct RollupSink<'a> {
    exceptions: &'a mut CvExceptionCounters,
    block_scopes: &'a mut BTreeMap<(usize, String), CvScopeExact>,
}

impl<'d> CvSink<'d> for RollupSink<'_> {
    fn push_raw(&mut self, scenario_id: usize, block_id: &'d str, exc: ContractValueException) {
        if let Some(scope) = self
            .block_scopes
            .get_mut(&(scenario_id, block_id.to_string()))
        {
            scope.exception_count += 1;
        }
        self.exceptions.push(exc);
    }

    fn push_pending_omission(
        &mut self,
        _scenario_id: usize,
        _block_id: &'d str,
        _domain: u8,
        _from_expected: bool,
        _exc: ContractValueException,
    ) {
    }

    fn resolve_pending_omission(
        &mut self,
        _obs: &'d PolicyMonthContractValueObservation,
        _domain: u8,
        _bal: BalanceLabel<'_>,
    ) {
    }

    fn record_bias(
        &mut self,
        _obs: &'d PolicyMonthContractValueObservation,
        _balance_id: &'d str,
        _expected: f64,
        _actual: f64,
        _passed: bool,
    ) {
    }
}

/// Chunk-local streaming partial for inline Phase-2 `AV-01..03` checks (`#791`).
#[derive(Debug, Clone)]
pub struct ContractValueChunkPartial {
    scenario_id: usize,
    block_id: String,
    month: u32,
    scope: CvScopeExact,
    newly_applicable_count: usize,
    exceptions: CvExceptionCounters,
    pending_omissions: Vec<(u8, bool, ContractValueException)>,
    resolved_omissions: Vec<(String, u8, String)>,
    bias: CohortBiasAccumulator,
    worst: CvWorstRecord,
}

impl ContractValueChunkPartial {
    pub fn new(scenario_id: usize, block_id: &str, month: u32) -> Self {
        Self {
            scenario_id,
            block_id: block_id.to_string(),
            month,
            scope: CvScopeExact::default(),
            newly_applicable_count: 0,
            exceptions: CvExceptionCounters::default(),
            pending_omissions: Vec::new(),
            resolved_omissions: Vec::new(),
            bias: CohortBiasAccumulator::new(false),
            worst: CvWorstRecord::default(),
        }
    }

    /// Evaluate one policy-month observation in chronological per-policy order
    /// (`obs.month >= cursor.last_month`) without retaining it.
    ///
    /// Decreasing months return `Err` without rewinding cursor state.
    pub fn push_observation(
        &mut self,
        obs: &PolicyMonthContractValueObservation,
        cursor: &mut ContractValueCursor,
        rule: &DeterministicRule,
    ) -> Result<(), String> {
        if obs.scenario_id != self.scenario_id
            || obs.block_id != self.block_id
            || obs.month != self.month
        {
            return Err(format!(
                "contract_value chunk partial key mismatch: expected=({}, '{}', {}), actual=({}, '{}', {})",
                self.scenario_id,
                self.block_id,
                self.month,
                obs.scenario_id,
                obs.block_id,
                obs.month
            ));
        }
        let mut sink = ChunkSink {
            exceptions: &mut self.exceptions,
            pending_omissions: &mut self.pending_omissions,
            resolved_omissions: &mut self.resolved_omissions,
            scope_exception_count: &mut self.scope.exception_count,
            bias: &mut self.bias,
            worst: &mut self.worst,
        };
        let t = check_policy_month(rule, obs, cursor, &mut sink)?;
        self.scope.policy_month_count += 1;
        if t.newly_applicable {
            self.newly_applicable_count += 1;
        }
        self.scope.add_totals(&t);
        Ok(())
    }

    /// Merge another chunk partial from the same `(scenario_id, block_id, month)`.
    pub fn merge(&mut self, other: Self) {
        self.scope.merge_from(&other.scope);
        self.newly_applicable_count += other.newly_applicable_count;
        self.exceptions.merge(other.exceptions);
        self.pending_omissions.extend(other.pending_omissions);
        self.resolved_omissions.extend(other.resolved_omissions);
        self.bias.merge(&other.bias);
        self.worst.merge(other.worst);
    }

    #[inline]
    pub fn has_activity(&self) -> bool {
        self.scope.policy_month_count > 0 || self.exceptions.total_count > 0
    }
}

/// Bounded streaming accumulator for inline Phase-2 `AV-01..03` reconciliation (`#791`).
#[derive(Debug, Clone)]
pub struct ContractValueInlineAccumulator {
    applicable_policies_checked: usize,
    policy_month_count: usize,
    block_scopes: BTreeMap<(usize, String), CvScopeExact>,
    exceptions: CvExceptionCounters,
    bias: CohortBiasAccumulator,
    worst: CvWorstRecord,
}

impl Default for ContractValueInlineAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl ContractValueInlineAccumulator {
    pub fn new() -> Self {
        Self {
            applicable_policies_checked: 0,
            policy_month_count: 0,
            block_scopes: BTreeMap::new(),
            exceptions: CvExceptionCounters::default(),
            bias: CohortBiasAccumulator::new(false),
            worst: CvWorstRecord::default(),
        }
    }

    /// Absorb one marched block-month partial and optional reported totals.
    ///
    /// A reported total without observations is reconciled against `(0.0, 0.0, 0.0)`
    /// without fabricating a synthetic `block_scopes` entry; missing reported totals
    /// emit no rollup exception (matching batch `reconcile_contract_values`).
    pub fn absorb_block_month(
        &mut self,
        scenario_id: usize,
        block_id: &str,
        month: u32,
        partial: Option<ContractValueChunkPartial>,
        reported: Option<&ReportedBlockValueTotals>,
        numerical_policy: &NumericalPolicy,
    ) -> Result<(), String> {
        let av_metric = numerical_policy.metric(ACCOUNT_VALUE_METRIC_ID)?;
        let rule = av_metric.deterministic.as_ref().ok_or_else(|| {
            format!("NumericalPolicy metric `{ACCOUNT_VALUE_METRIC_ID}` missing deterministic rule")
        })?;
        let observed = match partial {
            Some(mut p) => {
                if p.scenario_id != scenario_id || p.block_id != block_id || p.month != month {
                    return Err(format!(
                        "contract_value inline accumulator key mismatch: expected=({scenario_id}, '{block_id}', {month}), actual=({}, '{}', {})",
                        p.scenario_id, p.block_id, p.month
                    ));
                }
                if !p.pending_omissions.is_empty() {
                    let resolved: HashSet<(&str, u8, &str)> = p
                        .resolved_omissions
                        .iter()
                        .map(|(pid, domain, bal)| (pid.as_str(), *domain, bal.as_str()))
                        .collect();
                    let mut best: BTreeMap<(String, u8, String), (bool, ContractValueException)> =
                        BTreeMap::new();
                    for (domain, from_expected, exc) in std::mem::take(&mut p.pending_omissions) {
                        if resolved.contains(&(
                            exc.policy_id.as_str(),
                            domain,
                            exc.balance_id.as_str(),
                        )) {
                            continue;
                        }
                        let key = (exc.policy_id.clone(), domain, exc.balance_id.clone());
                        insert_best_pending_omission(&mut best, key, from_expected, exc);
                    }
                    for (_, exc) in best.into_values() {
                        p.scope.exception_count += 1;
                        p.exceptions.push(exc);
                    }
                }
                p.resolved_omissions.clear();
                if p.has_activity() {
                    self.applicable_policies_checked += p.newly_applicable_count;
                    self.policy_month_count += p.scope.policy_month_count;
                    self.exceptions.merge(p.exceptions);
                    self.bias.merge(&p.bias);
                    self.worst.merge(p.worst);
                    let obs_sums = (
                        p.scope.sums[0].to_f64(),
                        p.scope.sums[1].to_f64(),
                        p.scope.sums[2].to_f64(),
                    );
                    self.block_scopes
                        .entry((scenario_id, block_id.to_string()))
                        .or_default()
                        .merge_from(&p.scope);
                    obs_sums
                } else {
                    (0.0, 0.0, 0.0)
                }
            }
            None => (0.0, 0.0, 0.0),
        };
        if let Some(bt) = reported {
            let mut rollup_sink = RollupSink {
                exceptions: &mut self.exceptions,
                block_scopes: &mut self.block_scopes,
            };
            check_reported_block_totals(bt, observed, rule, &mut rollup_sink)?;
        }
        Ok(())
    }

    /// Merge another per-block accumulator in deterministic order.
    pub fn merge(&mut self, other: Self) {
        self.applicable_policies_checked += other.applicable_policies_checked;
        self.policy_month_count += other.policy_month_count;
        for (k, v) in other.block_scopes {
            self.block_scopes
                .entry(k)
                .and_modify(|s| s.merge_from(&v))
                .or_insert(v);
        }
        self.exceptions.merge(other.exceptions);
        self.bias.merge(&other.bias);
        self.worst.merge(other.worst);
    }

    /// Finalize into a [`ContractValueVerificationReport`] (`percentiles_omitted = true`).
    pub fn finish(
        self,
        numerical_policy: &NumericalPolicy,
    ) -> Result<ContractValueVerificationReport, String> {
        let numerical_policy_hash = numerical_policy.compute_hash()?;
        let av_metric = numerical_policy.metric(ACCOUNT_VALUE_METRIC_ID)?;
        let mut cohort_bias = self
            .bias
            .finish(CONTRACT_VALUE_COHORT_ID, av_metric.materiality.as_ref());
        cohort_bias.worst_record_id = self.worst.format_id();
        let mut exceptions = self.exceptions.preview;
        exceptions.sort_by(|a, b| cv_exception_sort_key(a).cmp(&cv_exception_sort_key(b)));
        let total_exception_count = self.exceptions.total_count;
        let exceptions_truncated = total_exception_count > MAX_STORED_CONTRACT_VALUE_EXCEPTIONS;
        exceptions.truncate(MAX_STORED_CONTRACT_VALUE_EXCEPTIONS);
        let first_differing_event = exceptions.first().cloned();
        let av03_failed = self.exceptions.av03_failed || cohort_bias.materiality_breached;
        Ok(ContractValueVerificationReport {
            numerical_policy_hash,
            applicable_policies_checked: self.applicable_policies_checked,
            policy_month_count: self.policy_month_count,
            block_scopes: self
                .block_scopes
                .into_iter()
                .map(|((s, b), v)| v.to_summary(s, b))
                .collect(),
            cohort_bias,
            first_differing_event,
            total_exception_count,
            exceptions_truncated,
            exception_counts_by_kind: self.exceptions.counts_by_kind,
            exceptions,
            av01_passed: !self.exceptions.av01_failed,
            av02_passed: !self.exceptions.av02_failed,
            av03_passed: !av03_failed,
        })
    }
}

fn check_det(rule: &DeterministicRule, exp: f64, act: f64) -> Result<(bool, f64), String> {
    match compare_deterministic_value(rule, exp, act) {
        DeterministicPointOutcome::Passed { abs_diff, .. } => Ok((true, abs_diff)),
        DeterministicPointOutcome::FailedTolerance { abs_diff, .. } => Ok((false, abs_diff)),
        DeterministicPointOutcome::FailedNonFinite { reason } => Err(reason),
    }
}

#[allow(clippy::too_many_arguments)]
fn check_account<'d>(
    rule: &DeterministicRule,
    obs: &'d PolicyMonthContractValueObservation,
    a: &'d AccountRollForwardObservation,
    already_exited: bool,
    exited_now: bool,
    inforce_valid: bool,
    sink: &mut impl CvSink<'d>,
    group: &mut impl PolicyContinuityState<'d>,
    totals: &mut PolicyMonthTotals,
) -> Result<(), String> {
    totals.account_observations_checked += 1;
    let vals = [
        a.opening,
        a.allocated_premium,
        a.net_transfers,
        a.interest_or_return,
        a.charges,
        a.withdrawals,
        a.claims_released,
        a.surrender_released,
        a.maturity_released,
        a.noncash_adjustment,
        a.closing,
        a.inforce_weight,
        a.inforce_weighted_closing,
    ];
    let ckey = if a.balance_kind == BalanceKind::SideFund {
        ContinuityTag::SideFund(a.balance_id.as_str())
    } else {
        ContinuityTag::Account(a.balance_id.as_str())
    };
    if vals.iter().any(|v| !v.is_finite()) {
        if group.mark_slot_invalid(ckey, obs.month) {
            sink.resolve_pending_omission(
                obs,
                ckey.domain(),
                BalanceLabel::Borrowed(a.balance_id.as_str()),
            );
        }
        obs_cv_err(
            sink,
            obs,
            &a.balance_id,
            a.events.first().map(|e| e.seq),
            ContractValueExceptionKind::NonFiniteValue,
            None,
            None,
            "non-finite account field".into(),
        );
        return Ok(());
    }
    let exp = a.opening + a.allocated_premium + a.net_transfers + a.interest_or_return
        - a.charges
        - a.withdrawals
        - a.claims_released
        - a.surrender_released
        - a.maturity_released
        + a.noncash_adjustment;
    let (ok, diff) = check_det(rule, exp, a.closing)?;
    totals.abs_residual_sum += diff;
    sink.record_bias(obs, a.balance_id.as_str(), exp, a.closing, ok);

    let last_seq = a.events.last().map(|e| e.seq);
    if !ok {
        obs_cv_err(
            sink,
            obs,
            &a.balance_id,
            last_seq,
            ContractValueExceptionKind::RollForwardMismatch,
            Some(exp),
            Some(a.closing),
            format!("closing {:.6} != expected {exp:.6}", a.closing),
        );
    }
    let mut event_nonfinite = false;
    if !a.events.is_empty() {
        let (mut prev_seq, mut ev_sum) = (None::<u32>, 0.0);
        for ev in &a.events {
            if !ev.delta.is_finite() {
                event_nonfinite = true;
                obs_cv_err(
                    sink,
                    obs,
                    &a.balance_id,
                    Some(ev.seq),
                    ContractValueExceptionKind::NonFiniteValue,
                    None,
                    Some(ev.delta),
                    "non-finite event".into(),
                );
            } else {
                ev_sum += ev.delta;
            }
            if prev_seq.is_some_and(|p| ev.seq <= p) {
                obs_cv_err(
                    sink,
                    obs,
                    &a.balance_id,
                    Some(ev.seq),
                    ContractValueExceptionKind::RollForwardMismatch,
                    prev_seq.map(|p| (p + 1) as f64),
                    Some(ev.seq as f64),
                    "non-monotonic event seq".into(),
                );
            }
            prev_seq = Some(ev.seq);
        }
        if let Ok((false, _)) = check_det(rule, a.opening + ev_sum, a.closing) {
            obs_cv_err(
                sink,
                obs,
                &a.balance_id,
                last_seq,
                ContractValueExceptionKind::RollForwardMismatch,
                Some(a.opening + ev_sum),
                Some(a.closing),
                "event delta sum mismatch".into(),
            );
        }
    }
    let exp_w = if a.unit_basis {
        a.closing * a.inforce_weight
    } else {
        a.closing
    };
    if let Ok((false, _)) = check_det(rule, exp_w, a.inforce_weighted_closing) {
        obs_cv_err(
            sink,
            obs,
            &a.balance_id,
            None,
            ContractValueExceptionKind::UnitWeightedInconsistency,
            Some(exp_w),
            Some(a.inforce_weighted_closing),
            "unit vs weighted closing mismatch".into(),
        );
    }
    let act_w = if a.unit_basis {
        a.inforce_weighted_closing
    } else {
        a.closing
    };
    check_continuity_and_exit(
        rule,
        sink,
        obs,
        group,
        ckey,
        BalanceLabel::Borrowed(a.balance_id.as_str()),
        a.opening,
        a.closing,
        act_w,
        true,
        last_seq,
        already_exited,
        exited_now,
        inforce_valid && !event_nonfinite,
    );
    match a.balance_kind {
        BalanceKind::AccountValue => {
            totals.closing_account_value_sum += a.inforce_weighted_closing;
        }
        BalanceKind::SideFund => {
            totals.closing_side_fund_sum += a.inforce_weighted_closing;
        }
        _ => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_loan<'d>(
    rule: &DeterministicRule,
    obs: &'d PolicyMonthContractValueObservation,
    l: &PolicyLoanObservation,
    already_exited: bool,
    exited_now: bool,
    inforce_valid: bool,
    sink: &mut impl CvSink<'d>,
    group: &mut impl PolicyContinuityState<'d>,
    totals: &mut PolicyMonthTotals,
) -> Result<(), String> {
    let vals = [
        l.opening_principal,
        l.opening_capitalised_interest,
        l.opening_accrued_interest,
        l.advances,
        l.interest_accrued,
        l.interest_capitalised,
        l.repayments,
        l.settled_at_death,
        l.settled_at_surrender,
        l.settled_at_maturity,
        l.loan_loss,
        l.closing_balance,
    ];
    if vals.iter().any(|v| !v.is_finite()) || l.loan_limit.is_some_and(|v| !v.is_finite()) {
        if group.mark_slot_invalid(ContinuityTag::Loan, obs.month) {
            sink.resolve_pending_omission(
                obs,
                ContinuityTag::Loan.domain(),
                BalanceLabel::Borrowed("policy_loan"),
            );
        }
        obs_cv_err(
            sink,
            obs,
            "policy_loan",
            None,
            ContractValueExceptionKind::NonFiniteValue,
            None,
            None,
            "non-finite loan".into(),
        );
        return Ok(());
    }
    let open = l.opening_principal + l.opening_capitalised_interest + l.opening_accrued_interest;
    let exp = open + l.advances + l.interest_accrued
        - l.repayments
        - l.settled_at_death
        - l.settled_at_surrender
        - l.settled_at_maturity
        - l.loan_loss;
    let (ok, diff) = check_det(rule, exp, l.closing_balance)?;
    totals.abs_residual_sum += diff;
    if !ok {
        obs_cv_err(
            sink,
            obs,
            "policy_loan",
            None,
            ContractValueExceptionKind::LoanBalanceMismatch,
            Some(exp),
            Some(l.closing_balance),
            format!("loan {:.6} != {exp:.6}", l.closing_balance),
        );
    }
    if let Some(lim) = l.loan_limit
        && !l.is_overloan
        && l.closing_balance > lim + rule.effective_tolerance(lim)
    {
        obs_cv_err(
            sink,
            obs,
            "policy_loan",
            None,
            ContractValueExceptionKind::LoanLimitExceeded,
            Some(lim),
            Some(l.closing_balance),
            format!("loan {:.6} > limit {lim:.6}", l.closing_balance),
        );
    }
    check_continuity_and_exit(
        rule,
        sink,
        obs,
        group,
        ContinuityTag::Loan,
        BalanceLabel::Borrowed("policy_loan"),
        open,
        l.closing_balance,
        l.closing_balance,
        true,
        None,
        already_exited,
        exited_now,
        inforce_valid,
    );
    totals.closing_policy_loans_sum += l.closing_balance;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_expected_balance<'d>(
    obs: &'d PolicyMonthContractValueObservation,
    group: &mut impl PolicyContinuityState<'d>,
    sink: &mut impl CvSink<'d>,
    tag: ContinuityTag<'d>,
    label: BalanceLabel<'d>,
    val: f64,
    tol0: f64,
    present: bool,
    already_exited: bool,
    has_app: &mut bool,
) {
    if !val.is_finite() {
        group.mark_slot_expected_invalid(tag, obs.month);
        obs_cv_err(
            sink,
            obs,
            label,
            None,
            ContractValueExceptionKind::NonFiniteValue,
            None,
            None,
            format!("non-finite expected balance `{label}`"),
        );
        return;
    }
    let mag = val.abs();
    if mag <= tol0 {
        return;
    }
    *has_app = true;
    if present || already_exited {
        return;
    }
    if group
        .get_slot(tag)
        .is_some_and(|s| s.last_observed_month == Some(obs.month))
    {
        return;
    }
    sink.push_pending_omission(
        obs.scenario_id,
        &obs.block_id,
        tag.domain(),
        true,
        ContractValueException {
            scenario_id: obs.scenario_id,
            block_id: obs.block_id.clone(),
            month: obs.month,
            policy_id: obs.policy_id.clone(),
            balance_id: label.to_string(),
            event_seq: None,
            kind: ContractValueExceptionKind::OmittedBalance,
            expected: Some(mag),
            actual: None,
            abs_diff: None,
            reason: format!("omitted expected balance `{label}` (expected {mag:.6})"),
        },
    );
    group.mark_slot_pending_omission(tag, obs.month);
}

fn check_expected_presence<'d>(
    rule: &DeterministicRule,
    obs: &'d PolicyMonthContractValueObservation,
    exp: &'d ContractValueExpectedPresence,
    group: &mut impl PolicyContinuityState<'d>,
    sink: &mut impl CvSink<'d>,
    already_exited: bool,
    has_app: &mut bool,
) -> Result<(), String> {
    let tol0 = rule.effective_tolerance(0.0);
    match (exp.account_balance_id.as_deref(), exp.account_value) {
        (Some(id), Some(val)) => {
            if id.trim().is_empty() {
                obs_cv_err(
                    sink,
                    obs,
                    "account_value",
                    None,
                    ContractValueExceptionKind::NonFiniteValue,
                    None,
                    None,
                    "blank expected account balance_id".into(),
                );
            } else {
                let present = obs.accounts.iter().any(|a| {
                    a.balance_id == id
                        && a.balance_kind != BalanceKind::SideFund
                        && (obs.product_family.supports_account_or_fund()
                            || a.balance_kind == BalanceKind::DividendDeposit)
                });
                check_expected_balance(
                    obs,
                    group,
                    sink,
                    ContinuityTag::Account(id),
                    BalanceLabel::Borrowed(id),
                    val,
                    tol0,
                    present,
                    already_exited,
                    has_app,
                );
            }
        }
        (Some(id), None) => {
            let bal = if id.trim().is_empty() {
                "account_value"
            } else {
                id
            };
            obs_cv_err(
                sink,
                obs,
                bal,
                None,
                ContractValueExceptionKind::NonFiniteValue,
                None,
                None,
                "incomplete expected account_value pair (missing value)".into(),
            );
        }
        (None, Some(_)) => {
            obs_cv_err(
                sink,
                obs,
                "account_value",
                None,
                ContractValueExceptionKind::NonFiniteValue,
                None,
                None,
                "incomplete expected account_value pair (missing balance_id)".into(),
            );
        }
        (None, None) => {}
    }
    if let Some(val) = exp.side_fund {
        let present = obs.product_family.supports_account_or_fund()
            && obs
                .accounts
                .iter()
                .any(|a| a.balance_id == "side_fund" && a.balance_kind == BalanceKind::SideFund);
        check_expected_balance(
            obs,
            group,
            sink,
            ContinuityTag::SideFund("side_fund"),
            BalanceLabel::Borrowed("side_fund"),
            val,
            tol0,
            present,
            already_exited,
            has_app,
        );
    }
    if let Some(val) = exp.policy_loan {
        check_expected_balance(
            obs,
            group,
            sink,
            ContinuityTag::Loan,
            BalanceLabel::Borrowed("policy_loan"),
            val,
            tol0,
            obs.loan.is_some(),
            already_exited,
            has_app,
        );
    }
    try_for_each_canonical(
        &exp.guarantees,
        |g| (g.kind, g.base_id.as_str()),
        |eg| {
            let label = BalanceLabel::Guarantee(eg.kind, eg.base_id.as_str());
            let tag = ContinuityTag::Guarantee(eg.kind, eg.base_id.as_str());
            if eg.base_id.trim().is_empty() {
                obs_cv_err(
                    sink,
                    obs,
                    label,
                    None,
                    ContractValueExceptionKind::NonFiniteValue,
                    None,
                    None,
                    "blank expected guarantee base_id".into(),
                );
                return Ok::<(), String>(());
            }
            let present = obs
                .guarantees
                .iter()
                .any(|g| g.kind == eg.kind && g.base_id == eg.base_id);
            check_expected_balance(
                obs,
                group,
                sink,
                tag,
                label,
                eg.value,
                tol0,
                present,
                already_exited,
                has_app,
            );
            Ok(())
        },
    )?;
    Ok(())
}

fn check_policy_month<'d>(
    rule: &DeterministicRule,
    obs: &'d PolicyMonthContractValueObservation,
    group: &mut impl PolicyContinuityState<'d>,
    sink: &mut impl CvSink<'d>,
) -> Result<PolicyMonthTotals, String> {
    if let Some(prev_m) = group.last_month() {
        if obs.month < prev_m {
            return Err(format!(
                "non-monotonic contract_value observation on {}: month {} after {} (chronological stream required)",
                obs.policy_id, obs.month, prev_m
            ));
        }
        if obs.month == prev_m {
            obs_cv_err(
                sink,
                obs,
                "__policy_month__",
                None,
                ContractValueExceptionKind::DuplicatePolicyMonth,
                Some(1.0),
                Some(2.0),
                format!(
                    "duplicate policy-month observation on {} at m{}",
                    obs.policy_id, obs.month
                ),
            );
        } else if obs.month - prev_m > 1 {
            let expected_month = prev_m + 1;
            obs_cv_err(
                sink,
                obs,
                "__policy_month__",
                None,
                ContractValueExceptionKind::MissingInteriorMonth,
                Some(expected_month as f64),
                Some(obs.month as f64),
                format!(
                    "missing interior month(s) on {} (m{} -> m{}, expected m{})",
                    obs.policy_id, prev_m, obs.month, expected_month
                ),
            );
        }
    }
    group.set_last_month(obs.month);

    let mut totals = PolicyMonthTotals::default();
    let was_applicable = group.applicable();
    let already_exited = group.exited();
    let inforce_valid = obs.eom_inforce.is_finite();
    let exited_now = obs.is_exited || (inforce_valid && obs.eom_inforce < INFORCE_FLOOR);
    let mut has_app = false;

    if !inforce_valid {
        obs_cv_err(
            sink,
            obs,
            "__inforce__",
            None,
            ContractValueExceptionKind::NonFiniteValue,
            None,
            None,
            "non-finite eom_inforce".into(),
        );
    }
    if already_exited && obs.eom_inforce >= INFORCE_FLOOR {
        obs_cv_err(
            sink,
            obs,
            "__inforce__",
            None,
            ContractValueExceptionKind::PostExitBalanceRecreation,
            Some(0.0),
            Some(obs.eom_inforce),
            "exited policy reactivated".into(),
        );
    }
    try_for_each_canonical(
        &obs.accounts,
        |a| (a.balance_id.as_str(), a.balance_kind),
        |a| {
            if !obs.product_family.supports_account_or_fund()
                && a.balance_kind != BalanceKind::DividendDeposit
            {
                return Ok(());
            }
            has_app = true;
            check_account(
                rule,
                obs,
                a,
                already_exited,
                exited_now,
                inforce_valid,
                sink,
                group,
                &mut totals,
            )
        },
    )?;
    if let Some(l) = &obs.loan {
        has_app = true;
        check_loan(
            rule,
            obs,
            l,
            already_exited,
            exited_now,
            inforce_valid,
            sink,
            group,
            &mut totals,
        )?;
    }
    try_for_each_canonical(
        &obs.guarantees,
        |g| (g.kind, g.base_id.as_str()),
        |g| {
            has_app = true;
            let g_label = BalanceLabel::Guarantee(g.kind, g.base_id.as_str());
            if [
                g.opening,
                g.rollup_or_credit,
                g.reset_adjustment,
                g.withdrawal_adjustment,
                g.fee_or_amortization,
                g.floor_cap_adjustment,
                g.closing,
            ]
            .iter()
            .any(|v| !v.is_finite())
            {
                if group.mark_slot_invalid(
                    ContinuityTag::Guarantee(g.kind, g.base_id.as_str()),
                    obs.month,
                ) {
                    sink.resolve_pending_omission(
                        obs,
                        ContinuityTag::Guarantee(g.kind, g.base_id.as_str()).domain(),
                        g_label,
                    );
                }
                obs_cv_err(
                    sink,
                    obs,
                    g_label,
                    None,
                    ContractValueExceptionKind::NonFiniteValue,
                    None,
                    None,
                    "non-finite guarantee".into(),
                );
                return Ok(());
            }
            let exp_g = g.opening + g.rollup_or_credit + g.reset_adjustment
                - g.withdrawal_adjustment
                - g.fee_or_amortization
                + g.floor_cap_adjustment;
            let (ok, diff) = check_det(rule, exp_g, g.closing)?;
            totals.abs_residual_sum += diff;
            if !ok {
                obs_cv_err(
                    sink,
                    obs,
                    g_label,
                    None,
                    ContractValueExceptionKind::GuaranteeBaseMismatch,
                    Some(exp_g),
                    Some(g.closing),
                    format!("`{g_label}` mismatch"),
                );
            }
            check_continuity_and_exit(
                rule,
                sink,
                obs,
                group,
                ContinuityTag::Guarantee(g.kind, g.base_id.as_str()),
                g_label,
                g.opening,
                g.closing,
                g.closing,
                false,
                None,
                already_exited,
                exited_now,
                inforce_valid,
            );
            Ok::<(), String>(())
        },
    )?;
    if let Some(lp) = &obs.lapse_prevention {
        has_app = true;
        if ![lp.raw_gap, lp.applied_top_up, lp.budget_shortfall]
            .iter()
            .all(|v| v.is_finite())
            || lp.cap.is_some_and(|c| !c.is_finite())
        {
            obs_cv_err(
                sink,
                obs,
                "lapse_prevention",
                None,
                ContractValueExceptionKind::NonFiniteValue,
                None,
                None,
                "non-finite lapse prevention".into(),
            );
        } else {
            let tol0 = rule.effective_tolerance(lp.raw_gap);
            let recon = lp.applied_top_up + lp.budget_shortfall;
            let (ok, _) = check_det(rule, lp.raw_gap, recon)?;
            if !ok
                || !lp.cap.is_none_or(|c| lp.applied_top_up <= c + tol0)
                || lp.applied_top_up < -tol0
                || lp.budget_shortfall < -tol0
            {
                obs_cv_err(
                    sink,
                    obs,
                    "lapse_prevention",
                    None,
                    ContractValueExceptionKind::LapsePreventionMismatch,
                    Some(lp.raw_gap),
                    Some(recon),
                    "lapse-prevention mismatch or cap breach".into(),
                );
            }
        }
    }
    for tr in &obs.transfers {
        has_app = true;
        if !tr.fee_deducted.is_finite() || tr.legs.iter().any(|l| !l.signed_amount.is_finite()) {
            obs_cv_err(
                sink,
                obs,
                format!("transfer:{}", tr.transfer_id),
                None,
                ContractValueExceptionKind::NonFiniteValue,
                None,
                None,
                "non-finite transfer".into(),
            );
            continue;
        }
        let mut net_sum = ExactF64Sum::default();
        for l in &tr.legs {
            net_sum.add(l.signed_amount);
        }
        net_sum.add(tr.fee_deducted);
        let net = net_sum.to_f64();
        if tr.legs.is_empty() || !check_det(rule, 0.0, net)?.0 {
            obs_cv_err(
                sink,
                obs,
                format!("transfer:{}", tr.transfer_id),
                None,
                ContractValueExceptionKind::TransferImbalance,
                Some(0.0),
                Some(net),
                format!("transfer net {net:.6} != 0"),
            );
        }
    }
    let exited_before_month = if group.last_valid_inforce_month() == Some(obs.month) {
        group.prev_valid_inforce().is_some_and(|(_, ex)| ex)
    } else {
        group.exited()
    };
    if let Some(exp) = obs.expected_presence.as_ref() {
        check_expected_presence(
            rule,
            obs,
            exp,
            group,
            sink,
            exited_before_month,
            &mut has_app,
        )?;
    }
    if has_app {
        group.set_applicable(true);
        if !was_applicable {
            totals.newly_applicable = true;
        }
    }
    if !exited_before_month && let Some(prev_m) = obs.month.checked_sub(1) {
        let tol0 = rule.effective_tolerance(0.0);
        group.for_each_slot_mut(|domain, label, slot| {
            if let Some((vm, close, false)) = slot.last_valid
                && vm == prev_m
                && slot.first_invalid_after_valid.is_none()
                && close.abs() > tol0
            {
                sink.push_pending_omission(
                    obs.scenario_id,
                    &obs.block_id,
                    domain,
                    false,
                    ContractValueException {
                        scenario_id: obs.scenario_id,
                        block_id: obs.block_id.clone(),
                        month: obs.month,
                        policy_id: obs.policy_id.clone(),
                        balance_id: label.to_string(),
                        event_seq: None,
                        kind: ContractValueExceptionKind::OmittedBalance,
                        expected: Some(close),
                        actual: None,
                        abs_diff: None,
                        reason: format!(
                            "omitted non-zero balance `{label}` (prior m{prev_m} closing {close:.6})"
                        ),
                    },
                );
                slot.mark_pending_omission(obs.month);
            }
        });
    }
    if (obs.is_exited || inforce_valid)
        && group
            .last_valid_inforce_month()
            .is_none_or(|m| obs.month > m)
    {
        group.advance_valid_inforce(obs.month, exited_now);
    }
    Ok(totals)
}

fn check_reported_block_totals<'d>(
    bt: &'d ReportedBlockValueTotals,
    observed: (f64, f64, f64),
    rule: &DeterministicRule,
    sink: &mut impl CvSink<'d>,
) -> Result<(), String> {
    let (av, loan, sf) = observed;
    for (bal, calc, rep) in [
        ("__block_account_value__", av, bt.reported_account_value),
        ("__block_policy_loans__", loan, bt.reported_policy_loans),
        ("__block_side_fund__", sf, bt.reported_side_fund),
    ] {
        if !calc.is_finite() || !rep.is_finite() {
            emit_cv_err(
                sink,
                bt.scenario_id,
                &bt.block_id,
                bt.month,
                "__block__",
                bal,
                None,
                ContractValueExceptionKind::NonFiniteValue,
                Some(calc),
                Some(rep),
                "non-finite block total".into(),
            );
        } else if !check_det(rule, calc, rep)?.0 {
            emit_cv_err(
                sink,
                bt.scenario_id,
                &bt.block_id,
                bt.month,
                "__block__",
                bal,
                None,
                ContractValueExceptionKind::BlockRollupMismatch,
                Some(calc),
                Some(rep),
                format!("block total {rep:.6} != {calc:.6}"),
            );
        }
    }
    Ok(())
}

/// Reconcile per-policy-month accounts, loans, guarantee bases, lapse prevention,
/// internal transfers, continuity, post-exit active balances, and block rollups (`#634`).
pub fn reconcile_contract_values(
    observations: &[PolicyMonthContractValueObservation],
    block_totals: &[ReportedBlockValueTotals],
    numerical_policy: &NumericalPolicy,
) -> Result<ContractValueVerificationReport, String> {
    reconcile_contract_values_impl(observations, block_totals, numerical_policy)
}

fn reconcile_contract_values_impl<'d>(
    observations: &'d [PolicyMonthContractValueObservation],
    block_totals: &'d [ReportedBlockValueTotals],
    numerical_policy: &NumericalPolicy,
) -> Result<ContractValueVerificationReport, String> {
    let numerical_policy_hash = numerical_policy.compute_hash()?;
    let av_metric = numerical_policy.metric(ACCOUNT_VALUE_METRIC_ID)?;
    let rule = av_metric.deterministic.as_ref().ok_or_else(|| {
        format!("NumericalPolicy metric `{ACCOUNT_VALUE_METRIC_ID}` missing deterministic rule")
    })?;

    let mut ordered: Vec<&'d PolicyMonthContractValueObservation> = observations.iter().collect();
    ordered.sort_by(|a, b| {
        (a.scenario_id, &a.block_id, &a.policy_id, a.month).cmp(&(
            b.scenario_id,
            &b.block_id,
            &b.policy_id,
            b.month,
        ))
    });

    let mut sink = BatchSink {
        exceptions: Vec::new(),
        pending_omissions: Vec::new(),
        resolved_omissions: Vec::new(),
        scope_exceptions: BTreeMap::new(),
        bias_records: Vec::new(),
        worst: CvWorstRecord::default(),
    };
    let mut scope_totals: BTreeMap<(usize, &'d str), ContractValueScopeSummary> = BTreeMap::new();
    let mut agg_by_month: BTreeMap<(usize, &'d str, u32), (f64, f64, f64)> = BTreeMap::new();
    let mut current_group: Option<(usize, &'d str, &'d str)> = None;
    let mut group = PolicyGroupState::default();
    let mut applicable_policy_count = 0usize;

    for obs in ordered {
        let pol_key = (
            obs.scenario_id,
            obs.block_id.as_str(),
            obs.policy_id.as_str(),
        );
        if current_group != Some(pol_key) {
            if group.applicable {
                applicable_policy_count += 1;
            }
            group.reset();
            current_group = Some(pol_key);
        }

        let scope = scope_totals
            .entry((obs.scenario_id, obs.block_id.as_str()))
            .or_insert_with(|| ContractValueScopeSummary {
                scenario_id: obs.scenario_id,
                block_id: obs.block_id.clone(),
                policy_month_count: 0,
                account_observations_checked: 0,
                closing_account_value_sum: 0.0,
                closing_policy_loans_sum: 0.0,
                closing_side_fund_sum: 0.0,
                abs_residual_sum: 0.0,
                exception_count: 0,
            });
        scope.policy_month_count += 1;

        let t = check_policy_month(rule, obs, &mut group, &mut sink)?;
        scope.account_observations_checked += t.account_observations_checked;
        scope.closing_account_value_sum += t.closing_account_value_sum;
        scope.closing_policy_loans_sum += t.closing_policy_loans_sum;
        scope.closing_side_fund_sum += t.closing_side_fund_sum;
        scope.abs_residual_sum += t.abs_residual_sum;
        let agg = agg_by_month
            .entry((obs.scenario_id, obs.block_id.as_str(), obs.month))
            .or_insert((0.0, 0.0, 0.0));
        agg.0 += t.closing_account_value_sum;
        agg.1 += t.closing_policy_loans_sum;
        agg.2 += t.closing_side_fund_sum;
    }
    if group.applicable {
        applicable_policy_count += 1;
    }

    for bt in block_totals {
        let observed = agg_by_month
            .get(&(bt.scenario_id, bt.block_id.as_str(), bt.month))
            .copied()
            .unwrap_or((0.0, 0.0, 0.0));
        check_reported_block_totals(bt, observed, rule, &mut sink)?;
    }

    if !sink.pending_omissions.is_empty() {
        let resolved: HashSet<(usize, &str, u32, &str, u8, &str)> = sink
            .resolved_omissions
            .iter()
            .map(|&(s, b, m, p, domain, ref bal)| (s, b, m, p, domain, bal.as_str()))
            .collect();
        let mut best = BTreeMap::new();
        for (bid, domain, from_expected, exc) in sink.pending_omissions {
            if resolved.contains(&(
                exc.scenario_id,
                bid,
                exc.month,
                exc.policy_id.as_str(),
                domain,
                exc.balance_id.as_str(),
            )) {
                continue;
            }
            let key = (
                exc.scenario_id,
                bid,
                exc.month,
                exc.policy_id.clone(),
                domain,
                exc.balance_id.clone(),
            );
            insert_best_pending_omission(&mut best, key, from_expected, exc);
        }
        for ((sid, bid, _, _, _, _), (_, exc)) in best {
            *sink.scope_exceptions.entry((sid, bid)).or_insert(0) += 1;
            sink.exceptions.push(exc);
        }
    }
    let mut exceptions = sink.exceptions;
    exceptions.sort_by(|a, b| cv_exception_sort_key(a).cmp(&cv_exception_sort_key(b)));
    for (k, cnt) in sink.scope_exceptions {
        if let Some(s) = scope_totals.get_mut(&k) {
            s.exception_count = cnt;
        }
    }

    let mut exception_counts_by_kind: BTreeMap<ContractValueExceptionKind, usize> = BTreeMap::new();
    let (mut f1, mut f2, mut f3) = (false, false, false);
    for exc in &exceptions {
        *exception_counts_by_kind.entry(exc.kind).or_insert(0) += 1;
        if exc.kind.is_av01() {
            f1 = true;
        } else if exc.kind.is_av02() {
            f2 = true;
        } else {
            f3 = true;
        }
    }
    let mut cohort_bias = evaluate_cohort_bias_by(
        CONTRACT_VALUE_COHORT_ID,
        &sink.bias_records,
        |r| (r.2, r.3, r.4),
        |r| {
            format!(
                "s{}/{}/m{}/{}/{}",
                r.0.scenario_id, r.0.block_id, r.0.month, r.0.policy_id, r.1
            )
        },
        av_metric.materiality.as_ref(),
    );
    cohort_bias.worst_record_id = sink.worst.format_id();
    if cohort_bias.materiality_breached {
        f3 = true;
    }

    let first_differing_event = exceptions.first().cloned();
    let total_exception_count = exceptions.len();
    let exceptions_truncated = total_exception_count > MAX_STORED_CONTRACT_VALUE_EXCEPTIONS;
    exceptions.truncate(MAX_STORED_CONTRACT_VALUE_EXCEPTIONS);

    Ok(ContractValueVerificationReport {
        numerical_policy_hash,
        applicable_policies_checked: applicable_policy_count,
        policy_month_count: observations.len(),
        block_scopes: scope_totals.into_values().collect(),
        cohort_bias,
        first_differing_event,
        total_exception_count,
        exceptions_truncated,
        exception_counts_by_kind,
        exceptions,
        av01_passed: !f1,
        av02_passed: !f2,
        av03_passed: !f3,
    })
}

/// Merge per-scenario [`ContractValueVerificationReport`]s into one portfolio summary (`AV-03`).
pub fn merge_scenario_contract_value_reports(
    reports: &[&ContractValueVerificationReport],
    numerical_policy: &NumericalPolicy,
) -> Result<ContractValueVerificationReport, String> {
    if reports.is_empty() {
        return reconcile_contract_values(&[], &[], numerical_policy);
    }
    let expected_hash = numerical_policy.compute_hash()?;
    check_consistent_policy_hashes(
        "contract_value",
        &expected_hash,
        reports
            .iter()
            .enumerate()
            .map(|(i, r)| (i, r.numerical_policy_hash.as_str())),
    )?;
    if reports.len() == 1 {
        return Ok(reports[0].clone());
    }
    let av_metric = numerical_policy.metric(ACCOUNT_VALUE_METRIC_ID)?;
    let mut merged = reports[0].clone();
    merged.numerical_policy_hash = expected_hash;
    for r in &reports[1..] {
        merged.applicable_policies_checked += r.applicable_policies_checked;
        merged.policy_month_count += r.policy_month_count;
        merged.block_scopes.extend(r.block_scopes.iter().cloned());
        merged.total_exception_count += r.total_exception_count;
        merged.exceptions_truncated |= r.exceptions_truncated;
        for (&kind, &cnt) in &r.exception_counts_by_kind {
            *merged.exception_counts_by_kind.entry(kind).or_insert(0) += cnt;
        }
        merged.exceptions.extend(r.exceptions.iter().cloned());
        if let Some(ev) = &r.first_differing_event
            && merged
                .first_differing_event
                .as_ref()
                .is_none_or(|c| cv_exception_sort_key(ev) < cv_exception_sort_key(c))
        {
            merged.first_differing_event = Some(ev.clone());
        }
        merged.av01_passed &= r.av01_passed;
        merged.av02_passed &= r.av02_passed;
        merged.av03_passed &= r.av03_passed;
    }
    merged.block_scopes.sort_by(|a, b| {
        (a.scenario_id, a.block_id.as_str()).cmp(&(b.scenario_id, b.block_id.as_str()))
    });
    let cbs: Vec<&CohortBiasSummary> = reports.iter().map(|r| &r.cohort_bias).collect();
    merged.cohort_bias = merge_cohort_bias_summaries(
        CONTRACT_VALUE_COHORT_ID,
        &cbs,
        av_metric.materiality.as_ref(),
        None,
    );
    merged.av03_passed &= !merged.cohort_bias.materiality_breached;
    merged
        .exceptions
        .sort_by(|a, b| cv_exception_sort_key(a).cmp(&cv_exception_sort_key(b)));
    if merged.exceptions.len() > MAX_STORED_CONTRACT_VALUE_EXCEPTIONS {
        merged
            .exceptions
            .truncate(MAX_STORED_CONTRACT_VALUE_EXCEPTIONS);
        merged.exceptions_truncated = true;
    }
    merged.first_differing_event = merged
        .exceptions
        .first()
        .cloned()
        .or(merged.first_differing_event);
    Ok(merged)
}

/// Built-in `ControlDefinition`s for `#634` (`AV-01..03`).
pub fn contract_value_control_definitions() -> Vec<ControlDefinition> {
    use ControlFrequency::EndOfRun;
    use ControlScope::{Block, Policy};
    [
        ("AV-01", "valuation_actuary", "Reconcile account/fund opening-to-closing roll-forwards, ordered events, and unit vs. inforce-weighted balances", Policy, EndOfRun, "per_contract_account_rollforward_conserved"),
        ("AV-02", "valuation_actuary", "Reconcile policy loans and limits, guarantee bases (floors/caps/resets), lapse-prevention deposits, and zero-sum transfers", Policy, EndOfRun, "separate_loan_guarantee_lapse_and_transfer_subledgers"),
        ("AV-03", "valuation_actuary", "Verify next-opening continuity, post-exit active-balance prohibition, applicability, block rollups, and first differing event", Block, EndOfRun, "continuity_no_post_exit_recreation_and_block_rollup"),
    ]
    .into_iter()
    .map(|(id, owner, purpose, scope, freq, rule)| ControlDefinition {
        control_id: id.to_string(), owner_role: owner.to_string(), business_purpose: purpose.to_string(),
        applicable_products: ProductApplicability::All, applicable_bases: BasisApplicability::All,
        scope, frequency: freq, severity: ControlSeverity::Required, comparison_rule: rule.to_string(),
        required_evidence: vec![CONTRACT_VALUE_EVIDENCE_KEY.to_string()],
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{
        ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, PublicationStatus,
        ResultQuality, derive_publication_status,
    };

    #[allow(clippy::too_many_arguments)]
    fn ul_obs(
        pid: &str,
        m: u32,
        open: f64,
        prem: f64,
        intr: f64,
        chg: f64,
        wd: f64,
        close: f64,
    ) -> PolicyMonthContractValueObservation {
        PolicyMonthContractValueObservation {
            scenario_id: 0,
            block_id: "BLK_UL".into(),
            month: m,
            policy_id: pid.into(),
            product_family: ContractValueProductFamily::UniversalLife,
            is_exited: false,
            eom_inforce: 1.0,
            accounts: vec![AccountRollForwardObservation {
                balance_id: "av".into(),
                opening: open,
                allocated_premium: prem,
                interest_or_return: intr,
                charges: chg,
                withdrawals: wd,
                closing: close,
                inforce_weight: 1.0,
                inforce_weighted_closing: close,
                unit_basis: true,
                events: vec![
                    ContractValueEventStep {
                        seq: 1,
                        event_name: "p".into(),
                        delta: prem,
                        ..Default::default()
                    },
                    ContractValueEventStep {
                        seq: 2,
                        event_name: "c".into(),
                        delta: -chg,
                        ..Default::default()
                    },
                    ContractValueEventStep {
                        seq: 3,
                        event_name: "i".into(),
                        delta: intr,
                        ..Default::default()
                    },
                    ContractValueEventStep {
                        seq: 4,
                        event_name: "w".into(),
                        delta: -wd,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            loan: None,
            guarantees: Vec::new(),
            lapse_prevention: None,
            transfers: Vec::new(),
            expected_presence: None,
        }
    }

    #[test]
    fn account_100_plus_20_plus_3_minus_4_minus_9_equals_110_and_missing_charge_cannot_net() {
        let policy = NumericalPolicy::default_policy();
        let obs = vec![ul_obs("P1", 1, 100.0, 20.0, 3.0, 4.0, 9.0, 110.0)];
        let totals = vec![ReportedBlockValueTotals {
            block_id: "BLK_UL".into(),
            month: 1,
            reported_account_value: 110.0,
            ..Default::default()
        }];
        assert!(
            reconcile_contract_values(&obs, &totals, &policy)
                .unwrap()
                .all_passed()
        );

        let mut bad_p1 = ul_obs("P1", 1, 100.0, 20.0, 3.0, 4.0, 9.0, 114.0);
        bad_p1.accounts[0].events.retain(|e| e.seq != 2);
        let bad_p2 = ul_obs("P2", 1, 100.0, 20.0, 3.0, 4.0, 9.0, 106.0);
        let net_tot = vec![ReportedBlockValueTotals {
            block_id: "BLK_UL".into(),
            month: 1,
            reported_account_value: 220.0,
            ..Default::default()
        }];
        let fail_rep = reconcile_contract_values(&[bad_p1, bad_p2], &net_tot, &policy).unwrap();
        assert!(
            !fail_rep.av01_passed
                && fail_rep.exception_counts_by_kind
                    [&ContractValueExceptionKind::RollForwardMismatch]
                    == 3
        );
        assert_eq!(
            fail_rep.first_differing_event.as_ref().unwrap().policy_id,
            "P1"
        );
    }

    #[test]
    fn loan_limit_guarantee_reset_lapse_cap_transfer_and_post_exit_prohibition() {
        let policy = NumericalPolicy::default_policy();
        let m1 = PolicyMonthContractValueObservation {
            scenario_id: 0,
            block_id: "VA".into(),
            month: 1,
            policy_id: "VA_1".into(),
            product_family: ContractValueProductFamily::DeferredAnnuity,
            is_exited: false,
            eom_inforce: 0.9,
            expected_presence: None,
            accounts: vec![AccountRollForwardObservation {
                balance_id: "av".into(),
                opening: 1000.0,
                net_transfers: -2.0,
                interest_or_return: 50.0,
                charges: 8.0,
                withdrawals: 40.0,
                closing: 1000.0,
                inforce_weight: 0.9,
                inforce_weighted_closing: 900.0,
                unit_basis: true,
                ..Default::default()
            }],
            loan: Some(PolicyLoanObservation {
                opening_principal: 200.0,
                opening_capitalised_interest: 10.0,
                opening_accrued_interest: 5.0,
                advances: 20.0,
                interest_accrued: 3.0,
                interest_capitalised: 5.0,
                closing_balance: 238.0,
                loan_limit: Some(250.0),
                ..Default::default()
            }),
            guarantees: vec![GuaranteeBaseObservation {
                kind: GuaranteeBaseKind::Gwb,
                base_id: "glwb".into(),
                opening: 1000.0,
                rollup_or_credit: 50.0,
                reset_adjustment: 30.0,
                withdrawal_adjustment: 40.0,
                fee_or_amortization: 0.0,
                floor_cap_adjustment: -10.0,
                closing: 1030.0,
                is_noncash: true,
                floor_applied: false,
                cap_applied: true,
            }],
            lapse_prevention: Some(LapsePreventionObservation {
                raw_gap: 120.0,
                applied_top_up: 100.0,
                cap: Some(100.0),
                budget_shortfall: 20.0,
            }),
            transfers: vec![InterFundTransferObservation {
                transfer_id: "reb".into(),
                fee_deducted: 2.0,
                legs: vec![
                    TransferLeg {
                        account_id: "eq".into(),
                        signed_amount: -50.0,
                    },
                    TransferLeg {
                        account_id: "bd".into(),
                        signed_amount: 48.0,
                    },
                ],
            }],
        };
        let mut m2 = m1.clone();
        m2.month = 2;
        m2.is_exited = true;
        m2.eom_inforce = 0.0;
        m2.lapse_prevention = None;
        m2.transfers.clear();
        m2.accounts[0] = AccountRollForwardObservation {
            balance_id: "av".into(),
            opening: 1000.0,
            surrender_released: 1000.0,
            unit_basis: true,
            ..Default::default()
        };
        m2.loan = Some(PolicyLoanObservation {
            opening_principal: 238.0,
            settled_at_surrender: 238.0,
            loan_limit: Some(250.0),
            ..Default::default()
        });
        m2.guarantees[0] = GuaranteeBaseObservation {
            kind: GuaranteeBaseKind::Gwb,
            base_id: "glwb".into(),
            opening: 1030.0,
            rollup_or_credit: 0.0,
            reset_adjustment: 0.0,
            withdrawal_adjustment: 1030.0,
            fee_or_amortization: 0.0,
            floor_cap_adjustment: 0.0,
            closing: 0.0,
            is_noncash: true,
            floor_applied: false,
            cap_applied: false,
        };

        let totals = vec![
            ReportedBlockValueTotals {
                block_id: "VA".into(),
                month: 1,
                reported_account_value: 900.0,
                reported_policy_loans: 238.0,
                ..Default::default()
            },
            ReportedBlockValueTotals {
                block_id: "VA".into(),
                month: 2,
                ..Default::default()
            },
        ];
        assert!(
            reconcile_contract_values(&[m1.clone(), m2.clone()], &totals, &policy)
                .unwrap()
                .all_passed()
        );

        let mut m3 = m2.clone();
        m3.month = 3;
        m3.accounts[0].opening = 0.0;
        m3.accounts[0].surrender_released = 0.0;
        m3.accounts[0].allocated_premium = 25.0;
        m3.accounts[0].closing = 25.0;
        assert!(
            !reconcile_contract_values(&[m1.clone(), m2, m3], &totals, &policy)
                .unwrap()
                .av03_passed
        );

        let mut bad = m1;
        bad.loan.as_mut().unwrap().closing_balance = 260.0;
        bad.loan.as_mut().unwrap().advances = 42.0;
        bad.transfers[0].fee_deducted = 0.0;
        bad.accounts[0].inforce_weighted_closing = 899.0;
        let bad_rep = reconcile_contract_values(&[bad], &totals[..1], &policy).unwrap();
        assert!(!bad_rep.av01_passed && !bad_rep.av02_passed && !bad_rep.av03_passed);
        for k in [
            ContractValueExceptionKind::LoanLimitExceeded,
            ContractValueExceptionKind::TransferImbalance,
            ContractValueExceptionKind::UnitWeightedInconsistency,
            ContractValueExceptionKind::BlockRollupMismatch,
        ] {
            assert!(
                bad_rep.exception_counts_by_kind.contains_key(&k),
                "missing {k:?}"
            );
        }
    }

    #[test]
    fn fixed_applicability_continuity_gap_and_missing_evidence_blocks() {
        let policy = NumericalPolicy::default_policy();
        let fx = PolicyMonthContractValueObservation {
            scenario_id: 0,
            block_id: "FX".into(),
            month: 1,
            policy_id: "FX_1".into(),
            product_family: ContractValueProductFamily::Fixed,
            is_exited: false,
            eom_inforce: 1.0,
            accounts: Vec::new(),
            loan: None,
            guarantees: Vec::new(),
            lapse_prevention: None,
            transfers: Vec::new(),
            expected_presence: None,
        };
        let rep = reconcile_contract_values(
            &[
                fx,
                ul_obs("UL_1", 1, 100.0, 0.0, 0.0, 0.0, 0.0, 100.0),
                ul_obs("UL_1", 2, 105.0, 0.0, 0.0, 0.0, 0.0, 105.0),
            ],
            &[],
            &policy,
        )
        .unwrap();
        assert!(rep.applicable_policies_checked == 1 && !rep.av03_passed);
        assert!(
            rep.exception_counts_by_kind
                .contains_key(&ContractValueExceptionKind::ContinuityGap)
        );

        let cat = ControlCatalog::try_new("2026.12.8-test", contract_value_control_definitions())
            .unwrap();
        let inputs = cat
            .controls
            .iter()
            .map(|d| {
                (
                    d.control_id.clone(),
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                )
            })
            .collect();
        let blocked = cat.evaluate(&inputs, &EvidenceBag::new());
        assert_eq!(blocked.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &blocked, None),
            PublicationStatus::Blocked
        );
    }

    #[test]
    fn continuity_state_resets_per_policy_across_blocks_and_scenarios() {
        let policy = NumericalPolicy::default_policy();
        let make = |sid: usize, bid: &str, m: u32, open: f64, close: f64| {
            let mut o = ul_obs("SAME_PID", m, open, 0.0, 0.0, 0.0, 0.0, close);
            o.scenario_id = sid;
            o.block_id = bid.into();
            o.accounts[0].events.clear();
            o
        };
        let obs = [
            make(0, "BLK_A", 1, 100.0, 100.0),
            make(1, "BLK_B", 1, 500.0, 500.0),
            make(0, "BLK_B", 1, 200.0, 200.0),
            make(1, "BLK_A", 1, 300.0, 300.0),
            make(0, "BLK_A", 2, 100.0, 100.0),
            make(1, "BLK_B", 2, 500.0, 500.0),
            make(0, "BLK_B", 2, 200.0, 200.0),
            make(1, "BLK_A", 2, 300.0, 300.0),
        ];
        let rep = reconcile_contract_values(&obs, &[], &policy).unwrap();
        assert!(
            rep.all_passed(),
            "unexpected exceptions: {:?}",
            rep.exceptions
        );
        assert_eq!(rep.applicable_policies_checked, 4);
        assert!(
            !rep.exception_counts_by_kind
                .contains_key(&ContractValueExceptionKind::ContinuityGap)
        );
    }

    #[test]
    fn guarantee_and_account_continuity_tags_do_not_collide() {
        let policy = NumericalPolicy::default_policy();
        let make_obs = |m: u32, acct_val: f64, g_val: f64| {
            let mut o = ul_obs("POL_COLLIDE", m, acct_val, 0.0, 0.0, 0.0, 0.0, acct_val);
            o.accounts[0].balance_id = "shared_id".into();
            o.accounts[0].events.clear();
            o.guarantees = vec![GuaranteeBaseObservation {
                kind: GuaranteeBaseKind::Gmdb,
                base_id: "shared_id".into(),
                opening: g_val,
                rollup_or_credit: 0.0,
                reset_adjustment: 0.0,
                withdrawal_adjustment: 0.0,
                fee_or_amortization: 0.0,
                floor_cap_adjustment: 0.0,
                closing: g_val,
                is_noncash: true,
                floor_applied: false,
                cap_applied: false,
            }];
            o
        };
        let obs = [make_obs(1, 100.0, 900.0), make_obs(2, 100.0, 900.0)];
        let rep = reconcile_contract_values(&obs, &[], &policy).unwrap();
        assert!(
            rep.all_passed(),
            "unexpected exceptions: {:?}",
            rep.exceptions
        );
        assert_eq!(rep.applicable_policies_checked, 1);

        let obs_gap = [make_obs(1, 100.0, 900.0), make_obs(2, 100.0, 950.0)];
        let rep_gap = reconcile_contract_values(&obs_gap, &[], &policy).unwrap();
        assert_eq!(
            rep_gap
                .exception_counts_by_kind
                .get(&ContractValueExceptionKind::ContinuityGap)
                .copied(),
            Some(1),
            "{:?}",
            rep_gap.exceptions
        );
        assert_eq!(rep_gap.exceptions[0].balance_id, "guarantee:gmdb:shared_id");
    }

    fn run_inline(
        obs: &[PolicyMonthContractValueObservation],
        block_totals: &[ReportedBlockValueTotals],
        policy: &NumericalPolicy,
        chunk_size: usize,
    ) -> ContractValueVerificationReport {
        let rule = policy
            .metric(ACCOUNT_VALUE_METRIC_ID)
            .unwrap()
            .deterministic
            .as_ref()
            .unwrap();
        let mut by_bm: BTreeMap<(usize, String, u32), Vec<&PolicyMonthContractValueObservation>> =
            BTreeMap::new();
        for o in obs {
            by_bm
                .entry((o.scenario_id, o.block_id.clone(), o.month))
                .or_default()
                .push(o);
        }
        let mut bt_map: BTreeMap<(usize, String, u32), Vec<&ReportedBlockValueTotals>> =
            BTreeMap::new();
        for bt in block_totals {
            bt_map
                .entry((bt.scenario_id, bt.block_id.clone(), bt.month))
                .or_default()
                .push(bt);
        }
        let mut all_keys: std::collections::BTreeSet<(usize, String, u32)> =
            by_bm.keys().cloned().collect();
        all_keys.extend(bt_map.keys().cloned());

        let mut cursors: BTreeMap<(usize, String, String), ContractValueCursor> = BTreeMap::new();
        let mut by_block: BTreeMap<(usize, String), ContractValueInlineAccumulator> =
            BTreeMap::new();
        for (sid, bid, m) in all_keys {
            let mut merged_partial: Option<ContractValueChunkPartial> = None;
            if let Some(rows) = by_bm.get(&(sid, bid.clone(), m)) {
                for chunk in rows.chunks(chunk_size.max(1)) {
                    let mut part = ContractValueChunkPartial::new(sid, &bid, m);
                    for o in chunk {
                        let cur = cursors
                            .entry((sid, bid.clone(), o.policy_id.clone()))
                            .or_default();
                        part.push_observation(o, cur, rule).unwrap();
                    }
                    match &mut merged_partial {
                        Some(acc) => acc.merge(part),
                        None => merged_partial = Some(part),
                    }
                }
            }
            let acc = by_block.entry((sid, bid.clone())).or_default();
            if let Some(bts) = bt_map.get(&(sid, bid.clone(), m)) {
                let mut part_opt = merged_partial;
                for bt in bts {
                    acc.absorb_block_month(sid, &bid, m, part_opt.take(), Some(bt), policy)
                        .unwrap();
                }
            } else {
                acc.absorb_block_month(sid, &bid, m, merged_partial, None, policy)
                    .unwrap();
            }
        }
        let mut total = ContractValueInlineAccumulator::new();
        for (_, acc) in by_block {
            total.merge(acc);
        }
        total.finish(policy).unwrap()
    }

    #[test]
    fn inline_matches_batch_across_features_and_edge_cases() {
        let policy = NumericalPolicy::default_policy();
        let mut obs = Vec::new();
        // UL clean + continuity + exit
        obs.push(ul_obs("P_UL", 1, 100.0, 20.0, 3.0, 4.0, 9.0, 110.0));
        obs.push(ul_obs("P_UL", 2, 110.0, 0.0, 0.0, 0.0, 0.0, 110.0));
        // Loan + guarantee + lapse prevention + transfer (clean & failing)
        let mut rich = ul_obs("P_RICH", 1, 100.0, 0.0, 0.0, 0.0, 0.0, 100.0);
        rich.accounts[0].events.clear();
        rich.loan = Some(PolicyLoanObservation {
            opening_principal: 50.0,
            advances: 10.0,
            interest_accrued: 2.0,
            closing_balance: 62.0,
            loan_limit: Some(60.0),
            ..Default::default()
        });
        rich.guarantees = vec![GuaranteeBaseObservation {
            kind: GuaranteeBaseKind::Gmdb,
            base_id: "g1".into(),
            opening: 200.0,
            rollup_or_credit: 5.0,
            reset_adjustment: 0.0,
            withdrawal_adjustment: 0.0,
            fee_or_amortization: 1.0,
            floor_cap_adjustment: 0.0,
            closing: 205.0,
            is_noncash: true,
            floor_applied: false,
            cap_applied: false,
        }];
        rich.lapse_prevention = Some(LapsePreventionObservation {
            raw_gap: 10.0,
            applied_top_up: 7.0,
            cap: Some(8.0),
            budget_shortfall: 2.0,
        });
        rich.transfers = vec![InterFundTransferObservation {
            transfer_id: "t1".into(),
            legs: vec![
                TransferLeg {
                    account_id: "a".into(),
                    signed_amount: -5.0,
                },
                TransferLeg {
                    account_id: "b".into(),
                    signed_amount: 4.0,
                },
            ],
            fee_deducted: 0.0,
        }];
        obs.push(rich);
        // Continuity gap + post-exit recreation
        let mut ex = ul_obs("P_EX", 1, 100.0, 0.0, 0.0, 0.0, 100.0, 0.0);
        ex.accounts[0].events.clear();
        ex.is_exited = true;
        ex.eom_inforce = 0.0;
        obs.push(ex);
        let mut bad_ex = ul_obs("P_EX", 2, 5.0, 0.0, 0.0, 0.0, 0.0, 5.0);
        bad_ex.accounts[0].events.clear();
        bad_ex.is_exited = false;
        bad_ex.eom_inforce = 1.0;
        obs.push(bad_ex);
        // Non-applicable Fixed policy
        let mut fx = ul_obs("P_FX", 1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        fx.product_family = ContractValueProductFamily::Fixed;
        fx.accounts.clear();
        obs.push(fx);
        // Reported block total for a block with zero observations (checked vs 0, no synthetic scope)
        let bts = vec![
            ReportedBlockValueTotals {
                scenario_id: 0,
                block_id: "BLK_UL".into(),
                month: 1,
                reported_account_value: 210.0,
                reported_policy_loans: 62.0,
                reported_side_fund: 0.0,
            },
            ReportedBlockValueTotals {
                scenario_id: 0,
                block_id: "BLK_EMPTY".into(),
                month: 1,
                reported_account_value: 99.0,
                reported_policy_loans: 0.0,
                reported_side_fund: 0.0,
            },
        ];
        // Note: BLK_UL month 2 has missing reported total (no rollup exception).
        let batch = reconcile_contract_values(&obs, &bts, &policy).unwrap();
        let inline = run_inline(&obs, &bts, &policy, 2);
        assert!(!batch.cohort_bias.percentiles_omitted);
        assert!(inline.cohort_bias.percentiles_omitted);
        assert_eq!(
            inline.applicable_policies_checked,
            batch.applicable_policies_checked
        );
        assert_eq!(inline.policy_month_count, batch.policy_month_count);
        assert_eq!(inline.block_scopes, batch.block_scopes);
        assert!(
            inline
                .block_scopes
                .iter()
                .all(|s| s.block_id != "BLK_EMPTY"),
            "reported total without observations must not synthesize a block_scope"
        );
        assert_eq!(inline.total_exception_count, batch.total_exception_count);
        assert_eq!(inline.exceptions_truncated, batch.exceptions_truncated);
        assert_eq!(
            inline.exception_counts_by_kind,
            batch.exception_counts_by_kind
        );
        assert_eq!(inline.exceptions, batch.exceptions);
        assert_eq!(inline.first_differing_event, batch.first_differing_event);
        assert_eq!(
            (inline.av01_passed, inline.av02_passed, inline.av03_passed),
            (batch.av01_passed, batch.av02_passed, batch.av03_passed)
        );
    }

    #[test]
    fn inline_truncation_tie_breaking_and_reported_only_global_count() {
        let policy = NumericalPolicy::default_policy();
        let mut obs = Vec::new();
        for i in 0..600 {
            let mut o = ul_obs(&format!("P_{i:04}"), 1, 100.0, 0.0, 0.0, 0.0, 0.0, 105.0);
            o.accounts[0].events.clear();
            obs.push(o);
        }
        // Equal-key tie break on reason across chunks
        let mut tie_a = ul_obs("P_TIE", 1, 100.0, 0.0, 0.0, 0.0, 0.0, 111.0);
        tie_a.accounts[0].events.clear();
        let mut tie_b = ul_obs("P_TIE", 1, 100.0, 0.0, 0.0, 0.0, 0.0, 112.0);
        tie_b.accounts[0].events.clear();
        obs.push(tie_b);
        obs.push(tie_a);
        let inline_c1 = run_inline(&obs, &[], &policy, 1);
        let inline_c64 = run_inline(&obs, &[], &policy, 64);
        assert_eq!(inline_c1.total_exception_count, 603); // 600 + 2 RollForwardMismatch + 1 ContinuityGap on P_TIE
        assert!(inline_c1.exceptions_truncated);
        assert_eq!(
            inline_c1.exceptions.len(),
            MAX_STORED_CONTRACT_VALUE_EXCEPTIONS
        );
        assert_eq!(
            inline_c1.first_differing_event.as_ref(),
            inline_c1.exceptions.first()
        );
        assert_eq!(inline_c1.exceptions, inline_c64.exceptions);
        assert_eq!(
            inline_c1.total_exception_count,
            inline_c64.total_exception_count
        );
    }

    #[test]
    fn inline_adversarial_ieee754_cancellation_boundary_and_reported_total() {
        let mut policy = NumericalPolicy::default_policy();
        let eps = 2f64.powi(-55);
        policy
            .metrics
            .get_mut(ACCOUNT_VALUE_METRIC_ID)
            .unwrap()
            .materiality = Some(super::super::numerical::MaterialityRule {
            max_signed_aggregate_diff: Some(0.0),
            max_signed_aggregate_rel: None,
            max_mean_signed_bias: None,
            max_directional_fraction: None,
        });
        let mk = |pid: &str, m: u32, d: f64| {
            let mut o = ul_obs(pid, m, 0.0, 0.0, 0.0, 0.0, 0.0, d);
            o.accounts[0].events.clear();
            o
        };
        // With ExactF64Sum, (0.5 + 2^-55) - 0.5 == (0.5 - 0.5) + 2^-55 == 2^-55 > 0.0.
        let obs_a = vec![mk("P0", 1, 0.5), mk("P1", 1, eps), mk("P2", 1, -0.5)];
        let obs_b = vec![mk("P0", 1, 0.5), mk("P1", 1, -0.5), mk("P2", 1, eps)];
        let rep_a_1 = run_inline(&obs_a, &[], &policy, 64);
        let rep_a_2 = run_inline(&obs_a, &[], &policy, 64);
        let rep_b = run_inline(&obs_b, &[], &policy, 64);
        // Same chunking order is strictly deterministic.
        assert_eq!(rep_a_1, rep_a_2);
        // ExactF64Sum eliminates order-dependent cancellation across permutations.
        // obs_a and obs_b assign -0.5 and eps to different policy_ids (P2 vs P1), so
        // compare cohort_bias and block_scopes rather than policy-named exceptions.
        assert_eq!(rep_a_1.cohort_bias, rep_b.cohort_bias);
        assert_eq!(rep_a_1.block_scopes, rep_b.block_scopes);
        assert_eq!(rep_a_1.cohort_bias.signed_aggregate_diff, eps);
        assert!(rep_a_1.cohort_bias.materiality_breached);
        assert!(rep_b.cohort_bias.materiality_breached);

        // Reported-total check is independent of cohort materiality.
        let bt = [ReportedBlockValueTotals {
            scenario_id: 0,
            block_id: "BLK_UL".into(),
            month: 1,
            reported_account_value: 1.0,
            reported_policy_loans: 0.0,
            reported_side_fund: 0.0,
        }];
        let rep_rt = run_inline(&obs_a, &bt, &policy, 64);
        assert_eq!(
            rep_rt
                .exception_counts_by_kind
                .get(&ContractValueExceptionKind::BlockRollupMismatch)
                .copied(),
            Some(1)
        );

        // Chunk-boundary (chunk=2 and 65-policy block straddling 64) + multi-month cancellation.
        let rep_c2 = run_inline(&obs_a, &[], &policy, 2);
        assert_eq!(rep_c2.cohort_bias.signed_aggregate_diff, eps);
        assert_eq!(rep_c2, rep_a_1);
        let mut obs_65 = Vec::new();
        for i in 0..63 {
            obs_65.push(mk(&format!("P_{i:02}"), 1, 0.0));
        }
        obs_65.push(mk("P_63", 1, 0.5));
        obs_65.push(mk("P_64", 1, eps));
        obs_65.push(mk("P_63", 2, 0.5));
        obs_65.push(mk("P_64", 2, -0.5));
        let rep_65_a = run_inline(&obs_65, &[], &policy, 64);
        let rep_65_b = run_inline(&obs_65, &[], &policy, 64);
        assert_eq!(rep_65_a, rep_65_b);
        assert_eq!(rep_65_a.cohort_bias.sample_size, 67);
    }

    #[test]
    fn merge_scenario_reports_sorts_and_truncates_consistently() {
        let policy = NumericalPolicy::default_policy();
        let make_rep = |sid: usize, count: usize| {
            let mut obs = Vec::new();
            for i in 0..count {
                let mut o = ul_obs(&format!("P_{i:03}"), 1, 100.0, 0.0, 0.0, 0.0, 0.0, 105.0);
                o.scenario_id = sid;
                o.accounts[0].events.clear();
                obs.push(o);
            }
            reconcile_contract_values(&obs, &[], &policy).unwrap()
        };
        let r1 = make_rep(1, 200);
        let r0 = make_rep(0, 200);
        let merged = merge_scenario_contract_value_reports(&[&r1, &r0], &policy).unwrap();
        assert_eq!(merged.total_exception_count, 400);
        assert!(merged.exceptions_truncated);
        assert_eq!(
            merged.exceptions.len(),
            MAX_STORED_CONTRACT_VALUE_EXCEPTIONS
        );
        assert_eq!(
            merged.first_differing_event.as_ref(),
            merged.exceptions.first()
        );
        assert_eq!(merged.exceptions[0].scenario_id, 0);
    }

    #[test]
    fn inline_worst_record_id_matches_batch_across_shuffles_chunks_months_and_merges() {
        let policy = NumericalPolicy::default_policy();
        let rule = policy
            .metric(ACCOUNT_VALUE_METRIC_ID)
            .unwrap()
            .deterministic
            .as_ref()
            .unwrap();

        // Multi-account observation where the first account ("fixed_bucket") sorts AFTER
        // the second ("account_value") to verify canonical balance_id tie-breaking regardless
        // of account slice order.
        let mk_multi = |bid: &str, pid: &str, m: u32, closing_err: f64| {
            let mut o = ul_obs(pid, m, 100.0, 0.0, 0.0, 0.0, 0.0, 100.0 + closing_err);
            o.block_id = bid.into();
            o.accounts[0].balance_id = "fixed_bucket".into();
            o.accounts[0].events.clear();
            let mut second = o.accounts[0].clone();
            second.balance_id = "account_value".into();
            o.accounts.push(second);
            o
        };

        let mut obs = Vec::new();
        for bid in ["B0", "B1"] {
            for &m in &[2u32, 10u32] {
                for pid in ["P00", "P01", "P02", "P03"] {
                    obs.push(mk_multi(bid, pid, m, 0.0));
                }
            }
        }
        let batch = reconcile_contract_values(&obs, &[], &policy).unwrap();
        assert_eq!(
            batch.cohort_bias.worst_record_id.as_deref(),
            Some("s0/B0/m2/P00/account_value")
        );

        let run_inline_order =
            |blocks: &[&str], months: &[u32], pids: &[&str], chunk_size: usize, rev_merge: bool| {
                let mut block_accs = Vec::new();
                for &bid in blocks {
                    let mut acc = ContractValueInlineAccumulator::new();
                    let mut cursors: BTreeMap<&str, ContractValueCursor> = BTreeMap::new();
                    for &m in months {
                        let mut parts: Vec<ContractValueChunkPartial> = pids
                            .chunks(chunk_size)
                            .map(|ch| {
                                let mut p = ContractValueChunkPartial::new(0, bid, m);
                                for &pid in ch {
                                    let o = mk_multi(bid, pid, m, 0.0);
                                    let cur = cursors.entry(pid).or_default();
                                    p.push_observation(&o, cur, rule).unwrap();
                                }
                                p
                            })
                            .collect();
                        if rev_merge {
                            parts.reverse();
                        }
                        let mut merged_part = parts.remove(0);
                        for p in parts {
                            merged_part.merge(p);
                        }
                        acc.absorb_block_month(0, bid, m, Some(merged_part), None, &policy)
                            .unwrap();
                    }
                    block_accs.push(acc);
                }
                if rev_merge {
                    block_accs.reverse();
                }
                let mut total = ContractValueInlineAccumulator::new();
                for a in block_accs {
                    total.merge(a);
                }
                total.finish(&policy).unwrap()
            };

        let inl_canon = run_inline_order(
            &["B0", "B1"],
            &[2, 10],
            &["P00", "P01", "P02", "P03"],
            4,
            false,
        );
        let inl_shuf = run_inline_order(
            &["B1", "B0"],
            &[2, 10],
            &["P03", "P01", "P02", "P00"],
            1,
            true,
        );
        let inl_mid = run_inline_order(
            &["B1", "B0"],
            &[2, 10],
            &["P02", "P00", "P03", "P01"],
            2,
            true,
        );
        assert_eq!(
            serde_json::to_vec(&inl_canon).unwrap(),
            serde_json::to_vec(&inl_shuf).unwrap()
        );
        assert_eq!(
            serde_json::to_vec(&inl_canon).unwrap(),
            serde_json::to_vec(&inl_mid).unwrap()
        );
        assert_eq!(
            inl_canon.cohort_bias.worst_record_id,
            batch.cohort_bias.worst_record_id
        );

        // Nonzero tie across months & policies: P01 at m10 ties P02 at m2 -> P01:m10 wins (policy before month).
        let tie_obs = vec![
            mk_multi("B0", "P02", 2, 1.0),
            mk_multi("B0", "P01", 10, 1.0),
            mk_multi("B0", "P00", 2, 0.0),
        ];
        let tie_batch = reconcile_contract_values(&tie_obs, &[], &policy).unwrap();
        assert_eq!(
            tie_batch.cohort_bias.worst_record_id.as_deref(),
            Some("s0/B0/m10/P01/account_value")
        );
        let tie_inl = run_inline(&tie_obs, &[], &policy, 1);
        assert_eq!(
            tie_inl.cohort_bias.worst_record_id,
            tie_batch.cohort_bias.worst_record_id
        );

        // [F1] Intra-policy-month account permutation yields identical worst_record_id and JSON.
        let mut rev_acct = mk_multi("B0", "P00", 2, 0.0);
        rev_acct.accounts.reverse();
        let fwd_acct = mk_multi("B0", "P00", 2, 0.0);
        let b_f = reconcile_contract_values(std::slice::from_ref(&fwd_acct), &[], &policy).unwrap();
        let b_r = reconcile_contract_values(std::slice::from_ref(&rev_acct), &[], &policy).unwrap();
        assert_eq!(
            b_f.cohort_bias.worst_record_id.as_deref(),
            Some("s0/B0/m2/P00/account_value")
        );
        assert_eq!(
            serde_json::to_vec(&b_f).unwrap(),
            serde_json::to_vec(&b_r).unwrap()
        );
        let i_f = run_inline(&[fwd_acct], &[], &policy, 1);
        let i_r = run_inline(&[rev_acct], &[], &policy, 1);
        assert_eq!(
            i_f.cohort_bias.worst_record_id,
            b_f.cohort_bias.worst_record_id
        );
        assert_eq!(
            serde_json::to_vec(&i_f).unwrap(),
            serde_json::to_vec(&i_r).unwrap()
        );

        // [F2] Inline fractional account sums are order-invariant across policy/account permutations.
        let mk_av = |pid: &str, v: f64| {
            let mut o = mk_multi("B0", pid, 1, 0.0);
            o.accounts.truncate(1);
            o.accounts[0].opening = v;
            o.accounts[0].closing = v;
            o.accounts[0].inforce_weighted_closing = v;
            o
        };
        let frac = [
            mk_av("P0", 1.0),
            mk_av("P1", 0.1),
            mk_av("P2", 0.1),
            mk_av("P3", 0.1),
        ];
        let frac_rev: Vec<_> = frac.iter().rev().cloned().collect();
        let fi = run_inline(&frac, &[], &policy, 4);
        let fr = run_inline(&frac_rev, &[], &policy, 1);
        assert_eq!(fi.block_scopes[0].closing_account_value_sum, 1.3);
        assert_eq!(
            serde_json::to_vec(&fi).unwrap(),
            serde_json::to_vec(&fr).unwrap()
        );

        // Round 2 [F1]: fractional accounts within a SINGLE policy-month are canonicalized
        // in both batch and inline reports (no rounded per-observation subtotal leak).
        let mut single_fwd = mk_av("P0", 1.0);
        single_fwd.accounts[0].balance_id = "a0".into();
        for (idx, val) in [(1, 0.1), (2, 0.1), (3, 0.1)] {
            let mut a = single_fwd.accounts[0].clone();
            a.balance_id = format!("a{idx}");
            a.opening = val;
            a.closing = val;
            a.inforce_weighted_closing = val;
            single_fwd.accounts.push(a);
        }
        let mut single_rev = single_fwd.clone();
        single_rev.accounts.reverse();
        let sb_f =
            reconcile_contract_values(std::slice::from_ref(&single_fwd), &[], &policy).unwrap();
        let sb_r =
            reconcile_contract_values(std::slice::from_ref(&single_rev), &[], &policy).unwrap();
        let si_f = run_inline(&[single_fwd], &[], &policy, 4);
        let si_r = run_inline(&[single_rev], &[], &policy, 4);
        assert_eq!(sb_f.total_exception_count, 0);
        assert_eq!(sb_r.total_exception_count, 0);
        assert_eq!(si_f.total_exception_count, 0);
        assert_eq!(si_r.total_exception_count, 0);
        assert_eq!(
            serde_json::to_vec(&sb_f).unwrap(),
            serde_json::to_vec(&sb_r).unwrap()
        );
        assert_eq!(
            serde_json::to_vec(&si_f).unwrap(),
            serde_json::to_vec(&si_r).unwrap()
        );
        assert_eq!(
            sb_f.block_scopes[0].closing_account_value_sum,
            si_f.block_scopes[0].closing_account_value_sum
        );
    }

    #[test]
    fn cv_exception_sort_key_breaks_ties_on_reason() {
        let mk = |reason: &str| ContractValueException {
            scenario_id: 0,
            block_id: "B0".into(),
            month: 1,
            policy_id: "P0".into(),
            balance_id: "av".into(),
            event_seq: None,
            kind: ContractValueExceptionKind::RollForwardMismatch,
            expected: Some(1.0),
            actual: Some(2.0),
            abs_diff: Some(1.0),
            reason: reason.into(),
        };
        let mut excs = [mk("zeta"), mk("alpha")];
        excs.sort_by(|a, b| cv_exception_sort_key(a).cmp(&cv_exception_sort_key(b)));
        assert_eq!(excs[0].reason, "alpha");
        assert_eq!(excs[1].reason, "zeta");
    }

    #[test]
    fn contract_value_sequencing_batch_inline_parity_and_edge_cases() {
        use ContractValueExceptionKind as K;
        let policy = NumericalPolicy::default_policy();
        let rule = policy
            .metric(ACCOUNT_VALUE_METRIC_ID)
            .unwrap()
            .deterministic
            .as_ref()
            .unwrap();
        let cnt = |r: &ContractValueVerificationReport, k: K| {
            r.exception_counts_by_kind.get(&k).copied().unwrap_or(0)
        };
        let mk_obs = |m: u32, open: f64, close: f64, exited: bool, eom_inf: f64| {
            PolicyMonthContractValueObservation {
                scenario_id: 0,
                block_id: "B0".into(),
                month: m,
                policy_id: "P1".into(),
                product_family: ContractValueProductFamily::UniversalLife,
                eom_inforce: eom_inf,
                is_exited: exited,
                accounts: vec![AccountRollForwardObservation {
                    balance_id: "av".into(),
                    balance_kind: BalanceKind::AccountValue,
                    opening: open,
                    allocated_premium: close - open,
                    closing: close,
                    inforce_weight: eom_inf,
                    inforce_weighted_closing: close * eom_inf,
                    unit_basis: true,
                    ..Default::default()
                }],
                loan: None,
                guarantees: Vec::new(),
                lapse_prevention: None,
                transfers: Vec::new(),
                expected_presence: None,
            }
        };
        let mk_tot = |m: u32, av: f64| ReportedBlockValueTotals {
            scenario_id: 0,
            block_id: "B0".into(),
            month: m,
            reported_account_value: av,
            ..Default::default()
        };
        let run_inline = |obs: &[PolicyMonthContractValueObservation],
                          tots: &[ReportedBlockValueTotals],
                          chunk: usize| {
            let mut by_month: BTreeMap<u32, Vec<&PolicyMonthContractValueObservation>> =
                BTreeMap::new();
            let mut tot_by_month: BTreeMap<u32, &ReportedBlockValueTotals> = BTreeMap::new();
            for o in obs {
                by_month.entry(o.month).or_default().push(o);
            }
            for t in tots {
                tot_by_month.insert(t.month, t);
            }
            let mut cursors: BTreeMap<&str, ContractValueCursor> = BTreeMap::new();
            let mut acc = ContractValueInlineAccumulator::new();
            for (&m, rows) in &by_month {
                let mut parts = Vec::new();
                for ch in rows.chunks(chunk) {
                    let mut p = ContractValueChunkPartial::new(0, "B0", m);
                    for o in ch {
                        let cur = cursors.entry(o.policy_id.as_str()).or_default();
                        p.push_observation(o, cur, rule).unwrap();
                    }
                    parts.push(p);
                }
                let mut merged = parts.remove(0);
                for p in parts {
                    merged.merge(p);
                }
                acc.absorb_block_month(
                    0,
                    "B0",
                    m,
                    Some(merged),
                    tot_by_month.get(&m).copied(),
                    &policy,
                )
                .unwrap();
            }
            acc.finish(&policy).unwrap()
        };
        let assert_parity = |label: &str,
                             obs: &[PolicyMonthContractValueObservation],
                             tots: &[ReportedBlockValueTotals]| {
            let bat = reconcile_contract_values(obs, tots, &policy).unwrap();
            for chunk in [1, 2, 64] {
                let inl = run_inline(obs, tots, chunk);
                assert_eq!(
                    (
                        inl.av01_passed,
                        inl.av02_passed,
                        inl.av03_passed,
                        inl.total_exception_count,
                        inl.block_scopes[0].abs_residual_sum
                    ),
                    (
                        bat.av01_passed,
                        bat.av02_passed,
                        bat.av03_passed,
                        bat.total_exception_count,
                        bat.block_scopes[0].abs_residual_sum
                    ),
                    "{label} chunk={chunk} summary"
                );
                assert_eq!(
                    (
                        &inl.exception_counts_by_kind,
                        &inl.exceptions,
                        &inl.first_differing_event
                    ),
                    (
                        &bat.exception_counts_by_kind,
                        &bat.exceptions,
                        &bat.first_differing_event
                    ),
                    "{label} chunk={chunk} detail"
                );
            }
            bat
        };

        let chk = |label: &str,
                   obs: &[PolicyMonthContractValueObservation],
                   tots: &[ReportedBlockValueTotals],
                   counts: &[(K, usize)]| {
            let r = assert_parity(label, obs, tots);
            for &(k, n) in counts {
                assert_eq!(cnt(&r, k), n, "{label} {k:?}");
            }
            r
        };
        let mk_bad = |m: u32, open: f64, close: f64, exited: bool, eom_inf: f64| {
            let mut o = mk_obs(m, open, close, exited, eom_inf);
            o.accounts[0].events.push(ContractValueEventStep {
                seq: 1,
                event_name: "bad".into(),
                delta: f64::INFINITY,
                is_noncash: false,
            });
            o
        };
        let o = |m, a, b| mk_obs(m, a, b, false, 1.0);
        let t = mk_tot;

        // 1. Duplicate with matching inflated total -> only DuplicatePolicyMonth, zero residual.
        let r_dup = chk(
            "dup_inflated",
            &[o(1, 100.0, 120.0), o(1, 100.0, 120.0)],
            &[t(1, 240.0)],
            &[(K::DuplicatePolicyMonth, 1), (K::ContinuityGap, 0)],
        );
        assert_eq!(r_dup.total_exception_count, 1);
        assert_eq!(r_dup.block_scopes[0].abs_residual_sum, 0.0);
        assert!(r_dup.av01_passed && r_dup.av02_passed && !r_dup.av03_passed);

        // 2. Triplicate -> 2 DuplicatePolicyMonth exceptions.
        chk(
            "triplicate",
            &[o(1, 100.0, 120.0), o(1, 100.0, 120.0), o(1, 100.0, 120.0)],
            &[t(1, 360.0)],
            &[(K::DuplicatePolicyMonth, 2)],
        );

        // 3. Interior gap with matching balance -> exactly 1 MissingInteriorMonth.
        let r_gap = chk(
            "interior_gap_clean",
            &[o(1, 100.0, 100.0), o(3, 100.0, 100.0)],
            &[t(1, 100.0), t(3, 100.0)],
            &[(K::MissingInteriorMonth, 1)],
        );
        assert_eq!(r_gap.total_exception_count, 1);

        // 4. Interior gap with mismatched balance -> BOTH MissingInteriorMonth and ContinuityGap.
        chk(
            "interior_gap_mismatch",
            &[o(1, 100.0, 120.0), o(3, 130.0, 130.0)],
            &[t(1, 120.0), t(3, 130.0)],
            &[(K::MissingInteriorMonth, 1), (K::ContinuityGap, 1)],
        );

        // 5. Conflicting duplicate (closing and exit flag): first valid row wins for m+1.
        chk(
            "conflicting_dup",
            &[
                o(1, 100.0, 120.0),
                mk_obs(1, 100.0, 90.0, true, 0.0),
                o(2, 120.0, 125.0),
            ],
            &[t(1, 120.0), t(2, 125.0)],
            &[
                (K::DuplicatePolicyMonth, 1),
                (K::ContinuityGap, 0),
                (K::PostExitBalanceRecreation, 0),
            ],
        );

        // 6. Invalid middle row (m1 valid, m2 NaN, m3 valid): NO false MissingInteriorMonth.
        let mut nan_m2 = o(2, f64::NAN, 120.0);
        nan_m2.accounts[0].allocated_premium = 0.0;
        chk(
            "invalid_middle",
            &[o(1, 100.0, 120.0), nan_m2, o(3, 120.0, 125.0)],
            &[t(1, 120.0), t(2, 120.0), t(3, 125.0)],
            &[(K::MissingInteriorMonth, 0), (K::NonFiniteValue, 1)],
        );

        // 7. Invalid-first + valid-duplicate establishes missing slot & catches m2 mismatch.
        let mut nan_m1 = o(1, f64::NAN, 100.0);
        nan_m1.accounts[0].allocated_premium = 0.0;
        chk(
            "invalid_first_valid_dup",
            &[nan_m1, o(1, 100.0, 120.0), o(2, 130.0, 130.0)],
            &[t(1, 220.0), t(2, 130.0)],
            &[
                (K::NonFiniteValue, 1),
                (K::DuplicatePolicyMonth, 1),
                (K::ContinuityGap, 1),
            ],
        );

        // 8. Exit-month duplicate: clean duplicate emits only DuplicatePolicyMonth; reactivating adds PostExitBalanceRecreation.
        let r_ex_clean = chk(
            "exit_dup_clean",
            &[
                mk_obs(1, 0.0, 0.0, true, 0.0),
                mk_obs(1, 0.0, 0.0, true, 0.0),
            ],
            &[t(1, 0.0)],
            &[(K::DuplicatePolicyMonth, 1)],
        );
        assert_eq!(r_ex_clean.total_exception_count, 1);
        chk(
            "exit_dup_reactivate",
            &[mk_obs(1, 0.0, 0.0, true, 0.0), o(1, 100.0, 100.0)],
            &[t(1, 100.0)],
            &[
                (K::DuplicatePolicyMonth, 1),
                (K::PostExitBalanceRecreation, 2),
            ],
        );

        // 9. Decreasing inline month returns Err without rewinding or emitting DuplicatePolicyMonth.
        let mut p_dec = ContractValueChunkPartial::new(0, "B0", 3);
        let mut cur = ContractValueCursor::default();
        p_dec
            .push_observation(&o(3, 100.0, 100.0), &mut cur, rule)
            .unwrap();
        let mut p_prev = ContractValueChunkPartial::new(0, "B0", 2);
        let err = p_prev
            .push_observation(&o(2, 100.0, 100.0), &mut cur, rule)
            .unwrap_err();
        assert!(err.contains("non-monotonic"), "unexpected err: {err}");
        assert_eq!(
            (p_prev.exceptions.total_count, cur.last_month()),
            (0, Some(3))
        );

        // 10. [PR #820 F1] Non-finite event delta (+Inf) must NOT establish continuity state.
        let f1_c = [(K::NonFiniteValue, 1), (K::DuplicatePolicyMonth, 1)];
        chk(
            "f1_inf_event_m2_100",
            &[
                mk_bad(1, 100.0, 100.0, false, 1.0),
                o(1, 100.0, 120.0),
                o(2, 100.0, 100.0),
            ],
            &[t(1, 220.0), t(2, 100.0)],
            &[f1_c[0], f1_c[1], (K::ContinuityGap, 1)],
        );
        chk(
            "f1_inf_event_m2_120",
            &[
                mk_bad(1, 100.0, 100.0, false, 1.0),
                o(1, 100.0, 120.0),
                o(2, 120.0, 120.0),
            ],
            &[t(1, 220.0), t(2, 120.0)],
            &[f1_c[0], f1_c[1], (K::ContinuityGap, 0)],
        );

        // 11. Non-finite eom_inforce on row 1 also prevents establishing month-1 continuity state.
        let nan_inf = mk_obs(1, 100.0, 100.0, false, f64::NAN);
        chk(
            "f1_nan_inforce_m2_100",
            &[nan_inf.clone(), o(1, 100.0, 120.0), o(2, 100.0, 100.0)],
            &[t(1, 220.0), t(2, 100.0)],
            &[(K::ContinuityGap, 1)],
        );
        chk(
            "f1_nan_inforce_m2_120",
            &[nan_inf, o(1, 100.0, 120.0), o(2, 120.0, 120.0)],
            &[t(1, 220.0), t(2, 120.0)],
            &[(K::ContinuityGap, 0)],
        );

        // 12. [PR #820 Stage 5] Unrelated non-finite transfer fee in m2 must NOT block valid
        // balance/exit updates; invalid balance in m2 must NOT compare m3 against stale m1 closing.
        let bad_tr = InterFundTransferObservation {
            transfer_id: "t_nan".into(),
            legs: vec![TransferLeg {
                account_id: "av".into(),
                signed_amount: 0.0,
            }],
            fee_deducted: f64::NAN,
        };
        let mut m2_nan_tr = o(2, 120.0, 150.0);
        m2_nan_tr.transfers.push(bad_tr.clone());
        let r_a = chk(
            "stage5_case_a_real_break",
            &[o(1, 100.0, 120.0), m2_nan_tr.clone(), o(3, 120.0, 120.0)],
            &[t(1, 120.0), t(2, 150.0), t(3, 120.0)],
            &[(K::NonFiniteValue, 1), (K::ContinuityGap, 1)],
        );
        assert!(!r_a.av03_passed);
        let r_b = chk(
            "stage5_case_b_no_false_break",
            &[o(1, 100.0, 120.0), m2_nan_tr, o(3, 150.0, 150.0)],
            &[t(1, 120.0), t(2, 150.0), t(3, 150.0)],
            &[(K::NonFiniteValue, 1), (K::ContinuityGap, 0)],
        );
        assert!(r_b.av03_passed);
        let mut m2_exit_nan_tr = mk_obs(2, 100.0, 0.0, true, 0.0);
        m2_exit_nan_tr.transfers.push(bad_tr);
        let r_c = chk(
            "stage5_case_c_reactivation",
            &[o(1, 100.0, 100.0), m2_exit_nan_tr, o(3, 100.0, 100.0)],
            &[t(1, 100.0), t(2, 0.0), t(3, 100.0)],
            &[
                (K::NonFiniteValue, 1),
                (K::ContinuityGap, 1),
                (K::PostExitBalanceRecreation, 2),
            ],
        );
        assert!(!r_c.av03_passed);
        // Case D: invalid intervening month on the account's own event suppresses stale m1->m3.
        chk(
            "stage5_case_d_invalid_own_event_middle",
            &[
                o(1, 100.0, 120.0),
                mk_bad(2, 120.0, 150.0, false, 1.0),
                o(3, 150.0, 150.0),
            ],
            &[t(1, 120.0), t(2, 150.0), t(3, 150.0)],
            &[
                (K::NonFiniteValue, 1),
                (K::MissingInteriorMonth, 0),
                (K::ContinuityGap, 0),
            ],
        );
        // Case E: [PR #820 F2] invalid m2 + invalid-first m3 + valid dup m3 suppresses stale m1->m3 and sets m3 for m4.
        let mut f2 = vec![
            o(1, 100.0, 120.0),
            mk_bad(2, 120.0, 150.0, false, 1.0),
            mk_bad(3, 150.0, 150.0, false, 1.0),
            o(3, 150.0, 150.0),
        ];
        chk(
            "f2_invalid_intervening_then_invalid_first_valid_dup",
            &f2,
            &[t(1, 120.0), t(2, 150.0), t(3, 300.0)],
            &[
                (K::NonFiniteValue, 2),
                (K::DuplicatePolicyMonth, 1),
                (K::ContinuityGap, 0),
                (K::MissingInteriorMonth, 0),
            ],
        );
        f2.push(o(4, 160.0, 160.0));
        chk(
            "f2_fresh_m3_catches_m4_break",
            &f2,
            &[t(1, 120.0), t(2, 150.0), t(3, 300.0), t(4, 160.0)],
            &[(K::ContinuityGap, 1)],
        );
        // Case F (siblings): true interior gap with invalid-first m3; invalid dup after valid m1.
        chk(
            "f2_sibling_true_gap_invalid_first_m3",
            &[
                o(1, 100.0, 120.0),
                mk_bad(3, 150.0, 150.0, false, 1.0),
                o(3, 150.0, 150.0),
            ],
            &[t(1, 120.0), t(3, 300.0)],
            &[
                (K::MissingInteriorMonth, 1),
                (K::DuplicatePolicyMonth, 1),
                (K::NonFiniteValue, 1),
                (K::ContinuityGap, 2),
            ],
        );
        chk(
            "f2_sibling_invalid_dup_after_valid_m1",
            &[
                o(1, 100.0, 120.0),
                mk_bad(1, 100.0, 120.0, false, 1.0),
                o(2, 130.0, 130.0),
            ],
            &[t(1, 240.0), t(2, 130.0)],
            &[
                (K::NonFiniteValue, 1),
                (K::DuplicatePolicyMonth, 1),
                (K::ContinuityGap, 1),
            ],
        );
        // Case G: [PR #820 Stage 5] invalid event in exit month must NOT hide later balance recreation.
        let r_g = chk(
            "stage5_exit_invalid_event_recreation",
            &[
                o(1, 100.0, 100.0),
                mk_bad(2, 100.0, 0.0, true, 0.0),
                mk_obs(3, 0.0, 100.0, true, 0.0),
            ],
            &[t(1, 100.0), t(2, 0.0), t(3, 0.0)],
            &[
                (K::NonFiniteValue, 1),
                (K::PostExitBalanceRecreation, 1),
                (K::ContinuityGap, 0),
            ],
        );
        assert!(!r_g.av03_passed);
        // Case H: [PR #820 Stage 5] explicit is_exited=true with non-finite eom_inforce still records exit.
        let r_h = chk(
            "stage5_explicit_exit_nan_inforce",
            &[
                o(1, 100.0, 100.0),
                mk_obs(2, 100.0, 0.0, true, f64::NAN),
                o(3, 100.0, 100.0),
            ],
            &[t(1, 100.0), t(2, 0.0), t(3, 100.0)],
            &[
                (K::NonFiniteValue, 2),
                (K::PostExitBalanceRecreation, 2),
                (K::ContinuityGap, 0),
            ],
        );
        assert!(!r_h.av03_passed);
    }

    #[test]
    fn omitted_individual_balance_forward_backward_and_interactions() {
        use ContractValueExceptionKind as K;
        type Opt = Option<(f64, f64)>;
        type Row = (u32, bool, f64, Opt, Opt, Opt);
        let policy = NumericalPolicy::default_policy();
        let rule = policy
            .metric(ACCOUNT_VALUE_METRIC_ID)
            .unwrap()
            .deterministic
            .as_ref()
            .unwrap();
        macro_rules! mk {
            ($r:expr) => {{
                let &(m, ex, inf, av, ln, gm) = $r;
                PolicyMonthContractValueObservation {
                    scenario_id: 0,
                    block_id: "B0".into(),
                    month: m,
                    policy_id: "P1".into(),
                    product_family: ContractValueProductFamily::DeferredAnnuity,
                    is_exited: ex,
                    eom_inforce: inf,
                    accounts: av
                        .map(|(o, c)| AccountRollForwardObservation {
                            balance_id: "av".into(),
                            balance_kind: BalanceKind::AccountValue,
                            opening: o,
                            allocated_premium: c - o,
                            closing: c,
                            inforce_weight: 1.0,
                            inforce_weighted_closing: c,
                            ..Default::default()
                        })
                        .into_iter()
                        .collect(),
                    loan: ln.map(|(o, c)| PolicyLoanObservation {
                        opening_principal: o,
                        advances: (c - o).max(0.0),
                        repayments: (o - c).max(0.0),
                        closing_balance: c,
                        ..Default::default()
                    }),
                    guarantees: gm
                        .map(|(o, c)| GuaranteeBaseObservation {
                            kind: GuaranteeBaseKind::Gmdb,
                            base_id: "gmdb".into(),
                            opening: o,
                            rollup_or_credit: (c - o).max(0.0),
                            reset_adjustment: 0.0,
                            withdrawal_adjustment: (o - c).max(0.0),
                            fee_or_amortization: 0.0,
                            floor_cap_adjustment: 0.0,
                            closing: c,
                            is_noncash: true,
                            floor_applied: false,
                            cap_applied: false,
                        })
                        .into_iter()
                        .collect(),
                    lapse_prevention: None,
                    transfers: Vec::new(),
                    expected_presence: None,
                }
            }};
        }
        macro_rules! mk_t {
            ($m:expr, $a:expr, $l:expr) => {
                ReportedBlockValueTotals {
                    block_id: "B0".into(),
                    month: $m,
                    reported_account_value: $a,
                    reported_policy_loans: $l,
                    ..Default::default()
                }
            };
        }
        let chk = |lbl: &str, raw: &[Row], ts: &[(u32, f64, f64)], want: &[(K, usize)]| {
            let rows: Vec<_> = raw.iter().map(|r| mk!(r)).collect();
            let tots: Vec<_> = ts.iter().map(|&(m, av, ln)| mk_t!(m, av, ln)).collect();
            let bat = reconcile_contract_values(&rows, &tots, &policy).unwrap();
            for c in [1, 2, 64] {
                let mut by_m: BTreeMap<u32, Vec<_>> = BTreeMap::new();
                for r in &rows {
                    by_m.entry(r.month).or_default().push(r);
                }
                let tot_m: BTreeMap<_, _> = tots.iter().map(|x| (x.month, x)).collect();
                let (mut cur, mut acc) = (
                    BTreeMap::<&str, ContractValueCursor>::new(),
                    ContractValueInlineAccumulator::new(),
                );
                for (&m, rs) in &by_m {
                    let mut parts: Vec<_> = rs
                        .chunks(c)
                        .map(|ch| {
                            let mut p = ContractValueChunkPartial::new(0, "B0", m);
                            for o in ch {
                                p.push_observation(o, cur.entry(&o.policy_id).or_default(), rule)
                                    .unwrap();
                            }
                            p
                        })
                        .collect();
                    let mut mg = parts.remove(0);
                    for p in parts {
                        mg.merge(p);
                    }
                    acc.absorb_block_month(0, "B0", m, Some(mg), tot_m.get(&m).copied(), &policy)
                        .unwrap();
                }
                let inl = acc.finish(&policy).unwrap();
                assert_eq!(
                    (
                        inl.av01_passed,
                        inl.av02_passed,
                        inl.av03_passed,
                        inl.total_exception_count
                    ),
                    (
                        bat.av01_passed,
                        bat.av02_passed,
                        bat.av03_passed,
                        bat.total_exception_count
                    ),
                    "{lbl} c={c}"
                );
                assert_eq!(
                    (
                        &inl.exception_counts_by_kind,
                        &inl.exceptions,
                        &inl.first_differing_event
                    ),
                    (
                        &bat.exception_counts_by_kind,
                        &bat.exceptions,
                        &bat.first_differing_event
                    ),
                    "{lbl} c={c}"
                );
            }
            for &(k, n) in want {
                assert_eq!(
                    bat.exception_counts_by_kind.get(&k).copied().unwrap_or(0),
                    n,
                    "{lbl} {k:?}: {:?}",
                    bat.exceptions
                );
            }
            bat
        };
        let assert_om = |rp: &ContractValueVerificationReport, m, bal, exp| {
            let e = rp
                .exceptions
                .iter()
                .find(|e| e.kind == K::OmittedBalance)
                .unwrap();
            assert_eq!(
                (
                    e.month,
                    e.balance_id.as_str(),
                    e.expected,
                    e.actual,
                    e.abs_diff
                ),
                (m, bal, Some(exp), None, None)
            );
            assert_eq!(rp.block_scopes[0].abs_residual_sum, 0.0);
            assert!(rp.av01_passed && rp.av02_passed && !rp.av03_passed);
        };
        let (a, tol0) = (Some((100.0, 100.0)), rule.effective_tolerance(0.0));
        macro_rules! c {
            ($lbl:expr; [$($r:expr),+ $(,)?]; [$($t:expr),+ $(,)?]; [$($k:expr => $n:expr),* $(,)?]) => {
                chk($lbl, &[$($r),+], &[$($t),+], &[$(($k, $n)),*])
            };
        }
        assert_om(
            &c!("omit_g"; [(1,false,1.0,a,None,Some((500.0,500.0))), (2,false,1.0,a,None,None)]; [(1,100.0,0.0), (2,100.0,0.0)]; [K::OmittedBalance => 1]),
            2,
            "guarantee:gmdb:gmdb",
            500.0,
        );
        assert_om(
            &c!("omit_l"; [(1,false,1.0,a,Some((50.0,50.0)),None), (2,false,1.0,a,None,None)]; [(1,100.0,50.0), (2,100.0,0.0)]; [K::OmittedBalance => 1]),
            2,
            "policy_loan",
            50.0,
        );
        assert_om(
            &c!("omit_a"; [(1,false,1.0,a,None,None), (2,false,1.0,None,None,None)]; [(1,100.0,0.0), (2,0.0,0.0)]; [K::OmittedBalance => 1]),
            2,
            "av",
            100.0,
        );
        let rb = c!("omit_first"; [(1,false,1.0,None,None,None), (2,false,1.0,a,None,Some((250.0,250.0)))]; [(1,0.0,0.0), (2,100.0,0.0)]; [K::OmittedBalance => 2]);
        assert!(
            rb.exceptions.iter().all(|e| e.reason.contains("m1"))
                && rb.av01_passed
                && rb.av02_passed
                && !rb.av03_passed
        );
        assert_om(
            &c!("two_m_omit"; [(1,false,1.0,a,None,Some((200.0,200.0))), (2,false,1.0,a,None,None), (3,false,1.0,a,None,None), (4,false,1.0,a,None,Some((250.0,250.0)))]; [(1,100.0,0.0), (2,100.0,0.0), (3,100.0,0.0), (4,100.0,0.0)]; [K::OmittedBalance => 1, K::ContinuityGap => 0]),
            2,
            "guarantee:gmdb:gmdb",
            200.0,
        );
        c!("exit_omit"; [(1,false,1.0,a,None,Some((200.0,200.0))), (2,true,0.0,None,None,None)]; [(1,100.0,0.0), (2,0.0,0.0)]; [K::OmittedBalance => 2]);
        c!("post_exit_ok"; [(1,true,0.0,None,None,Some((200.0,0.0))), (2,true,0.0,None,None,None)]; [(1,0.0,0.0), (2,0.0,0.0)]; [K::OmittedBalance => 0]);
        c!("legit_zero"; [(0,false,1.0,Some((0.0,0.0)),Some((10.0,0.0)),Some((tol0*0.5,tol0*0.5))), (1,false,1.0,Some((0.0,10.0)),None,None), (2,false,1.0,Some((10.0,10.0)),Some((0.0,25.0)),Some((0.0,50.0)))]; [(0,0.0,0.0), (1,10.0,0.0), (2,10.0,25.0)]; [K::OmittedBalance => 0]);
        c!("gap_no_omit"; [(1,false,1.0,a,None,None), (3,false,1.0,None,None,Some((200.0,200.0)))]; [(1,100.0,0.0), (3,0.0,0.0)]; [K::MissingInteriorMonth => 1, K::OmittedBalance => 0]);
        c!("nan_prior"; [(1,false,f64::NAN,a,None,None), (2,false,1.0,None,None,Some((200.0,200.0)))]; [(1,100.0,0.0), (2,0.0,0.0)]; [K::NonFiniteValue => 1, K::OmittedBalance => 0]);
        c!("bwd_nan_inf"; [(1,false,1.0,None,None,None), (2,false,f64::NAN,a,None,None)]; [(1,0.0,0.0), (2,100.0,0.0)]; [K::NonFiniteValue => 1, K::OmittedBalance => 0]);
        c!("dup_m1"; [(1,false,1.0,None,None,None), (1,false,1.0,a,None,None), (2,false,1.0,a,None,None)]; [(1,100.0,0.0), (2,100.0,0.0)]; [K::DuplicatePolicyMonth => 1, K::OmittedBalance => 0]);
        c!("dup_m2_fwd"; [(1,false,1.0,a,None,None), (2,false,1.0,a,None,None), (2,false,1.0,None,None,None)]; [(1,100.0,0.0), (2,100.0,0.0)]; [K::DuplicatePolicyMonth => 1, K::OmittedBalance => 0]);
        c!("dup_m2_rev_ok"; [(1,false,1.0,a,None,None), (2,false,1.0,None,None,None), (2,false,1.0,a,None,None), (3,false,1.0,a,None,None)]; [(1,100.0,0.0), (2,100.0,0.0), (3,100.0,0.0)]; [K::DuplicatePolicyMonth => 1, K::OmittedBalance => 0, K::ContinuityGap => 0]);
        c!("dup_m2_rev_gap"; [(1,false,1.0,a,None,None), (2,false,1.0,None,None,None), (2,false,1.0,Some((110.0,110.0)),None,None)]; [(1,100.0,0.0), (2,110.0,0.0)]; [K::DuplicatePolicyMonth => 1, K::OmittedBalance => 0, K::ContinuityGap => 1]);
        c!("dup_m2_rev_ex"; [(1,false,1.0,a,None,None), (2,true,0.0,None,None,None), (2,true,0.0,Some((100.0,0.0)),None,None)]; [(1,100.0,0.0), (2,0.0,0.0)]; [K::DuplicatePolicyMonth => 1, K::OmittedBalance => 0, K::PostExitBalanceRecreation => 0]);
        c!("dup_m2_rev_nan"; [(1,false,1.0,a,None,None), (2,false,1.0,None,None,None), (2,false,1.0,Some((f64::NAN,100.0)),None,None)]; [(1,100.0,0.0), (2,100.0,0.0)]; [K::DuplicatePolicyMonth => 1, K::NonFiniteValue => 1, K::OmittedBalance => 0]);
        c!("dup_m2_bwd_fwd"; [(1,false,1.0,a,None,None), (2,false,1.0,a,None,None), (2,false,1.0,a,None,a)]; [(1,100.0,0.0), (2,200.0,0.0)]; [K::DuplicatePolicyMonth => 1, K::OmittedBalance => 1]);
        c!("dup_m2_bwd_rev"; [(1,false,1.0,a,None,None), (2,false,1.0,a,None,a), (2,false,1.0,a,None,None)]; [(1,100.0,0.0), (2,200.0,0.0)]; [K::DuplicatePolicyMonth => 1, K::OmittedBalance => 1]);
        c!("dup_m2_bwd_exit"; [(1,false,1.0,a,None,None), (2,true,0.0,Some((100.0,0.0)),None,None), (2,true,0.0,Some((100.0,0.0)),None,Some((100.0,0.0)))]; [(1,100.0,0.0), (2,0.0,0.0)]; [K::DuplicatePolicyMonth => 1, K::OmittedBalance => 1]);
        c!("dup_m2_bwd_nan_first"; [(1,false,1.0,a,None,None), (2,false,1.0,a,None,Some((f64::NAN,100.0))), (2,false,1.0,a,None,a)]; [(1,100.0,0.0), (2,200.0,0.0)]; [K::DuplicatePolicyMonth => 1, K::NonFiniteValue => 1, K::OmittedBalance => 1]);
    }

    #[test]
    fn row_wide_nan_eom_inforce_continuity_guard_batch_inline_parity() {
        use ContractValueExceptionKind as K;

        let policy = NumericalPolicy::default_policy();
        let rule = policy
            .metric(ACCOUNT_VALUE_METRIC_ID)
            .unwrap()
            .deterministic
            .as_ref()
            .unwrap();
        let cnt = |r: &ContractValueVerificationReport, k: K| {
            r.exception_counts_by_kind.get(&k).copied().unwrap_or(0)
        };
        let mk_row =
            |m: u32, open: f64, close: f64, eom_inforce: f64| PolicyMonthContractValueObservation {
                scenario_id: 0,
                block_id: "B0".into(),
                month: m,
                policy_id: "P1".into(),
                product_family: ContractValueProductFamily::DeferredAnnuity,
                eom_inforce,
                is_exited: false,
                accounts: vec![AccountRollForwardObservation {
                    balance_id: "av".into(),
                    balance_kind: BalanceKind::AccountValue,
                    opening: open,
                    allocated_premium: close - open,
                    closing: close,
                    inforce_weight: 1.0,
                    inforce_weighted_closing: close,
                    unit_basis: true,
                    ..Default::default()
                }],
                loan: Some(PolicyLoanObservation {
                    opening_principal: open,
                    advances: (close - open).max(0.0),
                    repayments: (open - close).max(0.0),
                    closing_balance: close,
                    ..Default::default()
                }),
                guarantees: vec![GuaranteeBaseObservation {
                    kind: GuaranteeBaseKind::Gmdb,
                    base_id: "gmdb".into(),
                    opening: open,
                    rollup_or_credit: (close - open).max(0.0),
                    reset_adjustment: 0.0,
                    withdrawal_adjustment: (open - close).max(0.0),
                    fee_or_amortization: 0.0,
                    floor_cap_adjustment: 0.0,
                    closing: close,
                    is_noncash: true,
                    floor_applied: false,
                    cap_applied: false,
                }],
                lapse_prevention: None,
                transfers: Vec::new(),
                expected_presence: None,
            };
        let mk_tot = |m: u32, close: f64| ReportedBlockValueTotals {
            scenario_id: 0,
            block_id: "B0".into(),
            month: m,
            reported_account_value: close,
            reported_policy_loans: close,
            ..Default::default()
        };
        let run_inline = |obs: &[PolicyMonthContractValueObservation],
                          tots: &[ReportedBlockValueTotals],
                          chunk: usize| {
            let mut by_month: BTreeMap<u32, Vec<&PolicyMonthContractValueObservation>> =
                BTreeMap::new();
            let mut tot_by_month: BTreeMap<u32, &ReportedBlockValueTotals> = BTreeMap::new();
            for o in obs {
                by_month.entry(o.month).or_default().push(o);
            }
            for t in tots {
                tot_by_month.insert(t.month, t);
            }
            let mut cursors: BTreeMap<&str, ContractValueCursor> = BTreeMap::new();
            let mut acc = ContractValueInlineAccumulator::new();
            for (&m, rows) in &by_month {
                let mut parts = Vec::new();
                for ch in rows.chunks(chunk) {
                    let mut p = ContractValueChunkPartial::new(0, "B0", m);
                    for o in ch {
                        let cur = cursors.entry(o.policy_id.as_str()).or_default();
                        p.push_observation(o, cur, rule).unwrap();
                    }
                    parts.push(p);
                }
                let mut merged = parts.remove(0);
                for p in parts {
                    merged.merge(p);
                }
                acc.absorb_block_month(
                    0,
                    "B0",
                    m,
                    Some(merged),
                    tot_by_month.get(&m).copied(),
                    &policy,
                )
                .unwrap();
            }
            acc.finish(&policy).unwrap()
        };
        let check_case = |label: &str, rows: &[(u32, f64, f64, f64)], expected_month: u32| {
            let obs: Vec<_> = rows
                .iter()
                .map(|&(m, o, c, inf)| mk_row(m, o, c, inf))
                .collect();
            let tots: Vec<_> = rows.iter().map(|&(m, _, c, _)| mk_tot(m, c)).collect();
            let bat = reconcile_contract_values(&obs, &tots, &policy).unwrap();
            for chunk in [1, 2, 64] {
                let inl = run_inline(&obs, &tots, chunk);
                assert_eq!(
                    (
                        inl.av01_passed,
                        inl.av02_passed,
                        inl.av03_passed,
                        inl.total_exception_count,
                        inl.block_scopes[0].abs_residual_sum
                    ),
                    (
                        bat.av01_passed,
                        bat.av02_passed,
                        bat.av03_passed,
                        bat.total_exception_count,
                        bat.block_scopes[0].abs_residual_sum
                    ),
                    "{label} chunk={chunk} summary"
                );
                assert_eq!(
                    (
                        &inl.exception_counts_by_kind,
                        &inl.exceptions,
                        &inl.first_differing_event
                    ),
                    (
                        &bat.exception_counts_by_kind,
                        &bat.exceptions,
                        &bat.first_differing_event
                    ),
                    "{label} chunk={chunk} detail"
                );
            }
            assert!(!bat.av01_passed, "{label}: expected av01_passed == false");
            assert_eq!(bat.total_exception_count, 1, "{label}: total exceptions");
            assert_eq!(bat.exceptions.len(), 1, "{label}: exceptions vec len");
            let ex = &bat.exceptions[0];
            assert_eq!(ex.kind, K::NonFiniteValue, "{label}: exception kind");
            assert_eq!(ex.balance_id, "__inforce__", "{label}: balance_id");
            assert_eq!(ex.month, expected_month, "{label}: month");
            assert_eq!(ex.reason, "non-finite eom_inforce", "{label}: reason");
            assert_eq!(cnt(&bat, K::ContinuityGap), 0, "{label}: ContinuityGap");
            assert_eq!(cnt(&bat, K::OmittedBalance), 0, "{label}: OmittedBalance");
            assert_eq!(
                cnt(&bat, K::MissingInteriorMonth),
                0,
                "{label}: MissingInteriorMonth"
            );
        };

        // Case A: NaN inforce at first month cannot establish last_valid on account/loan/guarantee.
        check_case(
            "case_a_first_row_nan",
            &[(1, 100.0, 100.0, f64::NAN), (2, 120.0, 120.0, 1.0)],
            1,
        );
        // Case B: NaN inforce intervening month; next opening matches prior valid month.
        check_case(
            "case_b_intervening_nan_matches_prior_valid",
            &[
                (1, 120.0, 120.0, 1.0),
                (2, 120.0, 150.0, f64::NAN),
                (3, 120.0, 120.0, 1.0),
            ],
            2,
        );
        // Case C: NaN inforce intervening month; next opening matches invalid intervening closing.
        check_case(
            "case_c_intervening_nan_matches_invalid_closing",
            &[
                (1, 120.0, 120.0, 1.0),
                (2, 120.0, 150.0, f64::NAN),
                (3, 150.0, 150.0, 1.0),
            ],
            2,
        );
    }

    #[test]
    fn expected_presence_never_observed_dedup_duplicates_and_parity() {
        use ContractValueExceptionKind as K;
        let pol = NumericalPolicy::default_policy();
        let rule = pol
            .metric(ACCOUNT_VALUE_METRIC_ID)
            .unwrap()
            .deterministic
            .as_ref()
            .unwrap();
        let cnt = |r: &ContractValueVerificationReport, k: K| {
            r.exception_counts_by_kind.get(&k).copied().unwrap_or(0)
        };
        let par = |o: &[PolicyMonthContractValueObservation], t: &[ReportedBlockValueTotals]| {
            let bat = reconcile_contract_values(o, t, &pol).unwrap();
            for chunk in [1usize, 2, 64] {
                let mut by_m: BTreeMap<u32, Vec<&PolicyMonthContractValueObservation>> =
                    BTreeMap::new();
                for x in o {
                    by_m.entry(x.month).or_default().push(x);
                }
                let tm: BTreeMap<u32, &ReportedBlockValueTotals> =
                    t.iter().map(|x| (x.month, x)).collect();
                let (mut cur, mut acc) = (
                    BTreeMap::<String, ContractValueCursor>::new(),
                    ContractValueInlineAccumulator::new(),
                );
                for (m, rows) in by_m {
                    let mut merged = ContractValueChunkPartial::new(0, "B0", m);
                    for ch in rows.chunks(chunk) {
                        let mut part = ContractValueChunkPartial::new(0, "B0", m);
                        for &x in ch {
                            part.push_observation(
                                x,
                                cur.entry(x.policy_id.clone()).or_default(),
                                rule,
                            )
                            .unwrap();
                        }
                        merged.merge(part);
                    }
                    acc.absorb_block_month(0, "B0", m, Some(merged), tm.get(&m).copied(), &pol)
                        .unwrap();
                }
                let inl = acc.finish(&pol).unwrap();
                assert_eq!(
                    (
                        inl.av01_passed,
                        inl.av02_passed,
                        inl.av03_passed,
                        inl.applicable_policies_checked,
                        inl.total_exception_count,
                        &inl.exception_counts_by_kind,
                        &inl.exceptions,
                        &inl.first_differing_event
                    ),
                    (
                        bat.av01_passed,
                        bat.av02_passed,
                        bat.av03_passed,
                        bat.applicable_policies_checked,
                        bat.total_exception_count,
                        &bat.exception_counts_by_kind,
                        &bat.exceptions,
                        &bat.first_differing_event
                    )
                );
            }
            bat
        };
        let mk = |m: u32, ex: bool, inf: f64, exp: Option<ContractValueExpectedPresence>| {
            PolicyMonthContractValueObservation {
                scenario_id: 0,
                block_id: "B0".into(),
                month: m,
                policy_id: "P1".into(),
                product_family: ContractValueProductFamily::Iswl,
                is_exited: ex,
                eom_inforce: inf,
                accounts: Vec::new(),
                loan: None,
                guarantees: Vec::new(),
                lapse_prevention: None,
                transfers: Vec::new(),
                expected_presence: exp,
            }
        };
        let row = |m: u32,
                   inf: f64,
                   exp: Option<ContractValueExpectedPresence>,
                   id: &str,
                   k: BalanceKind,
                   v: f64| {
            let mut r = mk(m, false, inf, exp);
            r.accounts.push(AccountRollForwardObservation {
                balance_id: id.into(),
                balance_kind: k,
                opening: v,
                closing: v,
                inforce_weight: 1.0,
                inforce_weighted_closing: v,
                unit_basis: true,
                ..Default::default()
            });
            r
        };
        let ep_all = |av, sf, ln, gm| ContractValueExpectedPresence {
            account_balance_id: Some("account_value".into()),
            account_value: Some(av),
            side_fund: Some(sf),
            policy_loan: Some(ln),
            guarantees: vec![ExpectedGuaranteePresence {
                kind: GuaranteeBaseKind::Gmdb,
                base_id: "gmdb".into(),
                value: gm,
            }],
        };
        let ep_av = |v| ContractValueExpectedPresence {
            account_balance_id: Some("account_value".into()),
            account_value: Some(v),
            ..Default::default()
        };
        let ep_sf = |v| ContractValueExpectedPresence {
            side_fund: Some(v),
            ..Default::default()
        };
        let tot = |m, av, ln, sf| ReportedBlockValueTotals {
            scenario_id: 0,
            block_id: "B0".into(),
            month: m,
            reported_account_value: av,
            reported_policy_loans: ln,
            reported_side_fund: sf,
        };
        macro_rules! c {
            (chk $r:expr; $d:expr, $n:expr, $o:expr) => { assert_eq!((cnt(&$r, K::DuplicatePolicyMonth), cnt(&$r, K::NonFiniteValue), cnt(&$r, K::OmittedBalance)), ($d, $n, $o)); };
            (pair $pre:expr; $a:expr, $b:expr => $d:expr, $n:expr, $o:expr) => {{
                let (mut x, mut y) = ($pre.to_vec(), $pre.to_vec());
                x.extend([$a.clone(), $b.clone()]); y.extend([$b.clone(), $a.clone()]);
                let (rx, ry) = (par(&x, &[]), par(&y, &[]));
                assert_eq!(rx, ry); c!(chk rx; $d, $n, $o); rx
            }};
        }
        // 1. All 4 categories omitted across history (omitted & matching totals) + applicability.
        let eall = ep_all(100.0, 50.0, 20.0, 300.0);
        let r1 = par(
            &[
                mk(1, false, 1.0, Some(eall.clone())),
                mk(2, false, 1.0, Some(eall.clone())),
            ],
            &[tot(1, 0.0, 0.0, 0.0), tot(2, 0.0, 0.0, 0.0)],
        );
        assert!(
            r1.av01_passed
                && r1.av02_passed
                && !r1.av03_passed
                && r1.applicable_policies_checked == 1
                && cnt(&r1, K::OmittedBalance) == 8
                && cnt(&r1, K::BlockRollupMismatch) == 0
                && r1
                    .exceptions
                    .iter()
                    .all(|e| e.actual.is_none() && e.abs_diff.is_none() && e.expected.is_some())
        );
        let rt = par(
            &[mk(1, false, 1.0, Some(eall))],
            &[tot(1, 100.0, 20.0, 50.0)],
        );
        assert_eq!(
            (
                cnt(&rt, K::OmittedBalance),
                cnt(&rt, K::BlockRollupMismatch)
            ),
            (4, 3)
        );
        // 2. Legacy None JSON round-trip.
        let j = serde_json::to_value(mk(1, false, 1.0, None)).unwrap();
        assert!(
            j.get("expected_presence").is_none()
                && serde_json::from_value::<PolicyMonthContractValueObservation>(j)
                    .unwrap()
                    .expected_presence
                    .is_none()
        );
        // 3. Zeros, exit opening, trailing exit, interior gap, non-finite inforce.
        assert!(par(&[mk(1, false, 1.0, Some(ep_all(0.0, 0.0, 0.0, 0.0)))], &[]).all_passed());
        let ea = ep_av(100.0);
        let (a1, m3) = (
            row(
                1,
                1.0,
                Some(ea.clone()),
                "account_value",
                BalanceKind::AccountValue,
                100.0,
            ),
            row(
                3,
                1.0,
                Some(ea.clone()),
                "account_value",
                BalanceKind::AccountValue,
                100.0,
            ),
        );
        let re = par(
            &[
                a1.clone(),
                mk(2, true, 0.0, Some(ea.clone())),
                mk(3, true, 0.0, Some(ea.clone())),
            ],
            &[],
        );
        assert_eq!(
            (cnt(&re, K::OmittedBalance), re.exceptions[0].month),
            (1, 2)
        );
        let rg = par(&[a1.clone(), m3.clone()], &[]);
        assert_eq!(
            (
                cnt(&rg, K::MissingInteriorMonth),
                cnt(&rg, K::OmittedBalance)
            ),
            (1, 0)
        );
        let ri = par(
            &[row(
                1,
                f64::NAN,
                Some(ea.clone()),
                "account_value",
                BalanceKind::AccountValue,
                100.0,
            )],
            &[],
        );
        c!(chk ri; 0, 1, 0);
        assert_eq!(ri.exceptions[0].balance_id, "__inforce__");
        // 4. Non-finite expected values & incomplete pairs.
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let r = par(&[mk(1, false, 1.0, Some(ep_all(bad, bad, bad, bad)))], &[]);
            assert!(
                !r.av01_passed
                    && r.av03_passed
                    && cnt(&r, K::NonFiniteValue) == 4
                    && r.exceptions.iter().all(|e| e.expected.is_none()
                        && e.actual.is_none()
                        && e.abs_diff.is_none())
            );
        }
        for bad in [
            ContractValueExpectedPresence {
                account_balance_id: Some("account_value".into()),
                ..Default::default()
            },
            ContractValueExpectedPresence {
                account_value: Some(100.0),
                ..Default::default()
            },
            ContractValueExpectedPresence {
                account_balance_id: Some(" ".into()),
                account_value: Some(100.0),
                ..Default::default()
            },
            ContractValueExpectedPresence {
                guarantees: vec![ExpectedGuaranteePresence {
                    kind: GuaranteeBaseKind::Gmdb,
                    base_id: " ".into(),
                    value: 50.0,
                }],
                ..Default::default()
            },
        ] {
            let r = par(&[mk(1, false, 1.0, Some(bad))], &[]);
            assert!(!r.av01_passed);
            c!(chk r; 0, 1, 0);
        }
        // 5. Per-balance dedup (sibling guarantee still caught).
        let g = GuaranteeBaseObservation {
            kind: GuaranteeBaseKind::Gmdb,
            base_id: "gmdb".into(),
            opening: 500.0,
            rollup_or_credit: 0.0,
            reset_adjustment: 0.0,
            withdrawal_adjustment: 0.0,
            fee_or_amortization: 0.0,
            floor_cap_adjustment: 0.0,
            closing: 500.0,
            is_noncash: true,
            floor_applied: false,
            cap_applied: false,
        };
        let (mut d1, mut d3) = (a1.clone(), m3);
        d1.guarantees.push(g.clone());
        d3.guarantees.push(g);
        let rd = par(&[d1, mk(2, false, 1.0, Some(ea.clone())), d3], &[]);
        assert_eq!(
            (
                rd.exceptions
                    .iter()
                    .filter(|e| e.kind == K::OmittedBalance)
                    .map(|e| e.balance_id.as_str())
                    .collect::<Vec<_>>(),
                cnt(&rd, K::ContinuityGap)
            ),
            (vec!["account_value", "guarantee:gmdb:gmdb"], 0)
        );
        // 6. Duplicate settlement (both orders, no prior slot).
        let ms = mk(1, false, 1.0, Some(ea.clone()));
        let mut wv = a1.clone();
        wv.loan = Some(PolicyLoanObservation {
            opening_principal: 20.0,
            closing_balance: 20.0,
            ..Default::default()
        });
        let mut wnf = row(
            1,
            1.0,
            Some(ea.clone()),
            "account_value",
            BalanceKind::AccountValue,
            100.0,
        );
        wnf.accounts[0].opening = f64::NAN;
        let emp: [PolicyMonthContractValueObservation; 0] = [];
        c!(pair emp; ms, wv => 1, 0, 0);
        c!(pair emp; ms, wnf => 1, 1, 0);
        c!(pair emp; ms, ms => 1, 0, 1);
        c!(pair emp; ms, mk(1, false, 1.0, Some(ep_av(f64::NAN))) => 1, 1, 1);
        // 7. Side-fund identity separation (#837 Stage 4 Finding 1).
        let rsf = par(
            &[row(
                1,
                1.0,
                Some(ep_sf(50.0)),
                "side_fund",
                BalanceKind::AccountValue,
                50.0,
            )],
            &[],
        );
        assert!(
            rsf.av01_passed
                && rsf.av02_passed
                && !rsf.av03_passed
                && cnt(&rsf, K::OmittedBalance) == 1
                && (
                    rsf.exceptions[0].balance_id.as_str(),
                    rsf.exceptions[0].expected,
                    rsf.exceptions[0].actual,
                    rsf.exceptions[0].abs_diff
                ) == ("side_fund", Some(50.0), None, None)
        );
        let rav = par(
            &[row(
                1,
                1.0,
                Some(ea.clone()),
                "account_value",
                BalanceKind::SideFund,
                100.0,
            )],
            &[],
        );
        assert_eq!(
            (
                cnt(&rav, K::OmittedBalance),
                rav.exceptions[0].balance_id.as_str()
            ),
            (1, "account_value")
        );
        let rdw = c!(pair emp; mk(1, false, 1.0, Some(ep_sf(50.0))), row(1, 1.0, None, "side_fund", BalanceKind::AccountValue, 50.0) => 1, 0, 1);
        assert!(
            rdw.exceptions
                .iter()
                .any(|e| e.kind == K::OmittedBalance && e.balance_id == "side_fund")
        );
        // 8. Duplicate exit-month ordering (#837 Stage 4 Finding 2).
        let (l2, e2) = (mk(2, true, 0.0, None), mk(2, true, 0.0, Some(ea.clone())));
        c!(pair emp; mk(1, true, 0.0, None), mk(1, true, 0.0, Some(ea.clone())) => 1, 0, 1);
        c!(pair [a1.clone()]; l2.clone(), e2 => 1, 0, 1);
        let r3 = c!(pair [a1.clone(), l2.clone()]; mk(3, true, 0.0, None), mk(3, true, 0.0, Some(ea.clone())) => 1, 0, 1);
        assert!(
            r3.exceptions
                .iter()
                .filter(|e| e.kind == K::OmittedBalance)
                .all(|e| e.month == 2)
        );
        // 9. Duplicate ordering with differing prior closing vs independent expected magnitude.
        for em in [150.0, 80.0] {
            let r = c!(pair [a1.clone()]; mk(2, false, 1.0, None), mk(2, false, 1.0, Some(ep_av(em))) => 1, 0, 1);
            let om = r
                .exceptions
                .iter()
                .find(|e| e.kind == K::OmittedBalance)
                .unwrap();
            assert_eq!(
                (om.expected, om.actual, om.abs_diff),
                (Some(em), None, None)
            );
        }
    }
}
