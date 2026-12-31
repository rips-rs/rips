//! Pure actuarial-event, double-entry ledger, and multi-basis statement
//! reconciliation (`spec/accounting-reconciliation/`, `#637` `ACC-01..03`).

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::product::mappings::{PresentationEntry, StatementClass, StatementLine};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::numerical::{
    CohortBiasSummary, NumericalPolicy, compare_exact_count, compare_exact_date, compare_exact_id,
    compare_exact_minor_units, evaluate_cohort_bias, merge_cohort_bias_summaries,
};

pub const ACCOUNTING_RECONCILIATION_EVIDENCE_KEY: &str = "accounting_reconciliation";
pub const ACCOUNTING_ROUNDING_COHORT_ID: &str = "accounting_rounding_residuals";
pub const ACCOUNTING_CASH_FLOW_METRIC_ID: &str = "cash_flow";
pub const DEFAULT_MINOR_UNIT_SCALE: u32 = 2;
pub const DEFAULT_SUSPENSE_ACCOUNT_CODE: &str = "00110190";
pub const MAX_STORED_ACCOUNTING_EXCEPTIONS: usize = 256;

const HALF_MINOR_UNIT_TOLERANCE: f64 = 0.5 + 1e-9;
const FX_CONVERSION_TOLERANCE_MINOR: i128 = 1;
const BASIS_ONLY_RESERVE_ACCOUNTS: [&str; 5] =
    ["00214000", "00214001", "00214002", "40214003", "40214004"];

type LedgerBucketKey<'a> = (usize, &'a str, u32, &'a str, Option<&'a str>);
type LedgerBucketTotals = (i128, i128, u64);
type BucketAggregation<'a> = (
    CohortBiasSummary,
    BTreeMap<LedgerBucketKey<'a>, LedgerBucketTotals>,
    BTreeMap<LedgerBucketKey<'a>, u64>,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountingBasis {
    Statutory,
    Gaap,
    Tax,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventPostingDisposition {
    Postable,
    NonPosting,
    Split,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalBridgeState {
    Verified,
    Unavailable,
    Mismatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollupSource {
    WorkingStore,
    PermanentRollup,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedActuarialEvent {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub posting_date: NaiveDate,
    pub event_id: String,
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_code: Option<String>,
    pub counterpart: String,
    pub currency: String,
    pub disposition: EventPostingDisposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub non_posting_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_debit_account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_credit_account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sub_account: Option<String>,
    pub expected_amount_minor: i128,
    pub rounding_residual_minor: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalLineRecord {
    pub account_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_account: Option<String>,
    pub debit_minor: i128,
    pub credit_minor: i128,
    pub currency: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_currency: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_amount_minor: Option<i128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fx_rate: Option<f64>,
    #[serde(default)]
    pub rounding_adjustment_minor: i128,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalGroupRecord {
    pub journal_group_id: String,
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub posting_date: NaiveDate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    pub counterpart: String,
    pub currency: String,
    #[serde(default)]
    pub is_elimination_or_adjustment: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjustment_reason: Option<String>,
    pub lines: Vec<JournalLineRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountPeriodRollForward {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub account_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_account: Option<String>,
    pub opening_minor: i128,
    pub period_debits_minor: i128,
    pub period_credits_minor: i128,
    pub reported_closing_minor: i128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresentationTarget {
    pub line: String,
    pub class: String,
}

impl From<&StatementLine> for PresentationTarget {
    fn from(value: &StatementLine) -> Self {
        let class = match value.class {
            StatementClass::Asset => "Asset",
            StatementClass::Liability => "Liability",
            StatementClass::Equity => "Equity",
            StatementClass::Revenue => "Revenue",
            StatementClass::Expense => "Expense",
        };
        Self {
            line: value.line.clone(),
            class: class.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresentationRuleSpec {
    pub account: String,
    pub default_class: String,
    #[serde(default)]
    pub basis_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statutory: Option<PresentationTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gaap: Option<PresentationTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tax: Option<PresentationTarget>,
}

impl PresentationRuleSpec {
    pub fn from_presentation_entry(
        entry: &PresentationEntry,
        default_class: impl Into<String>,
    ) -> Self {
        Self {
            account: entry.account.clone(),
            default_class: default_class.into(),
            basis_only: entry.basis_only,
            statutory: entry.statutory.as_ref().map(PresentationTarget::from),
            gaap: entry.gaap.as_ref().map(PresentationTarget::from),
            tax: entry.tax.as_ref().map(PresentationTarget::from),
        }
    }

    pub fn resolve(&self, basis: AccountingBasis) -> Option<(&str, &str)> {
        let target = match basis {
            AccountingBasis::Statutory => self.statutory.as_ref(),
            AccountingBasis::Gaap => self.gaap.as_ref(),
            AccountingBasis::Tax => self.tax.as_ref(),
        };
        match target {
            Some(t) => Some((&t.line, &t.class)),
            None if self.basis_only => None,
            None => Some(("", &self.default_class)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RollupRowRecord {
    pub source: RollupSource,
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub account_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_account: Option<String>,
    pub debit_minor: i128,
    pub credit_minor: i128,
    pub entry_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatementLineRecord {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub basis: AccountingBasis,
    pub account_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_account: Option<String>,
    pub statement_line: String,
    pub statement_class: String,
    pub amount_minor: i128,
    pub journal_event_count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountingReconciliationInput {
    pub minor_unit_scale: u32,
    #[serde(default)]
    pub suspense_account_codes: Vec<String>,
    #[serde(default)]
    pub expected_events: Vec<ExpectedActuarialEvent>,
    #[serde(default)]
    pub journal_groups: Vec<JournalGroupRecord>,
    #[serde(default)]
    pub roll_forwards: Vec<AccountPeriodRollForward>,
    #[serde(default)]
    pub presentation_rules: Vec<PresentationRuleSpec>,
    pub working_store_state: ExternalBridgeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_store_reason: Option<String>,
    #[serde(default)]
    pub working_store_rows: Vec<RollupRowRecord>,
    pub permanent_rollup_state: ExternalBridgeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permanent_rollup_reason: Option<String>,
    #[serde(default)]
    pub permanent_rollup_rows: Vec<RollupRowRecord>,
    #[serde(default)]
    pub require_working_store: bool,
    #[serde(default)]
    pub require_permanent_rollup: bool,
    #[serde(default)]
    pub statement_lines: Vec<StatementLineRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountingExceptionKind {
    MissingJournalGroup,
    UnexpectedJournalGroup,
    NonPostingEventPosted,
    WrongAccountMapping,
    SuspenseRouting,
    WrongSubAccount,
    WrongCounterpartOrDate,
    CurrencyMismatch,
    EventAmountMismatch,
    IncompleteEventSplit,
    UnbalancedJournal,
    RollForwardMismatch,
    OpeningContinuityMismatch,
    RoundingLimitExceeded,
    RoundingMaskedGap,
    FxConversionMismatch,
    NonFiniteAccountingValue,
    DuplicatePostingOnBasis,
    BasisOnlyLeak,
    SharedReserveSubAccount,
    MissingRollupRow,
    DuplicateRollupImport,
    RollupAmountMismatch,
    MisclassifiedStatementLine,
    UndisclosedAdjustment,
    StoreUnavailable,
    DuplicateRollForward,
}

impl AccountingExceptionKind {
    pub fn control_id(self) -> &'static str {
        match self {
            Self::MissingJournalGroup
            | Self::UnexpectedJournalGroup
            | Self::NonPostingEventPosted
            | Self::WrongAccountMapping
            | Self::SuspenseRouting
            | Self::WrongSubAccount
            | Self::WrongCounterpartOrDate
            | Self::CurrencyMismatch
            | Self::EventAmountMismatch
            | Self::IncompleteEventSplit => "ACC-01",
            Self::UnbalancedJournal
            | Self::RollForwardMismatch
            | Self::OpeningContinuityMismatch
            | Self::RoundingLimitExceeded
            | Self::RoundingMaskedGap
            | Self::FxConversionMismatch
            | Self::NonFiniteAccountingValue
            | Self::DuplicateRollForward => "ACC-02",
            Self::DuplicatePostingOnBasis
            | Self::BasisOnlyLeak
            | Self::SharedReserveSubAccount
            | Self::MissingRollupRow
            | Self::DuplicateRollupImport
            | Self::RollupAmountMismatch
            | Self::MisclassifiedStatementLine
            | Self::UndisclosedAdjustment
            | Self::StoreUnavailable => "ACC-03",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountingException {
    pub control_id: String,
    pub kind: AccountingExceptionKind,
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<AccountingBasis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_minor: Option<i128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_minor: Option<i128>,
    pub detail: String,
}

impl AccountingException {
    fn tag(&mut self, ev: Option<&str>, ac: Option<&str>) -> &mut Self {
        self.event_id = ev.map(str::to_string);
        self.account_code = ac.map(str::to_string);
        self
    }

    fn amts(&mut self, exp: i128, act: i128) -> &mut Self {
        self.expected_minor = Some(exp);
        self.actual_minor = Some(act);
        self
    }

    fn on_basis(&mut self, b: AccountingBasis) -> &mut Self {
        self.basis = Some(b);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BasisPresentationCheck {
    pub basis: AccountingBasis,
    pub accounts_presented: usize,
    pub shared_post_once_accounts: usize,
    pub basis_only_accounts_included: usize,
    pub basis_only_accounts_excluded: usize,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountingVerificationReport {
    pub acc01_passed: bool,
    pub acc02_passed: bool,
    pub acc03_passed: bool,
    pub minor_unit_scale: u32,
    pub expected_postable_events: usize,
    pub expected_non_posting_events: usize,
    pub matched_journal_groups: usize,
    pub unbalanced_journals: usize,
    pub rollforwards_checked: usize,
    pub working_store_state: ExternalBridgeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_store_reason: Option<String>,
    pub permanent_rollup_state: ExternalBridgeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permanent_rollup_reason: Option<String>,
    pub eliminations_disclosed: usize,
    pub basis_checks: Vec<BasisPresentationCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cohort_bias: Option<CohortBiasSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_differing_event: Option<AccountingException>,
    pub total_exception_count: usize,
    pub exceptions_truncated: bool,
    pub exception_counts_by_kind: BTreeMap<AccountingExceptionKind, usize>,
    pub exceptions: Vec<AccountingException>,
}

impl AccountingVerificationReport {
    pub fn all_passed(&self) -> bool {
        self.acc01_passed && self.acc02_passed && self.acc03_passed
    }
}

/// Convert a finite float monetary value into signed booked integer minor units
/// (e.g. cents at `scale = 2`), returning `(minor_units, residual_in_minor_units)`.
pub fn f64_to_minor_units_checked(value: f64, scale: u32) -> Result<(i128, f64), String> {
    if !value.is_finite() {
        return Err(format!("nonfinite accounting value `{value}`"));
    }
    if scale > 12 {
        return Err(format!("minor unit scale `{scale}` exceeds max 12"));
    }
    let scaled = value * 10_f64.powi(scale as i32);
    if !scaled.is_finite() || scaled.abs() > 1e18 {
        return Err(format!("scaled amount `{scaled}` out of range"));
    }
    let rounded = scaled.round();
    Ok((rounded as i128, scaled - rounded))
}

#[derive(Default)]
struct ReconcileContext {
    exceptions: Vec<AccountingException>,
    bias_records: Vec<(String, f64, f64, bool)>,
    matched_journal_groups: usize,
    unbalanced_journals: usize,
    eliminations_disclosed: usize,
}

impl ReconcileContext {
    fn add(
        &mut self,
        k: AccountingExceptionKind,
        s: (usize, &str, u32),
        d: impl Into<String>,
    ) -> &mut AccountingException {
        self.exceptions.push(AccountingException {
            control_id: k.control_id().into(),
            kind: k,
            scenario_id: s.0,
            block_id: s.1.into(),
            month: s.2,
            event_id: None,
            account_code: None,
            basis: None,
            expected_minor: None,
            actual_minor: None,
            detail: d.into(),
        });
        self.exceptions.last_mut().expect("pushed")
    }
    fn ev(
        &mut self,
        k: AccountingExceptionKind,
        s: (usize, &str, u32),
        ev: &str,
        d: impl Into<String>,
    ) -> &mut AccountingException {
        self.add(k, s, d).tag(Some(ev), None)
    }
    fn ac(
        &mut self,
        k: AccountingExceptionKind,
        s: (usize, &str, u32),
        ac: &str,
        d: impl Into<String>,
    ) -> &mut AccountingException {
        self.add(k, s, d).tag(None, Some(ac))
    }
    fn ea(
        &mut self,
        k: AccountingExceptionKind,
        s: (usize, &str, u32),
        ev: Option<&str>,
        ac: &str,
        d: impl Into<String>,
    ) -> &mut AccountingException {
        self.add(k, s, d).tag(ev, Some(ac))
    }
}

fn exact_minor_eq(a: i128, b: i128) -> bool {
    compare_exact_minor_units(a, b).is_passed()
}
fn exact_id_eq(a: &str, b: &str) -> bool {
    compare_exact_id(a, b).is_passed()
}
fn join_set(s: BTreeSet<String>) -> Option<String> {
    (!s.is_empty()).then(|| s.into_iter().collect::<Vec<_>>().join("; "))
}

fn check_events(
    ctx: &mut ReconcileContext,
    input: &AccountingReconciliationInput,
    suspense: &BTreeSet<&str>,
) {
    use AccountingExceptionKind as K;
    type EvKey<'a> = (usize, &'a str, u32, &'a str);
    let mut by_ev: BTreeMap<EvKey<'_>, Vec<&JournalGroupRecord>> = BTreeMap::new();
    let mut splits: BTreeMap<EvKey<'_>, (usize, usize)> = BTreeMap::new();
    let scale_div = 10_f64.powi(input.minor_unit_scale as i32);

    for j in &input.journal_groups {
        if let Some(id) = j.event_id.as_deref() {
            by_ev
                .entry((j.scenario_id, &j.block_id, j.month, id))
                .or_default()
                .push(j);
        } else if !j.is_elimination_or_adjustment {
            let s = (j.scenario_id, j.block_id.as_str(), j.month);
            ctx.add(
                K::UnexpectedJournalGroup,
                s,
                format!("unflagged `{}`", j.journal_group_id),
            );
        }
    }

    let mut ordered_events: Vec<&ExpectedActuarialEvent> = input.expected_events.iter().collect();
    ordered_events.sort_by(|a, b| {
        (
            a.scenario_id,
            a.block_id.as_str(),
            a.month,
            a.event_id.as_str(),
        )
            .cmp(&(
                b.scenario_id,
                b.block_id.as_str(),
                b.month,
                b.event_id.as_str(),
            ))
    });

    let mut seen: BTreeSet<EvKey<'_>> = BTreeSet::new();
    for ev in ordered_events {
        let s = (ev.scenario_id, ev.block_id.as_str(), ev.month);
        let (eid, exp) = (ev.event_id.as_str(), ev.expected_amount_minor);
        if !ev.rounding_residual_minor.is_finite() {
            ctx.ev(K::NonFiniteAccountingValue, s, eid, "nonfinite residual");
        } else {
            let ok = ev.rounding_residual_minor.abs() <= HALF_MINOR_UNIT_TOLERANCE;
            let unrnd = (exp as f64 + ev.rounding_residual_minor) / scale_div;
            ctx.bias_records.push((
                format!("{}:{}:{}:{}", s.0, s.1, s.2, eid),
                unrnd,
                exp as f64 / scale_div,
                ok,
            ));
            if !ok {
                let m = format!("residual {:.4}", ev.rounding_residual_minor);
                ctx.ev(K::RoundingLimitExceeded, s, eid, m);
            }
        }
        let key = (s.0, s.1, s.2, eid);
        if ev.disposition == EventPostingDisposition::NonPosting {
            if let Some(found) = by_ev.get(&key) {
                seen.insert(key);
                ctx.ev(
                    K::NonPostingEventPosted,
                    s,
                    eid,
                    format!("matched {}", found.len()),
                );
            }
            continue;
        }
        if let Some(sg) = ev.split_group.as_deref() {
            splits.entry((s.0, s.1, s.2, sg)).or_insert((0, 0)).0 += 1;
        }
        let Some(matched) = by_ev.get(&key) else {
            let da = ev.expected_debit_account.as_deref();
            ctx.add(K::MissingJournalGroup, s, format!("missing `{eid}`"))
                .tag(Some(eid), da)
                .amts(exp, 0);
            continue;
        };
        seen.insert(key);
        if matched.len() > 1 {
            let m = format!("matched {}", matched.len());
            ctx.ev(K::UnexpectedJournalGroup, s, eid, m)
                .amts(1, matched.len() as i128);
            continue;
        }
        let jg = matched[0];
        let mut ok = true;
        if !compare_exact_date(ev.posting_date, jg.posting_date).is_passed()
            || !exact_id_eq(&ev.counterpart, &jg.counterpart)
        {
            ok = false;
            ctx.ev(K::WrongCounterpartOrDate, s, eid, "date/counterpart");
        }
        if !exact_id_eq(&ev.currency, &jg.currency) {
            ok = false;
            ctx.ev(
                K::CurrencyMismatch,
                s,
                eid,
                format!("{} != {}", ev.currency, jg.currency),
            );
        }
        for l in &jg.lines {
            if suspense.contains(l.account_code.as_str()) {
                ok = false;
                let (m, act) = (
                    format!("suspense `{}`", l.account_code),
                    l.debit_minor.max(l.credit_minor),
                );
                ctx.ea(K::SuspenseRouting, s, Some(eid), &l.account_code, m)
                    .amts(exp, act);
            }
        }
        let dr: i128 = jg.lines.iter().map(|l| l.debit_minor).sum();
        let cr: i128 = jg.lines.iter().map(|l| l.credit_minor).sum();
        if !exact_minor_eq(exp, dr) || !exact_minor_eq(exp, cr) {
            ok = false;
            ctx.ev(
                K::EventAmountMismatch,
                s,
                eid,
                format!("{exp} != {dr}/{cr}"),
            )
            .amts(exp, dr);
        }
        for (exp_acct, is_dr) in [
            (ev.expected_debit_account.as_deref(), true),
            (ev.expected_credit_account.as_deref(), false),
        ] {
            if let Some(acct) = exp_acct {
                let posted: i128 = jg
                    .lines
                    .iter()
                    .filter(|l| l.account_code == acct)
                    .map(|l| if is_dr { l.debit_minor } else { l.credit_minor })
                    .sum();
                if !exact_minor_eq(exp, posted) {
                    ok = false;
                    ctx.ea(
                        K::WrongAccountMapping,
                        s,
                        Some(eid),
                        acct,
                        format!("wrong `{acct}`"),
                    )
                    .amts(exp, posted);
                }
            }
        }
        if let Some(sub) = ev.expected_sub_account.as_deref()
            && !jg
                .lines
                .iter()
                .any(|l| l.sub_account.as_deref() == Some(sub))
        {
            ok = false;
            ctx.ev(K::WrongSubAccount, s, eid, format!("missing `{sub}`"));
        }
        if ok {
            ctx.matched_journal_groups += 1;
            if let Some(sg) = ev.split_group.as_deref()
                && let Some(p) = splits.get_mut(&(s.0, s.1, s.2, sg))
            {
                p.1 += 1;
            }
        }
    }
    for ((sc, bk, mo, sg), (e, g)) in splits {
        if e != g {
            ctx.ev(
                K::IncompleteEventSplit,
                (sc, bk, mo),
                sg,
                format!("split {g}/{e}"),
            )
            .amts(e as i128, g as i128);
        }
    }
    for (k, gs) in &by_ev {
        if !seen.contains(k) {
            for jg in gs {
                let s = (jg.scenario_id, jg.block_id.as_str(), jg.month);
                ctx.add(K::UnexpectedJournalGroup, s, "extra journal")
                    .event_id = jg.event_id.clone();
            }
        }
    }
}

fn check_journals_rollforwards_fx<'a>(
    ctx: &mut ReconcileContext,
    input: &'a AccountingReconciliationInput,
) -> BucketAggregation<'a> {
    use AccountingExceptionKind as K;
    let mut totals: BTreeMap<LedgerBucketKey<'a>, LedgerBucketTotals> = BTreeMap::new();
    let mut event_counts: BTreeMap<LedgerBucketKey<'a>, u64> = BTreeMap::new();
    for jg in &input.journal_groups {
        let s = (jg.scenario_id, jg.block_id.as_str(), jg.month);
        let jev = jg.event_id.as_deref();
        let dr: i128 = jg.lines.iter().map(|l| l.debit_minor).sum();
        let cr: i128 = jg.lines.iter().map(|l| l.credit_minor).sum();
        if !exact_minor_eq(dr, cr) {
            ctx.unbalanced_journals += 1;
            ctx.add(K::UnbalancedJournal, s, format!("{dr} != {cr}"))
                .amts(dr, cr)
                .event_id = jg.event_id.clone();
        }
        if jg.is_elimination_or_adjustment {
            match jg.adjustment_reason.as_deref() {
                Some(r) if !r.trim().is_empty() => ctx.eliminations_disclosed += 1,
                _ => {
                    ctx.add(K::UndisclosedAdjustment, s, "missing reason")
                        .event_id = jg.event_id.clone();
                }
            }
        }
        let mut seen: BTreeSet<(&str, Option<&str>)> = BTreeSet::new();
        for l in &jg.lines {
            let (ac, sub) = (l.account_code.as_str(), l.sub_account.as_deref());
            if !exact_id_eq(&jg.currency, &l.currency) {
                let m = format!("{} != {}", l.currency, jg.currency);
                ctx.ea(K::CurrencyMismatch, s, jev, ac, m);
            }
            let r_adj = l.rounding_adjustment_minor.abs();
            if r_adj > 1 {
                ctx.ea(K::RoundingMaskedGap, s, jev, ac, "rounding masked gap")
                    .amts(1, r_adj);
            }
            if let Some(rate) = l.fx_rate {
                if !rate.is_finite() || rate <= 0.0 {
                    ctx.ea(
                        K::NonFiniteAccountingValue,
                        s,
                        jev,
                        ac,
                        format!("bad fx {rate}"),
                    );
                } else if let Some(src) = l.source_amount_minor {
                    let conv = (src as f64) * rate;
                    if !conv.is_finite() {
                        ctx.ea(K::NonFiniteAccountingValue, s, jev, ac, "nonfinite fx");
                    } else {
                        let (exp, act) = (conv.round() as i128, l.debit_minor.max(l.credit_minor));
                        if (act - exp).abs() > FX_CONVERSION_TOLERANCE_MINOR {
                            ctx.ea(
                                K::FxConversionMismatch,
                                s,
                                jev,
                                ac,
                                format!("fx {exp} != {act}"),
                            )
                            .amts(exp, act);
                        }
                    }
                }
            }
            let e = totals.entry((s.0, s.1, s.2, ac, sub)).or_insert((0, 0, 0));
            e.0 += l.debit_minor;
            e.1 += l.credit_minor;
            e.2 += 1;
            if seen.insert((ac, sub)) {
                *event_counts.entry((s.0, s.1, s.2, ac, sub)).or_insert(0) += 1;
            }
        }
    }

    type AcctKey<'b> = (usize, &'b str, &'b str, Option<&'b str>);
    let mut by_acct: BTreeMap<AcctKey<'_>, Vec<&AccountPeriodRollForward>> = BTreeMap::new();
    for rf in &input.roll_forwards {
        by_acct
            .entry((
                rf.scenario_id,
                rf.block_id.as_str(),
                rf.account_code.as_str(),
                rf.sub_account.as_deref(),
            ))
            .or_default()
            .push(rf);
    }
    for ((sc, bk, ac, sub), mut ms) in by_acct {
        // Sort deterministically before per-row and continuity checks so conflicting
        // duplicates (including invalid ones failing journal tie-out) are order-invariant.
        ms.sort_by_key(|r| {
            (
                r.month,
                r.opening_minor,
                r.period_debits_minor,
                r.period_credits_minor,
                r.reported_closing_minor,
            )
        });
        for rf in &ms {
            let s = (sc, bk, rf.month);
            let closing = rf.opening_minor + rf.period_debits_minor - rf.period_credits_minor;
            if !exact_minor_eq(closing, rf.reported_closing_minor) {
                let m = format!("{closing} != {}", rf.reported_closing_minor);
                ctx.ac(K::RollForwardMismatch, s, ac, m)
                    .amts(closing, rf.reported_closing_minor);
            }
            let (j_dr, j_cr) = match totals.get(&(sc, bk, rf.month, ac, sub)) {
                Some((d, c, _)) => (*d, *c),
                None => (0, 0),
            };
            if !exact_minor_eq(j_dr, rf.period_debits_minor)
                || !exact_minor_eq(j_cr, rf.period_credits_minor)
            {
                let act = rf.period_debits_minor - rf.period_credits_minor;
                ctx.ac(K::RollForwardMismatch, s, ac, "rf != journals")
                    .amts(j_dr - j_cr, act);
            }
        }
        for w in ms.windows(2) {
            let s = (sc, bk, w[1].month);
            if w[1].month == w[0].month {
                ctx.ac(K::DuplicateRollForward, s, ac, "duplicate roll-forward");
            } else if !exact_minor_eq(w[0].reported_closing_minor, w[1].opening_minor) {
                ctx.ac(K::OpeningContinuityMismatch, s, ac, "opening mismatch")
                    .amts(w[0].reported_closing_minor, w[1].opening_minor);
            }
        }
    }
    (
        evaluate_cohort_bias(ACCOUNTING_ROUNDING_COHORT_ID, &ctx.bias_records, None),
        totals,
        event_counts,
    )
}

fn check_store_bridge(
    ctx: &mut ReconcileContext,
    input: &AccountingReconciliationInput,
    working: bool,
    expected: &BTreeMap<LedgerBucketKey<'_>, LedgerBucketTotals>,
) {
    use AccountingExceptionKind as K;
    let (src, state, reason, required, rows) = if working {
        (
            "working_store",
            input.working_store_state,
            input.working_store_reason.as_deref(),
            input.require_working_store,
            &input.working_store_rows,
        )
    } else {
        (
            "permanent_rollup",
            input.permanent_rollup_state,
            input.permanent_rollup_reason.as_deref(),
            input.require_permanent_rollup,
            &input.permanent_rollup_rows,
        )
    };
    let fmt_msg = |fb: &str| match reason {
        Some(r) if !r.trim().is_empty() => format!("{src}: {r}"),
        _ => format!("{src} {fb}"),
    };
    match state {
        ExternalBridgeState::Unavailable => {
            if required {
                ctx.add(K::StoreUnavailable, (0, "", 0), fmt_msg("unavailable"));
            }
            return;
        }
        ExternalBridgeState::Mismatch => {
            ctx.add(K::RollupAmountMismatch, (0, "", 0), fmt_msg("mismatch"));
            return;
        }
        ExternalBridgeState::Verified => {}
    }
    let mut seen: BTreeMap<LedgerBucketKey<'_>, &RollupRowRecord> = BTreeMap::new();
    for row in rows {
        let key = (
            row.scenario_id,
            row.block_id.as_str(),
            row.month,
            row.account_code.as_str(),
            row.sub_account.as_deref(),
        );
        if seen.insert(key, row).is_some() {
            ctx.ac(
                K::DuplicateRollupImport,
                (key.0, key.1, key.2),
                key.3,
                format!("{src} duplicate"),
            );
        }
    }
    for (key, (dr, cr, cnt)) in expected {
        let s = (key.0, key.1, key.2);
        let Some(row) = seen.get(key) else {
            ctx.ac(
                K::MissingRollupRow,
                s,
                key.3,
                format!("{src} missing `{}`", key.3),
            )
            .expected_minor = Some(dr - cr);
            continue;
        };
        if !exact_minor_eq(*dr, row.debit_minor)
            || !exact_minor_eq(*cr, row.credit_minor)
            || !compare_exact_count(*cnt, row.entry_count).is_passed()
        {
            ctx.ac(
                K::RollupAmountMismatch,
                s,
                key.3,
                format!("{src} `{}` mismatch", key.3),
            )
            .amts(dr - cr, row.debit_minor - row.credit_minor);
        }
    }
}

fn infer_basis_tag(sub: &str) -> Option<AccountingBasis> {
    let lower = sub.to_ascii_lowercase();
    if lower.contains("gaap") {
        Some(AccountingBasis::Gaap)
    } else if lower.contains("tax") {
        Some(AccountingBasis::Tax)
    } else if lower.contains("stat") {
        Some(AccountingBasis::Statutory)
    } else {
        None
    }
}

fn check_presentation(
    ctx: &mut ReconcileContext,
    input: &AccountingReconciliationInput,
    exp_events: &BTreeMap<LedgerBucketKey<'_>, u64>,
) -> Vec<BasisPresentationCheck> {
    use AccountingExceptionKind as K;
    let rules: BTreeMap<&str, &PresentationRuleSpec> = input
        .presentation_rules
        .iter()
        .map(|r| (r.account.as_str(), r))
        .collect();
    for rule in &input.presentation_rules {
        if BASIS_ONLY_RESERVE_ACCOUNTS.contains(&rule.account.as_str()) && !rule.basis_only {
            ctx.ac(
                K::BasisOnlyLeak,
                (0, "", 0),
                &rule.account,
                "reserve must set basis_only",
            );
        }
    }
    let bases = [
        AccountingBasis::Statutory,
        AccountingBasis::Gaap,
        AccountingBasis::Tax,
    ];
    let mut seen_reserve_basis: BTreeMap<(usize, &str, u32, &str), AccountingBasis> =
        BTreeMap::new();
    for jg in &input.journal_groups {
        for l in &jg.lines {
            if BASIS_ONLY_RESERVE_ACCOUNTS.contains(&l.account_code.as_str())
                && let Some(sub) = l.sub_account.as_deref()
                && let Some(tag_basis) = infer_basis_tag(sub)
            {
                let allowed: Vec<AccountingBasis> = match rules.get(l.account_code.as_str()) {
                    Some(rule) => bases
                        .into_iter()
                        .filter(|b| rule.resolve(*b).is_some())
                        .collect(),
                    None => Vec::new(),
                };
                let wrong_or_multi_rule = allowed.as_slice() != [tag_basis];
                let multi_tag = matches!(
                    seen_reserve_basis.insert(
                        (jg.scenario_id, jg.block_id.as_str(), jg.month, l.account_code.as_str()),
                        tag_basis,
                    ),
                    Some(prev) if prev != tag_basis
                );
                if wrong_or_multi_rule || multi_tag {
                    let s = (jg.scenario_id, jg.block_id.as_str(), jg.month);
                    ctx.ea(
                        K::SharedReserveSubAccount,
                        s,
                        jg.event_id.as_deref(),
                        &l.account_code,
                        format!("basis sub `{sub}`"),
                    );
                }
            }
        }
    }
    let mut checks: BTreeMap<AccountingBasis, BasisPresentationCheck> = bases
        .into_iter()
        .map(|b| {
            (
                b,
                BasisPresentationCheck {
                    basis: b,
                    accounts_presented: 0,
                    shared_post_once_accounts: 0,
                    basis_only_accounts_included: 0,
                    basis_only_accounts_excluded: 0,
                    passed: true,
                },
            )
        })
        .collect();
    for rule in input.presentation_rules.iter().filter(|r| r.basis_only) {
        for b in bases {
            if let Some(c) = checks.get_mut(&b) {
                if rule.resolve(b).is_some() {
                    c.basis_only_accounts_included += 1;
                } else {
                    c.basis_only_accounts_excluded += 1;
                }
            }
        }
    }
    for line in &input.statement_lines {
        let Some(check) = checks.get_mut(&line.basis) else {
            continue;
        };
        check.accounts_presented += 1;
        let s = (line.scenario_id, line.block_id.as_str(), line.month);
        if let Some(cnt) = exp_events.get(&(
            s.0,
            s.1,
            s.2,
            &line.account_code,
            line.sub_account.as_deref(),
        )) && !compare_exact_count(*cnt, line.journal_event_count).is_passed()
        {
            check.passed = false;
            let m = format!("events {} != {cnt}", line.journal_event_count);
            ctx.ac(K::DuplicatePostingOnBasis, s, &line.account_code, m)
                .on_basis(line.basis)
                .amts(*cnt as i128, line.journal_event_count as i128);
        }
        if let Some(rule) = rules.get(line.account_code.as_str()) {
            match rule.resolve(line.basis) {
                None => {
                    check.passed = false;
                    let m = format!("basis_only leaked onto {:?}", line.basis);
                    ctx.ac(K::BasisOnlyLeak, s, &line.account_code, m)
                        .on_basis(line.basis)
                        .actual_minor = Some(line.amount_minor);
                }
                Some((exp_l, exp_c)) => {
                    if !rule.basis_only {
                        check.shared_post_once_accounts += 1;
                    }
                    if (!exp_l.is_empty() && !exact_id_eq(exp_l, &line.statement_line))
                        || !exact_id_eq(exp_c, &line.statement_class)
                    {
                        check.passed = false;
                        let m = format!(
                            "({}, {}) != ({exp_l}, {exp_c})",
                            line.statement_line, line.statement_class
                        );
                        ctx.ac(K::MisclassifiedStatementLine, s, &line.account_code, m)
                            .on_basis(line.basis)
                            .actual_minor = Some(line.amount_minor);
                    }
                }
            }
        }
    }
    checks.into_values().collect()
}

pub fn reconcile_accounting(
    input: &AccountingReconciliationInput,
    policy: &NumericalPolicy,
) -> AccountingVerificationReport {
    let _ = policy.metric("booked_minor_units");
    let mut ctx = ReconcileContext::default();
    let mut suspense: BTreeSet<&str> = BTreeSet::from([DEFAULT_SUSPENSE_ACCOUNT_CODE]);
    for c in &input.suspense_account_codes {
        suspense.insert(c.as_str());
    }

    check_events(&mut ctx, input, &suspense);
    let (cohort_bias, journal_by_acct, event_counts_by_acct) =
        check_journals_rollforwards_fx(&mut ctx, input);
    check_store_bridge(&mut ctx, input, true, &journal_by_acct);
    check_store_bridge(&mut ctx, input, false, &journal_by_acct);
    let mut basis_checks = check_presentation(&mut ctx, input, &event_counts_by_acct);

    ctx.exceptions
        .sort_by(|a, b| acc_exception_sort_key(a).cmp(&acc_exception_sort_key(b)));

    let mut counts = BTreeMap::new();
    let (mut f1, mut f2, mut f3) = (false, false, false);
    for exc in &ctx.exceptions {
        *counts.entry(exc.kind).or_insert(0) += 1;
        match exc.kind.control_id() {
            "ACC-01" => f1 = true,
            "ACC-02" => f2 = true,
            _ => f3 = true,
        }
        if let Some(basis) = exc.basis
            && let Some(c) = basis_checks.iter_mut().find(|c| c.basis == basis)
        {
            c.passed = false;
        }
    }

    let non_post = input
        .expected_events
        .iter()
        .filter(|e| e.disposition == EventPostingDisposition::NonPosting)
        .count();
    let total_exc = ctx.exceptions.len();
    let truncated = total_exc > MAX_STORED_ACCOUNTING_EXCEPTIONS;
    let first_diff = ctx.exceptions.first().cloned();
    ctx.exceptions.truncate(MAX_STORED_ACCOUNTING_EXCEPTIONS);

    AccountingVerificationReport {
        acc01_passed: !f1,
        acc02_passed: !f2,
        acc03_passed: !f3,
        minor_unit_scale: input.minor_unit_scale,
        expected_postable_events: input.expected_events.len() - non_post,
        expected_non_posting_events: non_post,
        matched_journal_groups: ctx.matched_journal_groups,
        unbalanced_journals: ctx.unbalanced_journals,
        rollforwards_checked: input.roll_forwards.len(),
        working_store_state: input.working_store_state,
        working_store_reason: input.working_store_reason.clone(),
        permanent_rollup_state: input.permanent_rollup_state,
        permanent_rollup_reason: input.permanent_rollup_reason.clone(),
        eliminations_disclosed: ctx.eliminations_disclosed,
        basis_checks,
        cohort_bias: (!ctx.bias_records.is_empty()).then_some(cohort_bias),
        first_differing_event: first_diff,
        total_exception_count: total_exc,
        exceptions_truncated: truncated,
        exception_counts_by_kind: counts,
        exceptions: ctx.exceptions,
    }
}

fn acc_exception_sort_key(e: &AccountingException) -> impl Ord + '_ {
    (
        e.scenario_id,
        e.block_id.as_str(),
        e.month,
        e.control_id.as_str(),
        e.kind,
        e.event_id.as_deref(),
        e.account_code.as_deref(),
    )
}

pub fn aggregate_multi_scenario_accounting_verification(
    reports: &[&AccountingVerificationReport],
) -> AccountingVerificationReport {
    let mut out = AccountingVerificationReport {
        acc01_passed: true,
        acc02_passed: true,
        acc03_passed: true,
        minor_unit_scale: DEFAULT_MINOR_UNIT_SCALE,
        expected_postable_events: 0,
        expected_non_posting_events: 0,
        matched_journal_groups: 0,
        unbalanced_journals: 0,
        rollforwards_checked: 0,
        working_store_state: ExternalBridgeState::Unavailable,
        working_store_reason: None,
        permanent_rollup_state: ExternalBridgeState::Unavailable,
        permanent_rollup_reason: None,
        eliminations_disclosed: 0,
        basis_checks: Vec::new(),
        cohort_bias: None,
        first_differing_event: None,
        total_exception_count: 0,
        exceptions_truncated: false,
        exception_counts_by_kind: BTreeMap::new(),
        exceptions: Vec::new(),
    };
    let (mut wr, mut pr) = (BTreeSet::new(), BTreeSet::new());
    let mut bmap: BTreeMap<AccountingBasis, BasisPresentationCheck> = BTreeMap::new();
    let mut cbs: Vec<&CohortBiasSummary> = Vec::new();
    for (i, r) in reports.iter().enumerate() {
        if i == 0 {
            out.minor_unit_scale = r.minor_unit_scale;
            out.working_store_state = r.working_store_state;
            out.permanent_rollup_state = r.permanent_rollup_state;
        } else {
            out.working_store_state =
                merge_bridge_state(out.working_store_state, r.working_store_state);
            out.permanent_rollup_state =
                merge_bridge_state(out.permanent_rollup_state, r.permanent_rollup_state);
        }
        if let Some(s) = &r.working_store_reason {
            wr.insert(s.clone());
        }
        if let Some(s) = &r.permanent_rollup_reason {
            pr.insert(s.clone());
        }
        out.acc01_passed &= r.acc01_passed;
        out.acc02_passed &= r.acc02_passed;
        out.acc03_passed &= r.acc03_passed;
        out.expected_postable_events += r.expected_postable_events;
        out.expected_non_posting_events += r.expected_non_posting_events;
        out.matched_journal_groups += r.matched_journal_groups;
        out.unbalanced_journals += r.unbalanced_journals;
        out.rollforwards_checked += r.rollforwards_checked;
        out.eliminations_disclosed += r.eliminations_disclosed;
        out.total_exception_count += r.total_exception_count;
        out.exceptions_truncated |= r.exceptions_truncated;
        for bc in &r.basis_checks {
            let e = bmap.entry(bc.basis).or_insert(BasisPresentationCheck {
                basis: bc.basis,
                accounts_presented: 0,
                shared_post_once_accounts: 0,
                basis_only_accounts_included: 0,
                basis_only_accounts_excluded: 0,
                passed: true,
            });
            e.accounts_presented += bc.accounts_presented;
            e.shared_post_once_accounts += bc.shared_post_once_accounts;
            e.basis_only_accounts_included = e
                .basis_only_accounts_included
                .max(bc.basis_only_accounts_included);
            e.basis_only_accounts_excluded = e
                .basis_only_accounts_excluded
                .max(bc.basis_only_accounts_excluded);
            e.passed &= bc.passed;
        }
        for (k, v) in &r.exception_counts_by_kind {
            *out.exception_counts_by_kind.entry(*k).or_insert(0) += *v;
        }
        out.exceptions.extend(r.exceptions.iter().cloned());
        if let Some(cb) = &r.cohort_bias {
            cbs.push(cb);
        }
    }
    if !cbs.is_empty() {
        out.cohort_bias = Some(merge_cohort_bias_summaries(
            ACCOUNTING_ROUNDING_COHORT_ID,
            &cbs,
            None,
            None,
        ));
    }
    out.exceptions
        .sort_by(|a, b| acc_exception_sort_key(a).cmp(&acc_exception_sort_key(b)));
    if out.exceptions.len() > MAX_STORED_ACCOUNTING_EXCEPTIONS {
        out.exceptions.truncate(MAX_STORED_ACCOUNTING_EXCEPTIONS);
        out.exceptions_truncated = true;
    }
    out.first_differing_event = out.exceptions.first().cloned();
    out.working_store_reason = join_set(wr);
    out.permanent_rollup_reason = join_set(pr);
    out.basis_checks = bmap.into_values().collect();
    out
}

fn merge_bridge_state(a: ExternalBridgeState, b: ExternalBridgeState) -> ExternalBridgeState {
    use ExternalBridgeState as S;
    match (a, b) {
        (S::Mismatch, _) | (_, S::Mismatch) => S::Mismatch,
        (S::Unavailable, _) | (_, S::Unavailable) => S::Unavailable,
        (S::Verified, S::Verified) => S::Verified,
    }
}

pub fn accounting_control_definitions() -> Vec<ControlDefinition> {
    use ControlFrequency::EndOfRun;
    use ControlScope::{Block, Policy, Run};
    [
        ("ACC-01", "finance_controller", "Reconcile independent expected actuarial events against posted journal groups, accounts, counterparts, currencies, dates, splits, and nonposting exemptions", Policy, EndOfRun, "actuarial_event_to_journal_group_inventory_and_mapping"),
        ("ACC-02", "finance_controller", "Verify exact booked minor-unit debit==credit equality, per-account opening+movements==closing roll-forwards, and isolated rounding/FX residuals", Block, EndOfRun, "exact_minor_unit_double_entry_and_account_rollforward"),
        ("ACC-03", "valuation_actuary", "Bridge working ledger, permanent rollups, and post-once multi-basis financial statements with basis-only reserve isolation and explicit missing-store disclosure", Run, EndOfRun, "ledger_rollup_and_post_once_multibasis_statement_bridge"),
    ].into_iter().map(|(id, owner, purpose, scope, freq, rule)| ControlDefinition {
        control_id: id.into(), owner_role: owner.into(), business_purpose: purpose.into(),
        applicable_products: ProductApplicability::All, applicable_bases: BasisApplicability::All,
        scope, frequency: freq, severity: ControlSeverity::Required,
        comparison_rule: rule.into(), required_evidence: vec![ACCOUNTING_RECONCILIATION_EVIDENCE_KEY.into()],
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::{AccountingExceptionKind as K, *};
    use crate::common::{
        ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, PublicationStatus,
        ResultQuality, derive_publication_status,
    };
    use crate::product::mappings::PresentationEntry;

    fn clean_input() -> AccountingReconciliationInput {
        let (prem, res) = f64_to_minor_units_checked(1250.253, 2).unwrap();
        let mut inp: AccountingReconciliationInput = serde_json::from_str(&format!(r#"{{
  "minor_unit_scale": 2, "suspense_account_codes": ["00110190"],
  "expected_events": [{{"scenario_id":0,"block_id":"B","month":1,"posting_date":"2026-01-01","event_id":"p1","category":"p","product_code":"UL","counterpart":"cp","currency":"USD","disposition":"postable","expected_debit_account":"00110100","expected_credit_account":"30411001","expected_sub_account":"fyp","expected_amount_minor":{prem},"rounding_residual_minor":{res}}},{{"scenario_id":0,"block_id":"B","month":1,"posting_date":"2026-01-01","event_id":"np","category":"np","counterpart":"cp","currency":"USD","disposition":"non_posting","expected_amount_minor":0,"rounding_residual_minor":0.0}},{{"scenario_id":0,"block_id":"B","month":2,"posting_date":"2026-02-01","event_id":"s1","category":"r","counterpart":"cp","currency":"USD","disposition":"split","split_group":"sg","expected_debit_account":"00519000","expected_credit_account":"00110100","expected_sub_account":"coins","expected_amount_minor":20000,"rounding_residual_minor":0.0}},{{"scenario_id":0,"block_id":"B","month":2,"posting_date":"2026-02-01","event_id":"s2","category":"r","counterpart":"cp","currency":"USD","disposition":"split","split_group":"sg","expected_debit_account":"00519000","expected_credit_account":"00110100","expected_sub_account":"yrt","expected_amount_minor":5000,"rounding_residual_minor":0.0}}],
  "journal_groups": [{{"journal_group_id":"j1","scenario_id":0,"block_id":"B","month":1,"posting_date":"2026-01-01","event_id":"p1","counterpart":"cp","currency":"USD","lines":[{{"account_code":"00110100","sub_account":"fyp","debit_minor":{prem},"credit_minor":0,"currency":"USD"}},{{"account_code":"30411001","sub_account":"fyp","debit_minor":0,"credit_minor":{prem},"currency":"USD"}}]}},{{"journal_group_id":"jel","scenario_id":0,"block_id":"B","month":1,"posting_date":"2026-01-01","counterpart":"cp","currency":"USD","is_elimination_or_adjustment":true,"adjustment_reason":"elim","lines":[{{"account_code":"00419000","debit_minor":1000,"credit_minor":0,"currency":"USD"}},{{"account_code":"00519000","debit_minor":0,"credit_minor":1000,"currency":"USD"}}]}},{{"journal_group_id":"j2a","scenario_id":0,"block_id":"B","month":2,"posting_date":"2026-02-01","event_id":"s1","counterpart":"cp","currency":"USD","lines":[{{"account_code":"00519000","sub_account":"coins","debit_minor":20000,"credit_minor":0,"currency":"USD"}},{{"account_code":"00110100","debit_minor":0,"credit_minor":20000,"currency":"USD"}}]}},{{"journal_group_id":"j2b","scenario_id":0,"block_id":"B","month":2,"posting_date":"2026-02-01","event_id":"s2","counterpart":"cp","currency":"USD","lines":[{{"account_code":"00519000","sub_account":"yrt","debit_minor":5000,"credit_minor":0,"currency":"USD"}},{{"account_code":"00110100","debit_minor":0,"credit_minor":5000,"currency":"USD"}}]}}],
  "roll_forwards": [{{"scenario_id":0,"block_id":"B","month":1,"account_code":"30411001","sub_account":"fyp","opening_minor":0,"period_debits_minor":0,"period_credits_minor":{prem},"reported_closing_minor":{neg}}},{{"scenario_id":0,"block_id":"B","month":2,"account_code":"30411001","sub_account":"fyp","opening_minor":{neg},"period_debits_minor":0,"period_credits_minor":0,"reported_closing_minor":{neg}}}],
  "presentation_rules": [{{"account":"00214000","default_class":"Liability","basis_only":true,"statutory":{{"line":"Stat Reserve","class":"Liability"}}}},{{"account":"00214001","default_class":"Liability","basis_only":true,"gaap":{{"line":"GAAP Reserve","class":"Liability"}}}}],
  "working_store_state": "verified", "require_working_store": true,
  "working_store_rows": [{{"source":"working_store","scenario_id":0,"block_id":"B","month":1,"account_code":"00110100","sub_account":"fyp","debit_minor":{prem},"credit_minor":0,"entry_count":1}},{{"source":"working_store","scenario_id":0,"block_id":"B","month":1,"account_code":"30411001","sub_account":"fyp","debit_minor":0,"credit_minor":{prem},"entry_count":1}},{{"source":"working_store","scenario_id":0,"block_id":"B","month":1,"account_code":"00419000","debit_minor":1000,"credit_minor":0,"entry_count":1}},{{"source":"working_store","scenario_id":0,"block_id":"B","month":1,"account_code":"00519000","debit_minor":0,"credit_minor":1000,"entry_count":1}},{{"source":"working_store","scenario_id":0,"block_id":"B","month":2,"account_code":"00110100","debit_minor":0,"credit_minor":25000,"entry_count":2}},{{"source":"working_store","scenario_id":0,"block_id":"B","month":2,"account_code":"00519000","sub_account":"coins","debit_minor":20000,"credit_minor":0,"entry_count":1}},{{"source":"working_store","scenario_id":0,"block_id":"B","month":2,"account_code":"00519000","sub_account":"yrt","debit_minor":5000,"credit_minor":0,"entry_count":1}}],
  "permanent_rollup_state": "unavailable", "permanent_rollup_reason": "pg offline", "require_permanent_rollup": false,
  "statement_lines": [{{"scenario_id":0,"block_id":"B","month":1,"basis":"statutory","account_code":"30411001","sub_account":"fyp","statement_line":"Premium Income","statement_class":"Revenue","amount_minor":{neg},"journal_event_count":1}},{{"scenario_id":0,"block_id":"B","month":1,"basis":"gaap","account_code":"30411001","sub_account":"fyp","statement_line":"Policyholder Deposits","statement_class":"Liability","amount_minor":{neg},"journal_event_count":1}}]
}}"#, prem = prem, res = res, neg = -prem)).unwrap();
        let entry = PresentationEntry {
            account: "30411001".into(),
            basis_only: false,
            tax: None,
            statutory: Some(StatementLine {
                line: "Premium Income".into(),
                class: StatementClass::Revenue,
            }),
            gaap: Some(StatementLine {
                line: "Policyholder Deposits".into(),
                class: StatementClass::Liability,
            }),
        };
        inp.presentation_rules
            .push(PresentationRuleSpec::from_presentation_entry(
                &entry, "Revenue",
            ));
        inp
    }

    #[test]
    fn clean_post_once_passes_and_missing_evidence_blocks() {
        let rep = reconcile_accounting(&clean_input(), &NumericalPolicy::default_policy());
        assert!(rep.all_passed(), "{:?}", rep.exceptions);
        assert_eq!(rep.expected_postable_events, 3);
        assert_eq!(rep.expected_non_posting_events, 1);
        assert_eq!(rep.matched_journal_groups, 3);
        assert_eq!(rep.eliminations_disclosed, 1);
        assert_eq!(rep.permanent_rollup_state, ExternalBridgeState::Unavailable);
        assert_eq!(rep.cohort_bias.as_ref().expect("bias").sample_size, 4);
        let cat = ControlCatalog::current();
        assert_eq!(
            (cat.catalog_version.as_str(), cat.controls.len()),
            ("2026.12.19", 61)
        );
        let aug = ControlCatalog::try_new("test-vnext", accounting_control_definitions()).unwrap();
        let mut inputs = BTreeMap::new();
        for c in &aug.controls {
            inputs.insert(
                c.control_id.clone(),
                ControlCheckInput::Evaluate(ControlOutcome::Passed),
            );
        }
        let empty = aug.evaluate(&inputs, &EvidenceBag::new());
        assert_eq!(empty.summary.not_evaluated_required_count, 3);
        let st_empty = derive_publication_status(ResultQuality::Completed, &empty, None);
        assert_eq!(st_empty, PublicationStatus::Blocked);
        let mut bag = EvidenceBag::new();
        bag.insert(ACCOUNTING_RECONCILIATION_EVIDENCE_KEY);
        let st_ok =
            derive_publication_status(ResultQuality::Completed, &aug.evaluate(&inputs, &bag), None);
        assert_eq!(st_ok, PublicationStatus::Eligible);
    }

    #[test]
    fn acc01_acc02_and_acc03_failure_modes() {
        let has = |r: &AccountingVerificationReport, ks: &[K]| {
            for k in ks {
                assert!(r.exception_counts_by_kind.contains_key(k), "missing {k:?}");
            }
        };
        let p = NumericalPolicy::default_policy();
        let mut om = clean_input();
        om.journal_groups.remove(0);
        om.roll_forwards.clear();
        om.statement_lines.clear();
        om.working_store_rows.retain(|r| {
            !(r.month == 1 && (r.account_code == "30411001" || r.account_code == "00110100"))
        });
        let r_om = reconcile_accounting(&om, &p);
        assert!(!r_om.acc01_passed && r_om.acc02_passed);
        has(&r_om, &[K::MissingJournalGroup]);

        let mut sp = clean_input();
        sp.journal_groups[0].lines[1].account_code = "00110190".into();
        sp.roll_forwards.clear();
        sp.working_store_rows.clear();
        sp.require_working_store = false;
        let r_sp = reconcile_accounting(&sp, &p);
        assert!(!r_sp.acc01_passed && r_sp.acc02_passed);
        has(&r_sp, &[K::SuspenseRouting, K::WrongAccountMapping]);

        let mut own_sub = clean_input();
        own_sub.require_working_store = false;
        own_sub.working_store_state = ExternalBridgeState::Unavailable;
        own_sub.working_store_reason = Some("offline".into());
        own_sub.working_store_rows.clear();
        let mut jrsv_ok = own_sub.journal_groups[0].clone();
        jrsv_ok.journal_group_id = "jrsv_ok".into();
        jrsv_ok.event_id = None;
        jrsv_ok.is_elimination_or_adjustment = true;
        jrsv_ok.adjustment_reason = Some("own-basis reserve".into());
        jrsv_ok.lines[1].account_code = "00214000".into();
        jrsv_ok.lines[1].sub_account = Some("statutory".into());
        own_sub.journal_groups.push(jrsv_ok);
        let r_own = reconcile_accounting(&own_sub, &p);
        assert!(r_own.all_passed(), "{:?}", r_own.exceptions);

        let mut bad = clean_input();
        let mut jnp = bad.journal_groups[0].clone();
        jnp.journal_group_id = "jnp".into();
        jnp.event_id = Some("np".into());
        bad.journal_groups.push(jnp);
        bad.journal_groups.retain(|j| j.journal_group_id != "j2b");
        bad.journal_groups[0].lines[1].credit_minor -= 1;
        bad.journal_groups[0].lines[1].rounding_adjustment_minor = 4;
        bad.roll_forwards[1].opening_minor += 50;
        bad.expected_events[0].rounding_residual_minor = 0.75;
        bad.journal_groups[0].lines[0].fx_rate = Some(1.25);
        bad.journal_groups[0].lines[0].source_amount_minor = Some(50_000);
        bad.statement_lines[1].journal_event_count = 2;
        bad.statement_lines[1].statement_class = "Revenue".into();
        let mut leak = bad.statement_lines[1].clone();
        leak.basis = AccountingBasis::Statutory;
        leak.account_code = "00214001".into();
        bad.statement_lines.push(leak);
        let mut jrsv = bad.journal_groups[0].clone();
        jrsv.journal_group_id = "jrsv".into();
        jrsv.event_id = None;
        jrsv.lines[1].account_code = "00214000".into();
        jrsv.lines[1].sub_account = Some("gaap".into());
        bad.journal_groups.push(jrsv);
        bad.working_store_rows
            .push(bad.working_store_rows[0].clone());
        bad.working_store_rows.remove(1);
        let rep = reconcile_accounting(&bad, &p);
        assert!(!rep.acc01_passed && !rep.acc02_passed && !rep.acc03_passed);
        has(
            &rep,
            &[
                K::NonPostingEventPosted,
                K::IncompleteEventSplit,
                K::UnbalancedJournal,
                K::RoundingMaskedGap,
                K::OpeningContinuityMismatch,
                K::RoundingLimitExceeded,
                K::FxConversionMismatch,
                K::DuplicatePostingOnBasis,
                K::MisclassifiedStatementLine,
                K::BasisOnlyLeak,
                K::SharedReserveSubAccount,
                K::DuplicateRollupImport,
                K::MissingRollupRow,
            ],
        );

        let mut unavail = clean_input();
        unavail.require_permanent_rollup = true;
        let ru = reconcile_accounting(&unavail, &p);
        has(&ru, &[K::StoreUnavailable]);
        assert!(!aggregate_multi_scenario_accounting_verification(&[&rep, &ru]).all_passed());
    }

    #[test]
    fn aggregate_accounting_sorts_truncates_and_uses_full_key() {
        let p = NumericalPolicy::default_policy();
        let make = |sid: usize, n: usize| {
            let mut inp = clean_input();
            let template = inp.expected_events[0].clone();
            inp.expected_events = (0..n)
                .map(|i| {
                    let mut e = template.clone();
                    e.event_id = format!("E{i:03}");
                    e.scenario_id = sid;
                    e.block_id = "B0".into();
                    e.month = 1;
                    e
                })
                .collect();
            inp.journal_groups.clear();
            inp.roll_forwards.clear();
            inp.working_store_rows.clear();
            inp.permanent_rollup_rows.clear();
            inp.statement_lines.clear();
            reconcile_accounting(&inp, &p)
        };
        let r0 = make(0, 200);
        let r1 = make(1, 200);
        let m_rev = aggregate_multi_scenario_accounting_verification(&[&r1, &r0]);
        let m_fwd = aggregate_multi_scenario_accounting_verification(&[&r0, &r1]);
        assert_eq!(m_rev.total_exception_count, 400);
        assert!(m_rev.exceptions_truncated);
        assert_eq!(m_rev.exceptions.len(), MAX_STORED_ACCOUNTING_EXCEPTIONS);
        assert_eq!(m_rev.exceptions, m_fwd.exceptions);
        assert_eq!(
            m_rev.first_differing_event,
            m_rev.exceptions.first().cloned()
        );
        assert_eq!(m_rev.first_differing_event.as_ref().unwrap().scenario_id, 0);
        assert_eq!(
            m_rev.exception_counts_by_kind.values().sum::<usize>(),
            m_rev.total_exception_count
        );
        // Full 7-field key breaks ties on event_id/account_code when scenario/block/month/control match.
        let r0_big = make(0, 280);
        assert!(r0_big.exceptions_truncated);
        let m_trunc = aggregate_multi_scenario_accounting_verification(&[&r1, &r0_big]);
        assert!(m_trunc.exceptions_truncated);
        assert_eq!(m_trunc.exceptions.len(), MAX_STORED_ACCOUNTING_EXCEPTIONS);
        assert_eq!(
            m_trunc.first_differing_event.as_ref().unwrap().scenario_id,
            0
        );
        assert_eq!(
            m_trunc
                .first_differing_event
                .as_ref()
                .and_then(|e| e.event_id.as_deref()),
            Some("E000")
        );
    }

    #[test]
    fn duplicate_roll_forward_fails_acc02() {
        let p = NumericalPolicy::default_policy();
        let mut inp = clean_input();
        inp.roll_forwards.push(inp.roll_forwards[0].clone());
        let r = reconcile_accounting(&inp, &p);
        assert!(r.acc01_passed && !r.acc02_passed && r.acc03_passed);
        assert_eq!(r.total_exception_count, 1);
        let e = &r.exceptions[0];
        assert_eq!(
            (
                e.control_id.as_str(),
                e.kind,
                e.month,
                e.account_code.as_deref(),
                e.expected_minor,
                e.actual_minor,
                e.detail.as_str()
            ),
            (
                "ACC-02",
                K::DuplicateRollForward,
                1,
                Some("30411001"),
                None,
                None,
                "duplicate roll-forward"
            )
        );
        // Triplicate -> 2 DuplicateRollForward exceptions.
        inp.roll_forwards.push(inp.roll_forwards[0].clone());
        let tri = reconcile_accounting(&inp, &p);
        assert_eq!(
            tri.exception_counts_by_kind.get(&K::DuplicateRollForward),
            Some(&2)
        );
    }

    #[test]
    fn conflicting_duplicate_roll_forwards_are_order_invariant() {
        let p = NumericalPolicy::default_policy();
        let mut inp = clean_input();
        let mut bump = inp.roll_forwards[0].clone();
        bump.opening_minor += 50;
        bump.reported_closing_minor += 50;
        inp.roll_forwards.push(bump);
        let fwd = reconcile_accounting(&inp, &p);
        inp.roll_forwards.reverse();
        let rev = reconcile_accounting(&inp, &p);
        assert_eq!(fwd, rev);
        assert_eq!(
            fwd.exception_counts_by_kind.get(&K::DuplicateRollForward),
            Some(&1)
        );
        assert_eq!(
            fwd.exception_counts_by_kind
                .get(&K::OpeningContinuityMismatch),
            Some(&1)
        );

        // Conflicting invalid duplicates that also fail journal tie-out stay order-invariant.
        let mut inv = clean_input();
        let mut bad_a = inv.roll_forwards[0].clone();
        bad_a.period_credits_minor += 10;
        bad_a.reported_closing_minor -= 10;
        let mut bad_b = inv.roll_forwards[0].clone();
        bad_b.period_credits_minor += 25;
        bad_b.reported_closing_minor -= 25;
        inv.roll_forwards = vec![bad_a, bad_b, inv.roll_forwards[1].clone()];
        let inv_fwd = reconcile_accounting(&inv, &p);
        inv.roll_forwards.reverse();
        let inv_rev = reconcile_accounting(&inv, &p);
        assert_eq!(inv_fwd, inv_rev);
        assert_eq!(
            inv_fwd
                .exception_counts_by_kind
                .get(&K::RollForwardMismatch),
            Some(&2)
        );
        assert_eq!(
            inv_fwd
                .exception_counts_by_kind
                .get(&K::DuplicateRollForward),
            Some(&1)
        );
    }

    #[test]
    fn same_month_distinct_sub_account_is_not_duplicate() {
        let p = NumericalPolicy::default_policy();
        let mut inp = clean_input();
        inp.roll_forwards.push(AccountPeriodRollForward {
            scenario_id: 0,
            block_id: "B".into(),
            month: 1,
            account_code: "30411001".into(),
            sub_account: Some("ren".into()),
            opening_minor: 0,
            period_debits_minor: 0,
            period_credits_minor: 0,
            reported_closing_minor: 0,
        });
        let r = reconcile_accounting(&inp, &p);
        assert!(r.all_passed(), "{:?}", r.exceptions);
    }

    #[test]
    fn inactive_month_carry_passes() {
        let p = NumericalPolicy::default_policy();
        let mut inp = clean_input();
        inp.roll_forwards[1].month = 3;
        let r = reconcile_accounting(&inp, &p);
        assert!(r.all_passed(), "{:?}", r.exceptions);
    }

    #[test]
    fn inactive_month_wrong_opening_fails() {
        let p = NumericalPolicy::default_policy();
        let mut inp = clean_input();
        let prev_close = inp.roll_forwards[0].reported_closing_minor;
        inp.roll_forwards[1].month = 3;
        inp.roll_forwards[1].opening_minor += 50;
        inp.roll_forwards[1].reported_closing_minor += 50;
        let r = reconcile_accounting(&inp, &p);
        assert!(r.acc01_passed && !r.acc02_passed && r.acc03_passed);
        assert_eq!(r.total_exception_count, 1);
        let e = &r.exceptions[0];
        assert_eq!(
            (e.kind, e.month, e.expected_minor, e.actual_minor),
            (
                K::OpeningContinuityMismatch,
                3,
                Some(prev_close),
                Some(prev_close + 50)
            )
        );
    }
}
