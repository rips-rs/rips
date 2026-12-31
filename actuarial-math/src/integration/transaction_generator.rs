//! Transaction Generator
//!
//! Converts projection results into balanced double-entry accounting transactions.

use std::collections::HashMap;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{ActuarialError, ActuarialResult};
use crate::product::{
    CashFlowCategory, CashFlowDirection, CashFlowItem, Counterpart, Emitter, EmitterKind,
    PeriodCashFlows,
};

// ============================================================================
// Generated Transaction Types
// ============================================================================

/// A complete transaction with its journal entries
///
/// This is an intermediate type that can be converted to insurance-core types.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratedTransaction {
    /// Transaction ID
    pub transaction_id: Uuid,
    /// Block ID this transaction belongs to
    pub block_id: Uuid,
    /// Policy ID this transaction belongs to (`None` for block-aggregate transactions)
    pub policy_id: Option<Uuid>,
    /// Optional projection run ID
    pub projection_run_id: Option<Uuid>,
    /// Date within the projection
    pub projection_date: NaiveDate,
    /// Source identifier
    pub source: String,
    /// Human-readable description
    pub description: String,
    /// Journal entries (must balance)
    pub entries: Vec<GeneratedJournalEntry>,
}

impl GeneratedTransaction {
    /// Create a new transaction
    pub fn new(
        block_id: Uuid,
        policy_id: Option<Uuid>,
        projection_date: NaiveDate,
        source: String,
        description: String,
    ) -> Self {
        Self {
            transaction_id: Uuid::new_v4(),
            block_id,
            policy_id,
            projection_run_id: None,
            projection_date,
            source,
            description,
            entries: Vec::new(),
        }
    }

    /// Set projection run ID
    pub fn with_projection_run_id(mut self, id: Uuid) -> Self {
        self.projection_run_id = Some(id);
        self
    }

    /// Add a journal entry
    pub fn add_entry(&mut self, entry: GeneratedJournalEntry) {
        self.entries.push(entry);
    }

    /// Check if entries are balanced
    pub fn is_balanced(&self) -> bool {
        let total_debits: Decimal = self.entries.iter().map(|e| e.debit).sum();
        let total_credits: Decimal = self.entries.iter().map(|e| e.credit).sum();
        total_debits == total_credits
    }

    /// Get the total debit amount
    pub fn total_debits(&self) -> Decimal {
        self.entries.iter().map(|e| e.debit).sum()
    }

    /// Get the total credit amount
    pub fn total_credits(&self) -> Decimal {
        self.entries.iter().map(|e| e.credit).sum()
    }
}

/// A single journal entry in a double-entry transaction
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratedJournalEntry {
    /// Account ID
    pub account_id: Uuid,
    /// Debit amount (positive or zero)
    pub debit: Decimal,
    /// Credit amount (positive or zero)
    pub credit: Decimal,
    /// Optional description
    pub description: Option<String>,
    /// What produced this entry.
    ///
    /// `None` on entries built before this existed, and in fixtures that do not
    /// care. Everything the engine posts carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emitter: Option<Emitter>,
    /// A dimension on the posting: `R4040` + `"coi"` reads as `R4040-001`-style
    /// detail.
    ///
    /// A TAG, never an account code of its own, so it needs no chart row (D-7).
    /// The distinction from [`Self::emitter`] is worth holding onto — the
    /// sub-account says what KIND of thing this is within its account, the
    /// emitter says WHO produced it. Independent axes.
    ///
    /// Roll-up is inherited rather than implemented: `v_run_account_monthly`
    /// keys on `account_code` and does not know the tag exists, so every
    /// existing ledger query returns the same numbers it always did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_account: Option<String>,
}

impl GeneratedJournalEntry {
    /// Stamp this entry with what produced it.
    pub fn from_emitter(mut self, emitter: Emitter) -> Self {
        self.emitter = Some(emitter);
        self
    }

    /// Tag this entry with its sub-account dimension, if it has one.
    pub fn tagged(mut self, sub_account: Option<String>) -> Self {
        self.sub_account = sub_account;
        self
    }

    /// Create a debit entry
    pub fn debit(account_id: Uuid, amount: Decimal, description: Option<String>) -> Self {
        Self {
            account_id,
            debit: amount,
            credit: Decimal::ZERO,
            description,
            emitter: None,
            sub_account: None,
        }
    }

    /// Create a credit entry
    pub fn credit(account_id: Uuid, amount: Decimal, description: Option<String>) -> Self {
        Self {
            account_id,
            debit: Decimal::ZERO,
            credit: amount,
            description,
            emitter: None,
            sub_account: None,
        }
    }
}

// ============================================================================
// Extensible Account Mappings (Product Library)
// ============================================================================

/// Extensible account mappings that map [`CashFlowCategory`] to account UUIDs.
///
/// This is the modern replacement for the removed `AccountMappings`.
/// Categories are mapped dynamically via a `HashMap`, so any product can declare
/// arbitrary output variables and map them to account codes.
/// Where one category posts, and what it posts against.
///
/// The counterpart is part of the mapping because not everything settles
/// against cash. A reserve change posts against the summary-of-operations
/// expense line (SSAP No. 51R ¶35); a charge deducted from account value
/// settles against the policy liability. Those used to be a growing list of
/// named fields on the mappings — `cash_account`, then
/// `reserve_expense_account` — and one named field per exception does not
/// scale past the second exception.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct AccountMapping {
    /// The account this category posts to.
    pub account: Uuid,
    /// The other side. `None` means the default — cash.
    #[serde(default)]
    pub counterpart: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensibleAccountMappings {
    /// Category -> where it posts and what against.
    pub category_accounts: HashMap<CashFlowCategory, AccountMapping>,
    /// The DEFAULT counterpart, used by any mapping that names none.
    ///
    /// Cash is the default rather than the rule: most flows settle against it,
    /// and the ones that do not say so on their own mapping.
    pub cash_account: Uuid,
    /// Categories declared `"unassigned"`: inventoried, understood, posting
    /// nothing — and **declared** rather than absent.
    ///
    /// That distinction is the point. An absent category and an unassigned one
    /// both post nothing, but only one of them is a decision. The generator
    /// warns about the first and stays quiet about the second, so a cash flow
    /// nobody decided about stops being indistinguishable from one somebody
    /// deliberately left out of the ledger.
    #[serde(default)]
    pub unassigned: std::collections::HashSet<CashFlowCategory>,
    /// Where a cash flow goes when its category has no mapping.
    ///
    /// A suspense account is a control account: it is supposed to read zero,
    /// and a non-zero balance is the alert. That is strictly better than a log
    /// line, because a trial balance is read and a log is not, and because the
    /// amount is then IN the ledger rather than missing from it — the run's
    /// output is complete, just not yet classified.
    ///
    /// Both an absent category and an `unassigned` one post here. They still
    /// differ in the only way that matters: the absent one warns, the declared
    /// one does not. So the balance answers "how much is unclassified" and the
    /// log answers "how much has nobody looked at".
    ///
    /// `None` keeps the older behaviour — an unmapped flow posts nothing.
    #[serde(default)]
    pub suspense_account: Option<Uuid>,
    /// The account each NON-cash [`Counterpart`] resolves to.
    ///
    /// `Counterpart::Cash` is deliberately absent: it lives in `cash_account`
    /// above, and storing it twice is how the two come to disagree. Read this
    /// through [`Self::counterpart_account`], which knows that.
    ///
    /// A UL charge settles against the policy liability and a loan against the
    /// loan asset. An unmapped item has no `AccountMapping` to name a
    /// counterpart on, so the counterpart comes from the ITEM — which is
    /// knowable from code even when the account is not.
    #[serde(default)]
    pub counterparts: HashMap<Counterpart, Uuid>,
    /// The sub-account tag for a category, when its item declares one.
    ///
    /// Keyed by category rather than living on `AccountMapping` because the tag
    /// describes the ITEM and does not vary with the account it posts to: a COI
    /// charge is `"coi"` detail whether it lands in `G44450` or in suspense.
    #[serde(default)]
    pub sub_accounts: HashMap<CashFlowCategory, String>,
    /// Memo / statistical accounts, keyed by their `[alm.accounts]` name.
    ///
    /// Kept apart from `category_accounts` because a memo quantity is not a
    /// cash flow and has no category: it is a LEVEL, posted as its monthly
    /// change so the running balance equals the level. Routing it through the
    /// cash-flow machinery would be a category error dressed as reuse.
    #[serde(default)]
    pub memo_accounts: HashMap<String, Uuid>,
    /// The statistical offset every memo posting pairs against.
    ///
    /// `None` disables memo posting entirely. Pairing is what lets a memo entry
    /// balance like any other, so `is_balanced` needs no exception — the
    /// alternative couples the balance rule to a list of accounts it must skip.
    #[serde(default)]
    pub memo_offset: Option<Uuid>,
    /// Per-basis 8-digit `AA-BB-CC-DD` reserve account pairs (`basis_name` ->
    /// `(liability, Some(expense))`) for multi-basis reserve posting (e.g.
    /// `"statutory"` -> `00214000`/`00514050`, `"gaap"` -> `00214001`/`00514051`,
    /// `"tax"` -> `00214002`/`00514052`).
    ///
    /// Distinct bases MUST post to separate `AA-BB-CC-DD` accounts (distinct `DD`
    /// subtypes) rather than sharing one account via `sub_account`, because
    /// `sub_account` values aggregate into the account total (AGENTS.md §7).
    ///
    /// Uses `BTreeMap` for deterministic journal-entry ordering across bases.
    /// When `"statutory"` is absent here, callers fall back to
    /// `category_accounts[CashFlowCategory::ReserveChange]`.
    #[serde(default)]
    pub reserve_basis_accounts: std::collections::BTreeMap<String, AccountMapping>,
}

impl ExtensibleAccountMappings {
    /// Create new extensible mappings.
    pub fn new(cash_account: Uuid) -> Self {
        Self {
            category_accounts: HashMap::new(),
            cash_account,
            unassigned: std::collections::HashSet::new(),
            suspense_account: None,
            counterparts: HashMap::new(),
            sub_accounts: HashMap::new(),
            memo_accounts: HashMap::new(),
            memo_offset: None,
            reserve_basis_accounts: std::collections::BTreeMap::new(),
        }
    }

    /// Map a named reserve valuation basis (e.g. `"statutory"`, `"gaap"`, `"tax"`)
    /// to its own dedicated 8-digit `AA-BB-CC-DD` `(reserve_liability, reserve_expense)`
    /// account pair so bases never aggregate into the same account balance.
    pub fn with_reserve_basis_accounts(
        mut self,
        basis: impl Into<String>,
        liability: Uuid,
        expense: Uuid,
    ) -> Self {
        self.reserve_basis_accounts.insert(
            basis.into(),
            AccountMapping {
                account: liability,
                counterpart: Some(expense),
            },
        );
        self
    }

    /// Name a memo account and the offset it pairs against.
    pub fn with_memo(mut self, key: impl Into<String>, account: Uuid, offset: Uuid) -> Self {
        self.memo_accounts.insert(key.into(), account);
        self.memo_offset = Some(offset);
        self
    }

    /// Tag a category with its sub-account dimension.
    pub fn with_sub_account(
        mut self,
        category: CashFlowCategory,
        sub_account: impl Into<String>,
    ) -> Self {
        self.sub_accounts.insert(category, sub_account.into());
        self
    }

    /// The sub-account tag for a category, if its item declares one.
    pub fn sub_account_for(&self, category: &CashFlowCategory) -> Option<&str> {
        self.sub_accounts.get(category).map(String::as_str)
    }

    /// Name the account a [`Counterpart`] resolves to.
    ///
    /// `Cash` writes `cash_account` rather than a map entry, so the two can
    /// never disagree.
    pub fn with_counterpart(mut self, which: Counterpart, account_id: Uuid) -> Self {
        match which {
            Counterpart::Cash => self.cash_account = account_id,
            other => {
                self.counterparts.insert(other, account_id);
            }
        }
        self
    }

    /// The account a [`Counterpart`] resolves to, if one is declared.
    ///
    /// `Cash` always resolves — it is `cash_account`, which every mappings
    /// value has. The other two are declared in `[alm.accounts]`; absent, an
    /// item that settles against them has no known other side, and the caller
    /// decides what to do about that rather than being handed cash.
    pub fn counterpart_account(&self, which: Counterpart) -> Option<Uuid> {
        match which {
            Counterpart::Cash => Some(self.cash_account),
            other => self.counterparts.get(&other).copied(),
        }
    }

    /// Send every unmapped cash flow to a suspense account instead of nowhere.
    pub fn with_suspense(mut self, account_id: Uuid) -> Self {
        self.suspense_account = Some(account_id);
        self
    }

    /// Declare a category as deliberately having no ledger home.
    pub fn with_unassigned(mut self, category: CashFlowCategory) -> Self {
        self.unassigned.insert(category);
        self
    }

    /// Whether this category was declared `"unassigned"` rather than forgotten.
    pub fn is_unassigned(&self, category: &CashFlowCategory) -> bool {
        self.unassigned.contains(category)
    }

    /// Map a category to an account, settling against the default (cash).
    pub fn with_mapping(mut self, category: CashFlowCategory, account_id: Uuid) -> Self {
        self.category_accounts.insert(
            category,
            AccountMapping {
                account: account_id,
                counterpart: None,
            },
        );
        self
    }

    /// Map a category to an account, settling against something other than cash.
    pub fn with_mapping_against(
        mut self,
        category: CashFlowCategory,
        account_id: Uuid,
        counterpart: Uuid,
    ) -> Self {
        self.category_accounts.insert(
            category,
            AccountMapping {
                account: account_id,
                counterpart: Some(counterpart),
            },
        );
        self
    }

    /// The full mapping for a category.
    pub fn mapping_for(&self, category: &CashFlowCategory) -> Option<AccountMapping> {
        self.category_accounts.get(category).copied()
    }

    /// Look up the account UUID for a given category.
    pub fn account_for(&self, category: &CashFlowCategory) -> Option<Uuid> {
        self.category_accounts.get(category).map(|m| m.account)
    }

    /// What a category settles against, in order of authority:
    ///
    /// 1. the counterpart stated on its own mapping — an explicit override
    /// 2. the counterpart its ITEM settles against, when the category is one
    /// 3. cash
    ///
    /// Step 2 is the one that is easy to leave out, and leaving it out is
    /// silent: a mapped `coi_charge` would settle against cash, so booking it
    /// to a revenue account would ALSO record a payment that never happened.
    /// Measured, before this: mapping COI and expense charges to `G44450` /
    /// `G44470` inflated cash by 1,438,352.93 on the portfolio config, exactly
    /// their combined total, while the policy liability lost the same amount.
    ///
    /// The counterpart is a property of the quantity, not of the account it
    /// posts to (D-2: *"`counterpart` defaults to the item's own and is stated
    /// only to override"*). Mapping an item somewhere new must not change what
    /// it settles against.
    pub fn counterpart_for(&self, category: &CashFlowCategory) -> Uuid {
        if let Some(stated) = self
            .category_accounts
            .get(category)
            .and_then(|m| m.counterpart)
        {
            return stated;
        }
        crate::product::ProjectionItem::from_category(category)
            .and_then(|item| self.counterpart_account(item.default_counterpart()))
            .unwrap_or(self.cash_account)
    }
}

// ============================================================================
// Generic Transaction Generation (Product Library)
// ============================================================================

/// Generate transactions from standardized period cash flows.
///
/// This is the product-library replacement for the product-specific
/// `generate_fixed_transactions` and `generate_flexible_transactions`.
/// It works with any product that yields [`PeriodCashFlows`].
///
/// For each period, creates a balanced double-entry transaction:
/// - Income categories (e.g., PremiumReceived): DR Cash, CR Category account
/// - Outgo categories (e.g., DeathClaim): DR Category account, CR Cash
/// - Reserve movements (`ReserveChange`, the ceded reserve credit): the
///   reserve account against the reserve-expense account, never cash — see
///   [`reserve_movement_entries`]
///
/// A category with no mapping posts to the suspense account when one is
/// declared ([`ExtensibleAccountMappings::suspense_account`]) and posts nothing
/// when one is not. Either way it warns, unless it was declared `unassigned`.
pub fn generate_transactions_from_cash_flows(
    block_id: Uuid,
    policy_id: Option<Uuid>,
    cash_flows: &[PeriodCashFlows],
    mappings: &ExtensibleAccountMappings,
    source: &str,
    projection_run_id: Option<Uuid>,
) -> ActuarialResult<Vec<GeneratedTransaction>> {
    if cash_flows.is_empty() {
        return Ok(Vec::new());
    }
    let mut transactions = Vec::with_capacity(cash_flows.len());
    // Hoist the fallback emitter once per policy/block call rather than
    // re-formatting UUIDs into fresh heap Strings on every cash-flow item.
    // What produced this flow: what the item says, else the policy (when
    // present) or the named ALM block (for block-aggregate postings).
    let default_emitter = match policy_id {
        Some(id) => Emitter::new(EmitterKind::Policy, id.to_string()),
        None => Emitter::new(EmitterKind::AlmBlock, block_id.to_string()),
    };

    for period in cash_flows {
        // Finiteness pre-pass (REQ-104): NaN fails EVERY comparison, so a
        // non-finite amount would otherwise slip through both the
        // has_cash_flows() screen (NaN periods look empty) and the magnitude
        // skip below (NaN never reads as small) — or, before this check,
        // silently become $0 at Decimal conversion.
        if let Some(bad) = period.items.iter().find(|i| !i.amount.is_finite()) {
            return Err(ActuarialError::Validation(format!(
                "non-finite cash flow amount ({}) for category {:?} \
                 (policy {:?}, block {}, period {})",
                bad.amount, bad.category, policy_id, block_id, period.period_number
            )));
        }

        if !period.has_cash_flows() {
            continue;
        }

        let mut txn = GeneratedTransaction::new(
            block_id,
            policy_id,
            period.projection_date,
            source.to_string(),
            format!("Period {} projection", period.period_number),
        );
        txn.entries.reserve(period.items.len() * 2);

        if let Some(run_id) = projection_run_id {
            txn = txn.with_projection_run_id(run_id);
        }

        let mut has_entries = false;

        for item in &period.items {
            if item.amount.abs() < 1e-10 {
                continue;
            }

            // Single HashMap lookup returns both the target account and any
            // explicit counterpart override (avoiding 2–3 probes per item).
            let mapping = mappings.mapping_for(&item.category);
            let mut unclassified = false;
            let account_id = match mapping {
                Some(m) => m.account,
                None => {
                    if !mappings.is_unassigned(&item.category) {
                        warn_unmapped_category(&item.category, mappings.suspense_account.is_some());
                    }
                    match mappings.suspense_account {
                        Some(suspense) => {
                            unclassified = true;
                            suspense
                        }
                        None => continue,
                    }
                }
            };

            if item.category.is_reserve_movement() && !unclassified {
                let [dr, cr] = reserve_movement_entries(
                    item,
                    account_id,
                    mapping.and_then(|m| m.counterpart),
                    policy_id,
                    block_id,
                    period.period_number,
                )?;
                let emitter = item.emitter.as_ref().unwrap_or(&default_emitter);
                let tag = mappings.sub_account_for(&item.category);
                txn.add_entry(
                    dr.from_emitter(emitter.clone())
                        .tagged(tag.map(str::to_owned)),
                );
                txn.add_entry(
                    cr.from_emitter(emitter.clone())
                        .tagged(tag.map(str::to_owned)),
                );
                has_entries = true;
                continue;
            }

            // A non-finite cash flow must fail the run, not silently post $0
            // (Decimal::from_f64 returns None for NaN/Inf, which the previous
            // code mapped to ZERO). See spec/numerical-hardening/ REQ-104.
            let amount = f64_to_decimal(item.amount).ok_or_else(|| {
                ActuarialError::Validation(format!(
                    "non-finite cash flow amount ({}) for category {:?} \
                     (policy {:?}, block {}, period {})",
                    item.amount, item.category, policy_id, block_id, period.period_number
                ))
            })?;
            let category_name = item.category.as_str();

            // Resolve `ProjectionItem` at most once per item (used for both
            // posting direction and default counterpart).
            let proj_item = crate::product::ProjectionItem::from_category(&item.category);

            let is_income = item
                .direction
                .as_ref()
                .map(|d| matches!(d, crate::product::CashFlowDirection::Income))
                .unwrap_or_else(|| match proj_item {
                    Some(p) => matches!(
                        p.posting_direction(),
                        crate::product::CashFlowDirection::Income
                    ),
                    None => item.category.is_income(),
                });

            let counterpart = if unclassified {
                counterpart_for_proj_item(proj_item, mappings).ok_or_else(|| {
                    ActuarialError::Validation(format!(
                        "category {:?} has no account mapping and settles against a \
                         counterpart with no account declared (policy {:?}, block {}, \
                         period {}); declare `policy_liability` / `policy_loan` in \
                         [alm.accounts] — it must not post against cash",
                        item.category, policy_id, block_id, period.period_number
                    ))
                })?
            } else {
                mapping
                    .and_then(|m| m.counterpart)
                    .or_else(|| counterpart_for_proj_item(proj_item, mappings))
                    .ok_or_else(|| {
                        ActuarialError::Validation(format!(
                            "category {:?} is mapped but settles against a counterpart with \
                             no account declared (policy {:?}, block {}, period {}); declare \
                             it on the mapping — it must not post against cash",
                            item.category, policy_id, block_id, period.period_number
                        ))
                    })?
            };

            let emitter = item.emitter.as_ref().unwrap_or(&default_emitter);
            let tag = mappings.sub_account_for(&item.category);

            if is_income {
                // Income: DR counterpart, CR category
                txn.add_entry(
                    GeneratedJournalEntry::debit(
                        counterpart,
                        amount,
                        Some(format!("{} received", category_name)),
                    )
                    .from_emitter(emitter.clone())
                    .tagged(tag.map(str::to_owned)),
                );
                txn.add_entry(
                    GeneratedJournalEntry::credit(
                        account_id,
                        amount,
                        Some(format!("{} income", category_name)),
                    )
                    .from_emitter(emitter.clone())
                    .tagged(tag.map(str::to_owned)),
                );
            } else {
                // Outgo: DR category, CR counterpart
                txn.add_entry(
                    GeneratedJournalEntry::debit(
                        account_id,
                        amount,
                        Some(format!("{} paid", category_name)),
                    )
                    .from_emitter(emitter.clone())
                    .tagged(tag.map(str::to_owned)),
                );
                txn.add_entry(
                    GeneratedJournalEntry::credit(
                        counterpart,
                        amount,
                        Some(format!("Cash disbursement - {}", category_name)),
                    )
                    .from_emitter(emitter.clone())
                    .tagged(tag.map(str::to_owned)),
                );
            }

            has_entries = true;
        }

        if has_entries {
            debug_assert!(txn.is_balanced(), "Transaction should be balanced");
            transactions.push(txn);
        }
    }

    Ok(transactions)
}

/// Resolve the default counterpart for a pre-looked-up `ProjectionItem`,
/// falling back to `mappings.cash_account` for non-item categories.
#[inline]
fn counterpart_for_proj_item(
    item: Option<crate::product::ProjectionItem>,
    mappings: &ExtensibleAccountMappings,
) -> Option<Uuid> {
    let Some(item) = item else {
        return Some(mappings.cash_account);
    };
    mappings.counterpart_account(item.default_counterpart())
}

/// Warn once per category per process that a cash flow reached the generator
/// with nowhere to post.
///
/// Once, because this fires per policy-month: a per-occurrence warning on a
/// 100k-policy run would be noise nobody reads, which is the same as silence.
fn warn_unmapped_category(category: &CashFlowCategory, to_suspense: bool) {
    use std::collections::HashSet;
    use std::sync::{LazyLock, Mutex};
    static WARNED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

    let key = category.to_string();
    if let Ok(mut seen) = WARNED.lock()
        && seen.insert(key.clone())
    {
        let fate = if to_suspense {
            "it posts to suspense, where a non-zero balance is the reminder"
        } else {
            "it posts nowhere"
        };
        tracing::warn!(
            target: "account_mapping",
            category = %key,
            to_suspense,
            "cash flow has no account mapping and is not declared unassigned; \
             {fate}. Map it, or say `unassigned` to record that it \
             deliberately has no ledger home."
        );
    }
}

/// Journal entries for a reserve movement.
///
/// Statutory accounting reflects the period change in policy reserves in the
/// summary of operations (SSAP No. 51R ¶35), and takes a ceded reserve credit
/// as a reduction of reserves rather than as an asset (SSAP No. 61R ¶37).
/// Neither is a cash flow, so the reserve account moves against the
/// reserve-expense account:
///
/// - direct increase (`Outgo`, the default for `ReserveChange`, amount ≥ 0):
///   DR reserve expense / CR reserve liability
/// - ceded credit (`Income`, amount ≥ 0): DR reserve credit / CR reserve
///   expense — the mirror of the direct entry
/// - a negative amount reverses the entry, so a reserve release is
///   DR reserve liability / CR reserve expense
fn reserve_movement_entries(
    item: &CashFlowItem,
    reserve_account: Uuid,
    stated_counterpart: Option<Uuid>,
    policy_id: Option<Uuid>,
    block_id: Uuid,
    period_number: u32,
) -> ActuarialResult<[GeneratedJournalEntry; 2]> {
    // The counterpart comes from the category's own mapping. A reserve change
    // is not a cash flow — statutory accounting takes it to the summary of
    // operations (SSAP No. 51R ¶35) — so falling back to cash would be wrong,
    // and is refused rather than done.
    let expense_account = stated_counterpart.ok_or_else(|| {
        ActuarialError::Validation(format!(
            "category {:?} is a reserve movement but its mapping names no counterpart \
             (policy {:?}, block {}, period {}); a reserve change cannot post against cash",
            item.category, policy_id, block_id, period_number
        ))
    })?;
    let amount = f64_to_decimal(item.amount.abs()).ok_or_else(|| {
        ActuarialError::Validation(format!(
            "non-finite cash flow amount ({}) for category {:?} \
             (policy {:?}, block {}, period {})",
            item.amount, item.category, policy_id, block_id, period_number
        ))
    })?;
    let name = item.category.as_str();

    let credit_to_operations = matches!(item.direction, Some(CashFlowDirection::Income));
    let charge = credit_to_operations == (item.amount < 0.0);

    Ok(if charge {
        [
            GeneratedJournalEntry::debit(
                expense_account,
                amount,
                Some(format!("{name} - increase in reserves")),
            ),
            GeneratedJournalEntry::credit(reserve_account, amount, Some(name.to_owned())),
        ]
    } else {
        [
            GeneratedJournalEntry::debit(reserve_account, amount, Some(name.to_owned())),
            GeneratedJournalEntry::credit(
                expense_account,
                amount,
                Some(format!("{name} - release of reserves")),
            ),
        ]
    })
}

// ============================================================================
// Helper Functions
// ============================================================================

/// Convert f64 to Decimal with rounding to 2 decimal places.
/// `None` for non-finite input (NaN/Inf) — callers must surface that as an
/// error rather than posting a zero amount.
pub fn f64_to_decimal(value: f64) -> Option<Decimal> {
    Decimal::from_f64(value).map(|d| d.round_dp(2))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ-104 (spec/numerical-hardening): a NaN cash flow must fail transaction
    /// generation with a descriptive error — never silently post $0.
    #[test]
    fn non_finite_cash_flow_errors_instead_of_posting_zero() {
        let category = CashFlowCategory::PremiumReceived;
        let mappings = ExtensibleAccountMappings::new(Uuid::new_v4())
            .with_mapping(category.clone(), Uuid::new_v4());

        let mut period = PeriodCashFlows::new(1, NaiveDate::from_ymd_opt(2024, 1, 1).unwrap());
        period.add(category, f64::NAN);

        let result = generate_transactions_from_cash_flows(
            Uuid::new_v4(),
            None,
            &[period],
            &mappings,
            "test",
            None,
        );
        let err = result.expect_err("NaN cash flow must error");
        assert!(
            err.to_string().contains("non-finite"),
            "error should name the cause: {err}"
        );
    }

    fn reserve_mappings(reserve: Uuid, expense: Option<Uuid>) -> ExtensibleAccountMappings {
        let mut m = ExtensibleAccountMappings::new(Uuid::new_v4())
            .with_mapping(CashFlowCategory::ReserveChange, reserve)
            .with_mapping(
                CashFlowCategory::Custom(CashFlowCategory::CEDED_RESERVE_CHANGE.into()),
                reserve,
            );
        // The counterpart rides each reserve-moving mapping.
        if let Some(expense) = expense {
            m = m
                .with_mapping_against(CashFlowCategory::ReserveChange, reserve, expense)
                .with_mapping_against(
                    CashFlowCategory::Custom(CashFlowCategory::CEDED_RESERVE_CHANGE.into()),
                    reserve,
                    expense,
                );
        }
        m
    }

    fn generate_one(
        period: PeriodCashFlows,
        mappings: &ExtensibleAccountMappings,
    ) -> ActuarialResult<Vec<GeneratedTransaction>> {
        generate_transactions_from_cash_flows(
            Uuid::new_v4(),
            None,
            &[period],
            mappings,
            "test",
            None,
        )
    }

    /// SSAP No. 51R ¶35: the change in reserves is a summary-of-operations
    /// item, not a cash flow. A reserve increase is DR reserve expense /
    /// CR reserve liability; cash never appears.
    #[test]
    fn reserve_increase_posts_expense_against_liability_not_cash() {
        let (reserve, expense) = (Uuid::new_v4(), Uuid::new_v4());
        let mappings = reserve_mappings(reserve, Some(expense));
        let mut period = PeriodCashFlows::new(1, NaiveDate::from_ymd_opt(2024, 1, 1).unwrap());
        period.add(CashFlowCategory::ReserveChange, 1234.5);

        let txns = generate_one(period, &mappings).unwrap();
        let entries = &txns[0].entries;
        assert_eq!(entries.len(), 2);
        assert!(txns[0].is_balanced());
        assert!(
            entries
                .iter()
                .all(|e| e.account_id != mappings.cash_account)
        );
        assert_eq!(entries[0].account_id, expense);
        assert_eq!(entries[0].debit, Decimal::new(12345, 1));
        assert_eq!(entries[1].account_id, reserve);
        assert_eq!(entries[1].credit, Decimal::new(12345, 1));
    }

    #[test]
    fn reserve_release_reverses_the_entry() {
        let (reserve, expense) = (Uuid::new_v4(), Uuid::new_v4());
        let mappings = reserve_mappings(reserve, Some(expense));
        let mut period = PeriodCashFlows::new(1, NaiveDate::from_ymd_opt(2024, 1, 1).unwrap());
        period.add(CashFlowCategory::ReserveChange, -200.0);

        let txns = generate_one(period, &mappings).unwrap();
        let entries = &txns[0].entries;
        assert_eq!(entries[0].account_id, reserve);
        assert_eq!(entries[0].debit, Decimal::from(200));
        assert_eq!(entries[1].account_id, expense);
        assert_eq!(entries[1].credit, Decimal::from(200));
    }

    /// SSAP No. 61R ¶37: the cedant's reserve credit reduces its reserves.
    /// The ceded category arrives as `Income` and mirrors the direct entry.
    #[test]
    fn ceded_reserve_credit_posts_against_reserve_expense() {
        let (credit_acct, expense) = (Uuid::new_v4(), Uuid::new_v4());
        let mappings = reserve_mappings(credit_acct, Some(expense));
        let mut period = PeriodCashFlows::new(1, NaiveDate::from_ymd_opt(2024, 1, 1).unwrap());
        period.items.push(CashFlowItem::with_direction(
            CashFlowCategory::Custom(CashFlowCategory::CEDED_RESERVE_CHANGE.into()),
            500.0,
            CashFlowDirection::Income,
        ));

        let txns = generate_one(period, &mappings).unwrap();
        let entries = &txns[0].entries;
        assert!(
            entries
                .iter()
                .all(|e| e.account_id != mappings.cash_account)
        );
        assert_eq!(entries[0].account_id, credit_acct);
        assert_eq!(entries[0].debit, Decimal::from(500));
        assert_eq!(entries[1].account_id, expense);
        assert_eq!(entries[1].credit, Decimal::from(500));
    }

    #[test]
    fn reserve_movement_without_reserve_expense_account_errors() {
        let mappings = reserve_mappings(Uuid::new_v4(), None);
        let mut period = PeriodCashFlows::new(1, NaiveDate::from_ymd_opt(2024, 1, 1).unwrap());
        period.add(CashFlowCategory::ReserveChange, 10.0);

        let err = generate_one(period, &mappings).expect_err("must not post against cash");
        assert!(
            err.to_string().contains("cannot post against cash"),
            "error should name the cause: {err}"
        );
    }

    #[test]
    fn test_generated_transaction_balance() {
        let mut txn = GeneratedTransaction::new(
            Uuid::new_v4(),
            Some(Uuid::new_v4()),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            "test".to_string(),
            "Test transaction".to_string(),
        );

        let amount = Decimal::from(100);
        txn.add_entry(GeneratedJournalEntry::debit(Uuid::new_v4(), amount, None));
        txn.add_entry(GeneratedJournalEntry::credit(Uuid::new_v4(), amount, None));

        assert!(txn.is_balanced());
        assert_eq!(txn.total_debits(), amount);
        assert_eq!(txn.total_credits(), amount);
    }

    #[test]
    fn test_generated_transaction_unbalanced() {
        let mut txn = GeneratedTransaction::new(
            Uuid::new_v4(),
            Some(Uuid::new_v4()),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            "test".to_string(),
            "Test transaction".to_string(),
        );

        txn.add_entry(GeneratedJournalEntry::debit(
            Uuid::new_v4(),
            Decimal::from(100),
            None,
        ));
        txn.add_entry(GeneratedJournalEntry::credit(
            Uuid::new_v4(),
            Decimal::from(50),
            None,
        ));

        assert!(!txn.is_balanced());
    }

    #[test]
    fn test_f64_to_decimal() {
        let d = f64_to_decimal(1234.5678);
        assert_eq!(d, Some(Decimal::from_str_exact("1234.57").unwrap()));

        let d_zero = f64_to_decimal(0.0);
        assert_eq!(d_zero, Some(Decimal::ZERO));

        // Non-finite input must be None (surfaced as an error by callers),
        // never a silent zero. REQ-104.
        assert_eq!(f64_to_decimal(f64::NAN), None);
        assert_eq!(f64_to_decimal(f64::INFINITY), None);
        assert_eq!(f64_to_decimal(f64::NEG_INFINITY), None);
    }

    #[test]
    fn test_add_years_to_date() {
        use crate::product::add_years_to_date;
        let date = NaiveDate::from_ymd_opt(2024, 6, 15).unwrap();
        let result = add_years_to_date(date, 5);
        assert_eq!(result, NaiveDate::from_ymd_opt(2029, 6, 15).unwrap());
    }

    #[test]
    fn test_add_months_to_date() {
        use crate::product::add_months_to_date;
        let date = NaiveDate::from_ymd_opt(2024, 1, 15).unwrap();

        // Add 3 months
        let result = add_months_to_date(date, 3);
        assert_eq!(result, NaiveDate::from_ymd_opt(2024, 4, 15).unwrap());

        // Add 14 months (crosses year)
        let result = add_months_to_date(date, 14);
        assert_eq!(result, NaiveDate::from_ymd_opt(2025, 3, 15).unwrap());
    }
}

/// The counterpart belongs to the mapping, and `unassigned` is a decision.
#[cfg(test)]
mod counterpart_tests {
    use super::*;

    fn ids() -> (Uuid, Uuid, Uuid, Uuid) {
        (
            Uuid::from_u128(1), // cash
            Uuid::from_u128(2), // premium revenue
            Uuid::from_u128(3), // reserve liability
            Uuid::from_u128(4), // reserve expense
        )
    }

    /// Most flows take the default. Cash is the default, not the rule.
    #[test]
    fn a_mapping_without_a_counterpart_settles_against_cash() {
        let (cash, premium, _, _) = ids();
        let m = ExtensibleAccountMappings::new(cash)
            .with_mapping(CashFlowCategory::PremiumReceived, premium);
        assert_eq!(m.counterpart_for(&CashFlowCategory::PremiumReceived), cash);
        assert_eq!(
            m.account_for(&CashFlowCategory::PremiumReceived),
            Some(premium)
        );
    }

    /// And a reserve movement does not — which is the whole reason the
    /// counterpart moved onto the mapping. It used to be a named field, and
    /// one named field per exception does not survive the second exception.
    #[test]
    fn a_reserve_movement_settles_against_its_own_counterpart_never_cash() {
        let (cash, _, reserve, expense) = ids();
        let m = ExtensibleAccountMappings::new(cash).with_mapping_against(
            CashFlowCategory::ReserveChange,
            reserve,
            expense,
        );
        assert_eq!(
            m.counterpart_for(&CashFlowCategory::ReserveChange),
            expense,
            "SSAP No. 51R ¶35: a reserve change goes to the summary of operations"
        );
        assert_ne!(m.counterpart_for(&CashFlowCategory::ReserveChange), cash);
    }

    /// A reserve movement whose mapping names no counterpart is refused rather
    /// than falling back to cash. Posting a reserve change against cash would
    /// be wrong and would balance, which is the dangerous combination.
    #[test]
    fn a_reserve_movement_without_a_counterpart_is_refused() {
        let (cash, _, reserve, _) = ids();
        let mappings = ExtensibleAccountMappings::new(cash)
            .with_mapping(CashFlowCategory::ReserveChange, reserve);
        let period = PeriodCashFlows::new(1, chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
        let mut period = period;
        period.add(CashFlowCategory::ReserveChange, 1_000.0);

        let err = generate_transactions_from_cash_flows(
            Uuid::nil(),
            None,
            &[period],
            &mappings,
            "test",
            None,
        )
        .expect_err("must refuse rather than post against cash");
        assert!(format!("{err}").contains("counterpart"));
    }

    /// `unassigned` posts nothing and says nothing — it is a decision.
    #[test]
    fn an_unassigned_category_is_quiet() {
        let (cash, _, _, _) = ids();
        let m = ExtensibleAccountMappings::new(cash)
            .with_unassigned(CashFlowCategory::Custom("coi_charge".into()));
        assert!(m.is_unassigned(&CashFlowCategory::Custom("coi_charge".into())));
        assert_eq!(
            m.account_for(&CashFlowCategory::Custom("coi_charge".into())),
            None
        );
    }

    /// A category nobody mentioned is NOT the same thing, and the generator
    /// tells the difference. Both post nothing; only one was decided.
    #[test]
    fn an_absent_category_is_not_an_unassigned_one() {
        let (cash, _, _, _) = ids();
        let m = ExtensibleAccountMappings::new(cash);
        assert!(!m.is_unassigned(&CashFlowCategory::Custom("coi_charge".into())));
    }

    /// Neither an unassigned nor an absent category produces entries — the
    /// difference is in what gets said, not in what gets posted.
    #[test]
    fn neither_unassigned_nor_absent_posts_anything() {
        let (cash, premium, _, _) = ids();
        let m = ExtensibleAccountMappings::new(cash)
            .with_mapping(CashFlowCategory::PremiumReceived, premium)
            .with_unassigned(CashFlowCategory::Custom("coi_charge".into()));

        let mut period =
            PeriodCashFlows::new(1, chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
        period.add(CashFlowCategory::PremiumReceived, 500.0);
        period.add(CashFlowCategory::Custom("coi_charge".into()), 40.0);
        period.add(CashFlowCategory::Custom("never_mentioned".into()), 7.0);

        let txns =
            generate_transactions_from_cash_flows(Uuid::nil(), None, &[period], &m, "test", None)
                .expect("generates");

        let entries: usize = txns.iter().map(|t| t.entries.len()).sum();
        assert_eq!(entries, 2, "only the premium posts: one debit, one credit");
    }
}

/// The sub-account dimension: detail under an account, not an account.
#[cfg(test)]
mod sub_account_tests {
    use super::*;

    const CASH: Uuid = Uuid::from_u128(1);
    const REVENUE: Uuid = Uuid::from_u128(44450);

    fn coi() -> CashFlowCategory {
        CashFlowCategory::Custom("coi_charge".into())
    }

    fn generate(m: &ExtensibleAccountMappings, amount: f64) -> Vec<GeneratedTransaction> {
        let mut period =
            PeriodCashFlows::new(1, chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
        period.add(coi(), amount);
        generate_transactions_from_cash_flows(Uuid::nil(), None, &[period], m, "test", None)
            .expect("generates")
    }

    fn mapped() -> ExtensibleAccountMappings {
        ExtensibleAccountMappings::new(CASH)
            .with_counterpart(Counterpart::PolicyLiability, Uuid::from_u128(2060))
            .with_mapping(coi(), REVENUE)
    }

    /// Both legs carry the tag, so a `GROUP BY account_code, sub_account`
    /// decomposes the parent without leaving an untagged remainder.
    #[test]
    fn both_legs_carry_the_tag() {
        let m = mapped().with_sub_account(coi(), "coi");
        let txns = generate(&m, 40.0);
        let entries: Vec<_> = txns.iter().flat_map(|t| t.entries.iter()).collect();

        assert_eq!(entries.len(), 2);
        assert!(
            entries
                .iter()
                .all(|e| e.sub_account.as_deref() == Some("coi")),
            "a one-sided tag would leave the decomposition unbalanced"
        );
    }

    /// An untagged category posts exactly as before — the dimension is
    /// optional, and most postings will never carry one.
    #[test]
    fn an_untagged_category_is_unchanged() {
        let txns = generate(&mapped(), 40.0);
        assert!(
            txns.iter()
                .flat_map(|t| t.entries.iter())
                .all(|e| e.sub_account.is_none())
        );
    }

    /// The tag does not touch the account. This is the D-7 line: a sub-account
    /// is detail UNDER an account, never an account of its own, so it can carry
    /// no chart row and no accounting treatment.
    #[test]
    fn the_tag_does_not_change_where_the_money_goes() {
        let untagged = generate(&mapped(), 40.0);
        let tagged = generate(&mapped().with_sub_account(coi(), "coi"), 40.0);

        let accounts = |txns: &[GeneratedTransaction]| -> Vec<(Uuid, Decimal, Decimal)> {
            let mut v: Vec<_> = txns
                .iter()
                .flat_map(|t| t.entries.iter())
                .map(|e| (e.account_id, e.debit, e.credit))
                .collect();
            v.sort_by_key(|(id, _, _)| *id);
            v
        };

        assert_eq!(
            accounts(&untagged),
            accounts(&tagged),
            "tagging must move no money and change no account"
        );
    }

    /// The tag follows the ITEM, not the account: a COI charge is `coi` detail
    /// whether it reaches a revenue account or falls into suspense.
    #[test]
    fn the_tag_survives_the_item_being_unmapped() {
        let suspense = Uuid::from_u128(1090);
        let m = ExtensibleAccountMappings::new(CASH)
            .with_counterpart(Counterpart::PolicyLiability, Uuid::from_u128(2060))
            .with_suspense(suspense)
            .with_sub_account(coi(), "coi");

        let txns = generate(&m, 40.0);
        assert!(
            txns.iter()
                .flat_map(|t| t.entries.iter())
                .any(|e| e.account_id == suspense && e.sub_account.as_deref() == Some("coi")),
            "an unmapped charge still knows what kind of charge it is"
        );
    }
}

/// What produced a posting, recorded rather than encoded in a string.
#[cfg(test)]
mod emitter_tests {
    use super::*;

    const CASH: Uuid = Uuid::from_u128(1);
    const PREMIUM: Uuid = Uuid::from_u128(2);

    fn period(items: Vec<CashFlowItem>) -> PeriodCashFlows {
        let mut p = PeriodCashFlows::new(1, chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
        p.items = items;
        p
    }

    fn generate(
        policy: Option<Uuid>,
        block: Uuid,
        items: Vec<CashFlowItem>,
    ) -> Vec<GeneratedTransaction> {
        let m = ExtensibleAccountMappings::new(CASH)
            .with_mapping(CashFlowCategory::PremiumReceived, PREMIUM);
        generate_transactions_from_cash_flows(block, policy, &[period(items)], &m, "test", None)
            .expect("generates")
    }

    fn emitters(txns: &[GeneratedTransaction]) -> Vec<String> {
        let mut v: Vec<String> = txns
            .iter()
            .flat_map(|t| t.entries.iter())
            .filter_map(|e| e.emitter.as_ref().map(|em| em.to_string()))
            .collect();
        v.sort();
        v.dedup();
        v
    }

    /// The fix for a degenerate field. A block-aggregate posting has no policy,
    /// and every one of them carried the nil UUID while the block it belonged
    /// to reached the ledger only inside `source`. Now the absence of a policy
    /// is a positive statement: the emitter is the BLOCK, named.
    #[test]
    fn a_block_aggregate_posting_names_its_block() {
        let block = Uuid::from_u128(77);
        let txns = generate(
            None,
            block,
            vec![CashFlowItem::new(CashFlowCategory::PremiumReceived, 500.0)],
        );
        assert_eq!(emitters(&txns), vec![format!("alm_block:{block}")]);
    }

    /// And a per-policy posting names the policy.
    #[test]
    fn a_per_policy_posting_names_the_policy() {
        let policy = Uuid::from_u128(42);
        let txns = generate(
            Some(policy),
            Uuid::from_u128(77),
            vec![CashFlowItem::new(CashFlowCategory::PremiumReceived, 500.0)],
        );
        assert_eq!(emitters(&txns), vec![format!("policy:{policy}")]);
    }

    /// The reason the emitter is on the ITEM and not the transaction: one
    /// block-month transaction mixes them. Company overhead shares a
    /// transaction with the policy march's own entries, and a transaction-level
    /// field could not tell them apart.
    #[test]
    fn one_transaction_can_carry_more_than_one_emitter() {
        let block = Uuid::from_u128(77);
        let txns = generate(
            None,
            block,
            vec![
                CashFlowItem::new(CashFlowCategory::PremiumReceived, 500.0),
                CashFlowItem::new(CashFlowCategory::PremiumReceived, 30.0)
                    .from_emitter(Emitter::new(EmitterKind::BlockAdjustment, "block_overhead")),
            ],
        );
        assert_eq!(txns.len(), 1, "one transaction");
        assert_eq!(
            emitters(&txns),
            vec![
                format!("alm_block:{block}"),
                "block_adjustment:block_overhead".to_string()
            ]
        );
    }

    /// An item that states its origin keeps it; the transaction's is only a
    /// fallback.
    #[test]
    fn a_stated_emitter_wins_over_the_transactions() {
        let txns = generate(
            Some(Uuid::from_u128(42)),
            Uuid::from_u128(77),
            vec![
                CashFlowItem::new(CashFlowCategory::PremiumReceived, 500.0)
                    .from_emitter(Emitter::new(EmitterKind::AssetModel, "realized_gains")),
            ],
        );
        assert_eq!(emitters(&txns), vec!["asset_model:realized_gains"]);
    }

    /// Both legs of a posting carry it, so grouping by emitter balances.
    #[test]
    fn both_legs_carry_the_emitter() {
        let txns = generate(
            None,
            Uuid::from_u128(77),
            vec![CashFlowItem::new(CashFlowCategory::PremiumReceived, 500.0)],
        );
        let entries: Vec<_> = txns.iter().flat_map(|t| t.entries.iter()).collect();
        assert_eq!(entries.len(), 2);
        assert!(
            entries.iter().all(|e| e.emitter.is_some()),
            "a one-sided emitter would make grouping by it unbalanced"
        );
    }
}

/// `cash_account` became one counterpart of three, and the other two must not
/// silently become cash.
#[cfg(test)]
mod counterpart_accounts {
    use super::*;

    const CASH: Uuid = Uuid::from_u128(1);
    const LIABILITY: Uuid = Uuid::from_u128(2040);
    const LOAN: Uuid = Uuid::from_u128(1060);

    /// One source of truth. `Cash` reads `cash_account` rather than a map
    /// entry, so the field and the map cannot drift apart.
    #[test]
    fn cash_resolves_from_the_cash_account_field() {
        let m = ExtensibleAccountMappings::new(CASH);
        assert_eq!(m.counterpart_account(Counterpart::Cash), Some(CASH));
        assert!(
            !m.counterparts.contains_key(&Counterpart::Cash),
            "Cash must not also live in the map"
        );
    }

    /// And writing it goes to the same place it is read from.
    #[test]
    fn setting_the_cash_counterpart_moves_the_field() {
        let other = Uuid::from_u128(99);
        let m = ExtensibleAccountMappings::new(CASH).with_counterpart(Counterpart::Cash, other);
        assert_eq!(m.cash_account, other);
        assert_eq!(m.counterpart_account(Counterpart::Cash), Some(other));
    }

    #[test]
    fn the_non_cash_counterparts_resolve_when_declared() {
        let m = ExtensibleAccountMappings::new(CASH)
            .with_counterpart(Counterpart::PolicyLiability, LIABILITY)
            .with_counterpart(Counterpart::PolicyLoan, LOAN);
        assert_eq!(
            m.counterpart_account(Counterpart::PolicyLiability),
            Some(LIABILITY)
        );
        assert_eq!(m.counterpart_account(Counterpart::PolicyLoan), Some(LOAN));
    }

    /// Mapping an item to an account must not change what it settles against.
    ///
    /// This is the bug that shipped for exactly one run. Pointing `coi_charge`
    /// at `G44450` made it a MAPPED category, and a mapped category took the
    /// default counterpart — cash. So booking the charge as revenue also
    /// recorded a payment that never happened: measured at +1,438,352.93 of
    /// cash on the portfolio config, exactly the COI and expense charges
    /// combined, with the policy liability short by the same amount. Balanced,
    /// and nonsense.
    #[test]
    fn mapping_an_item_does_not_move_its_counterpart_to_cash() {
        const REVENUE: Uuid = Uuid::from_u128(44450);
        let m = ExtensibleAccountMappings::new(CASH)
            .with_counterpart(Counterpart::PolicyLiability, LIABILITY)
            .with_mapping(CashFlowCategory::Custom("coi_charge".into()), REVENUE);

        assert_eq!(
            m.counterpart_for(&CashFlowCategory::Custom("coi_charge".into())),
            LIABILITY,
            "a COI charge settles against account value whether or not it is mapped"
        );
    }

    /// An explicit counterpart on the mapping still wins over the item's own.
    #[test]
    fn a_stated_counterpart_overrides_the_items_default() {
        const REVENUE: Uuid = Uuid::from_u128(44450);
        const ELSEWHERE: Uuid = Uuid::from_u128(7);
        let m = ExtensibleAccountMappings::new(CASH)
            .with_counterpart(Counterpart::PolicyLiability, LIABILITY)
            .with_mapping_against(
                CashFlowCategory::Custom("coi_charge".into()),
                REVENUE,
                ELSEWHERE,
            );

        assert_eq!(
            m.counterpart_for(&CashFlowCategory::Custom("coi_charge".into())),
            ELSEWHERE
        );
    }

    /// And a category that is not an item still lands on cash.
    #[test]
    fn a_non_item_category_takes_the_default() {
        let m = ExtensibleAccountMappings::new(CASH)
            .with_counterpart(Counterpart::PolicyLiability, LIABILITY);
        assert_eq!(
            m.counterpart_for(&CashFlowCategory::Custom("expense_charge".into())),
            CASH,
            "block overhead is paid in money — and note it is the SINGULAR key"
        );
    }

    /// The load-bearing one. An undeclared counterpart returns `None`, NOT
    /// cash. Falling back to cash would post the account value of every dying
    /// life as a cash movement — balanced, and wrong by millions.
    #[test]
    fn an_undeclared_counterpart_is_none_not_cash() {
        let m = ExtensibleAccountMappings::new(CASH);
        assert_eq!(m.counterpart_account(Counterpart::PolicyLiability), None);
        assert_eq!(m.counterpart_account(Counterpart::PolicyLoan), None);
    }
}

/// Nothing the run computes leaves the ledger silently: what has no account
/// goes to suspense, and the balance there is the alert.
#[cfg(test)]
mod suspense_tests {
    use super::*;

    const CASH: Uuid = Uuid::from_u128(1);
    const PREMIUM: Uuid = Uuid::from_u128(2);
    const SUSPENSE: Uuid = Uuid::from_u128(9);

    fn one_period(items: &[(CashFlowCategory, f64)]) -> PeriodCashFlows {
        let mut period =
            PeriodCashFlows::new(1, chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
        for (category, amount) in items {
            period.add(category.clone(), *amount);
        }
        period
    }

    fn generate(
        mappings: &ExtensibleAccountMappings,
        items: &[(CashFlowCategory, f64)],
    ) -> Vec<GeneratedTransaction> {
        generate_transactions_from_cash_flows(
            Uuid::nil(),
            None,
            &[one_period(items)],
            mappings,
            "test",
            None,
        )
        .expect("generates")
    }

    /// The net movement on one account across every generated entry.
    fn net(txns: &[GeneratedTransaction], account: Uuid) -> Decimal {
        txns.iter()
            .flat_map(|t| t.entries.iter())
            .filter(|e| e.account_id == account)
            .map(|e| e.debit - e.credit)
            .sum()
    }

    /// A dividend applied to paid-up additions is a dividend expense and a
    /// premium received: DR dividends / CR the `dividends_applied` premium,
    /// no cash on either leg (`spec/par-wl` T-301).
    #[test]
    fn a_dividend_applied_to_pua_credits_premium_not_cash() {
        const DIVIDENDS: Uuid = Uuid::from_u128(20518000);
        const APPLIED: Uuid = Uuid::from_u128(20411003);
        let pua = CashFlowCategory::Custom("dividend_to_pua".into());
        let m = ExtensibleAccountMappings::new(CASH)
            .with_counterpart(Counterpart::DividendsApplied, APPLIED)
            .with_mapping(pua.clone(), DIVIDENDS);
        let txns = generate(&m, &[(pua, 120.0)]);
        assert_eq!(net(&txns, DIVIDENDS), Decimal::from(120));
        assert_eq!(net(&txns, APPLIED), Decimal::from(-120));
        assert_eq!(net(&txns, CASH), Decimal::ZERO);
    }

    /// A MAPPED item whose counterpart has no account declared is refused,
    /// not posted against cash: the dividend that bought a paid-up addition
    /// would otherwise read as a payment.
    #[test]
    fn a_mapped_item_with_an_undeclared_counterpart_is_refused() {
        const DIVIDENDS: Uuid = Uuid::from_u128(20518000);
        let pua = CashFlowCategory::Custom("dividend_to_pua".into());
        let m = ExtensibleAccountMappings::new(CASH).with_mapping(pua.clone(), DIVIDENDS);
        let err = generate_transactions_from_cash_flows(
            Uuid::nil(),
            None,
            &[one_period(&[(pua, 120.0)])],
            &m,
            "test",
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("must not post against cash"),
            "{err}"
        );
    }

    /// A category nobody mapped used to vanish. Now it lands somewhere a trial
    /// balance will show it.
    #[test]
    fn an_unmapped_flow_posts_to_suspense() {
        let m = ExtensibleAccountMappings::new(CASH).with_suspense(SUSPENSE);
        let txns = generate(&m, &[(CashFlowCategory::PremiumReceived, 500.0)]);

        assert_eq!(
            net(&txns, SUSPENSE),
            Decimal::from(-500),
            "income credits suspense"
        );
        assert_eq!(net(&txns, CASH), Decimal::from(500));
        assert!(txns.iter().all(|t| t.is_balanced()));
    }

    /// Outgo reverses, as it does for any other account.
    #[test]
    fn an_unmapped_outgo_debits_suspense() {
        let m = ExtensibleAccountMappings::new(CASH).with_suspense(SUSPENSE);
        let txns = generate(&m, &[(CashFlowCategory::DeathClaim, 250.0)]);

        assert_eq!(net(&txns, SUSPENSE), Decimal::from(250));
        assert_eq!(net(&txns, CASH), Decimal::from(-250));
    }

    /// `unassigned` goes to suspense too — the user asked for the amount to be
    /// captured, not only for the accidents to be. What `unassigned` still
    /// buys is silence: it is a decision, so it does not warn.
    #[test]
    fn an_unassigned_flow_is_captured_as_well() {
        let m = ExtensibleAccountMappings::new(CASH)
            .with_suspense(SUSPENSE)
            .with_counterpart(Counterpart::PolicyLiability, Uuid::from_u128(2060))
            .with_unassigned(CashFlowCategory::Custom("coi_charge".into()));
        let txns = generate(&m, &[(CashFlowCategory::Custom("coi_charge".into()), 40.0)]);

        assert_ne!(
            net(&txns, SUSPENSE),
            Decimal::ZERO,
            "declared is not the same as discarded"
        );
    }

    /// Mapped categories are untouched: declaring a suspense account must not
    /// move a single existing posting. This is what lets the account be added
    /// to a live configuration.
    #[test]
    fn a_mapped_flow_never_reaches_suspense() {
        let m = ExtensibleAccountMappings::new(CASH)
            .with_mapping(CashFlowCategory::PremiumReceived, PREMIUM)
            .with_suspense(SUSPENSE);
        let txns = generate(&m, &[(CashFlowCategory::PremiumReceived, 500.0)]);

        assert_eq!(net(&txns, SUSPENSE), Decimal::ZERO);
        assert_eq!(net(&txns, PREMIUM), Decimal::from(-500));
    }

    /// An unmapped RESERVE movement is not refused for want of a counterpart.
    /// The refusal exists to stop a reserve change posting against cash by
    /// accident; here nothing at all is known about the category — not its
    /// account and so not its counterpart — so it is an unclassified flow like
    /// any other, and failing the whole run over it would be worse.
    #[test]
    fn an_unmapped_reserve_movement_goes_to_suspense_rather_than_failing() {
        let m = ExtensibleAccountMappings::new(CASH).with_suspense(SUSPENSE);
        let txns = generate(&m, &[(CashFlowCategory::ReserveChange, 1_000.0)]);

        assert_eq!(net(&txns, SUSPENSE), Decimal::from(1_000));
    }

    /// A MAPPED reserve movement with no counterpart is still refused — the
    /// suspense account does not weaken that check.
    #[test]
    fn a_mapped_reserve_movement_without_a_counterpart_is_still_refused() {
        let m = ExtensibleAccountMappings::new(CASH)
            .with_mapping(CashFlowCategory::ReserveChange, Uuid::from_u128(3))
            .with_suspense(SUSPENSE);

        let err = generate_transactions_from_cash_flows(
            Uuid::nil(),
            None,
            &[one_period(&[(CashFlowCategory::ReserveChange, 1_000.0)])],
            &m,
            "test",
            None,
        )
        .expect_err("must still refuse");
        assert!(format!("{err}").contains("counterpart"));
    }

    /// An unclassified charge settles against the POLICY LIABILITY, not cash.
    /// A COI charge is revenue and a reduction of what the company owes; no
    /// money moves, and asserting that it did would overstate cash.
    #[test]
    fn an_unclassified_charge_settles_against_the_policy_liability() {
        const LIABILITY: Uuid = Uuid::from_u128(2060);
        let m = ExtensibleAccountMappings::new(CASH)
            .with_suspense(SUSPENSE)
            .with_counterpart(Counterpart::PolicyLiability, LIABILITY);

        let txns = generate(&m, &[(CashFlowCategory::Custom("coi_charge".into()), 40.0)]);

        assert_eq!(
            net(&txns, SUSPENSE),
            Decimal::from(-40),
            "income credits it"
        );
        assert_eq!(net(&txns, LIABILITY), Decimal::from(40));
        assert_eq!(net(&txns, CASH), Decimal::ZERO, "no money moved");
    }

    /// A loan advanced is cash paid out to the loan ASSET (`spec/policy-loans`
    /// O-3, `spec/ul-loans` O-1): DR the asset, CR cash.
    #[test]
    fn an_advanced_loan_is_cash_out_to_the_loan_asset() {
        const LOAN: Uuid = Uuid::from_u128(1150);
        let m = ExtensibleAccountMappings::new(CASH)
            .with_suspense(SUSPENSE)
            .with_mapping(CashFlowCategory::Custom("loan_advanced".into()), LOAN);

        let txns = generate(
            &m,
            &[(CashFlowCategory::Custom("loan_advanced".into()), 500.0)],
        );
        assert_eq!(net(&txns, LOAN), Decimal::from(500), "the asset rises");
        assert_eq!(net(&txns, CASH), Decimal::from(-500), "cash goes out");
    }

    /// And a repayment is cash in that reverses it.
    #[test]
    fn a_loan_repayment_is_cash_in_off_the_asset() {
        const LOAN: Uuid = Uuid::from_u128(1150);
        let m = ExtensibleAccountMappings::new(CASH)
            .with_suspense(SUSPENSE)
            .with_mapping(CashFlowCategory::Custom("loan_repaid".into()), LOAN);

        let txns = generate(
            &m,
            &[(CashFlowCategory::Custom("loan_repaid".into()), 500.0)],
        );
        assert_eq!(net(&txns, LOAN), Decimal::from(-500), "the asset falls");
        assert_eq!(net(&txns, CASH), Decimal::from(500), "cash comes in");
    }

    /// The one that would have been wrong by millions. `av_released_at_death`
    /// is the account value of every dying life; as a cash movement it balances
    /// and is nonsense.
    #[test]
    fn released_account_value_never_touches_cash() {
        const LIABILITY: Uuid = Uuid::from_u128(2060);
        let m = ExtensibleAccountMappings::new(CASH)
            .with_suspense(SUSPENSE)
            .with_counterpart(Counterpart::PolicyLiability, LIABILITY);

        let txns = generate(
            &m,
            &[(
                CashFlowCategory::Custom("av_released_at_death".into()),
                900_000.0,
            )],
        );
        assert_eq!(net(&txns, CASH), Decimal::ZERO);
        assert_eq!(net(&txns, LIABILITY), Decimal::from(900_000));
    }

    /// Refused, not quietly posted against cash. An item whose counterpart has
    /// no account declared has no known other side, and guessing is what this
    /// whole spec exists to stop.
    #[test]
    fn an_unclassified_item_with_no_counterpart_account_is_refused() {
        let m = ExtensibleAccountMappings::new(CASH).with_suspense(SUSPENSE);

        let err = generate_transactions_from_cash_flows(
            Uuid::nil(),
            None,
            &[one_period(&[(
                CashFlowCategory::Custom("coi_charge".into()),
                40.0,
            )])],
            &m,
            "test",
            None,
        )
        .expect_err("must refuse rather than post against cash");
        assert!(format!("{err}").contains("policy_liability"));
    }

    /// A category that is not a projection item keeps settling against cash —
    /// block overhead and the bridges' own categories are unaffected.
    #[test]
    fn a_non_item_category_still_settles_against_cash() {
        let m = ExtensibleAccountMappings::new(CASH).with_suspense(SUSPENSE);
        let txns = generate(
            &m,
            &[(CashFlowCategory::Custom("some_bridge_flow".into()), 10.0)],
        );
        assert_eq!(net(&txns, CASH).abs(), Decimal::from(10));
    }

    /// With no suspense account declared the older behaviour stands: an
    /// unmapped flow posts nothing.
    #[test]
    fn no_suspense_account_means_no_posting() {
        let m = ExtensibleAccountMappings::new(CASH);
        let txns = generate(&m, &[(CashFlowCategory::PremiumReceived, 500.0)]);
        assert!(txns.is_empty());
    }
}
