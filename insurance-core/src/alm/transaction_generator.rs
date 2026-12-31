//! ALM transaction generation — converts block-month results into double-entry
//! accounting transactions.
//!
//! Each block-month produces one aggregate transaction with journal entries
//! for premiums received, death claims paid, surrender benefits paid, and
//! expense charges. The entries use the `ExtensibleAccountMappings` system
//! from `actuarial-math` to resolve cash flow categories to account UUIDs.
//!
//! Transactions are generated as `TransactionRequest` records ready for
//! posting via `TransactionProcessor::post_transactions_batch()`.

use chrono::NaiveDate;
use uuid::Uuid;

use actuarial_math::error::{ActuarialError, ActuarialResult};
use actuarial_math::integration::transaction_generator::{
    ExtensibleAccountMappings, GeneratedJournalEntry, generate_transactions_from_cash_flows,
};
use actuarial_math::product::{
    CashFlowCategory, CashFlowItem, Emitter, EmitterKind, PeriodCashFlows, add_months_to_date,
};

use crate::chart_of_accounts::ChartOfAccounts;
use crate::projection_accounting_bridge::{AccountingBridgeError, convert_generated_transactions};
use crate::projection_helpers::ProjectionError;
use crate::transaction_processor::TransactionRequest;

use super::types::MonthlyBlockResult;

/// Configuration for ALM transaction generation.
pub struct AlmTransactionConfig {
    /// Account mappings for converting cash flows to journal entries.
    pub account_mappings: ExtensibleAccountMappings,
    /// Projection run ID to tag all generated transactions with.
    pub projection_run_id: Option<Uuid>,
    /// Block UUID (for the DB foreign key).
    pub block_id: Uuid,
    /// Start date of the projection (month 0 maps to this date).
    pub projection_start_date: NaiveDate,
}

/// Generate `TransactionRequest` records from a sequence of monthly block results.
///
/// Produces one transaction per block-month where at least one cash flow is non-zero.
/// Each transaction is balanced (debits == credits) using double-entry accounting
/// against the cash account.
///
/// # Arguments
///
/// * `results` — Monthly block results (typically from `AlmRunResult.block_results[block_id]`)
/// * `config` — Transaction generation configuration (mappings, IDs, start date)
/// * `chart` — Chart of accounts for resolving account UUIDs to codes
pub fn generate_alm_transactions(
    results: &[MonthlyBlockResult],
    config: &AlmTransactionConfig,
    chart: &ChartOfAccounts,
) -> Result<Vec<TransactionRequest>, ProjectionError> {
    // Step 1: Convert MonthlyBlockResult cash flows into PeriodCashFlows
    let mut period_cash_flows: Vec<PeriodCashFlows> = results
        .iter()
        .filter_map(|r| {
            period_cash_flows_for(
                r,
                add_months_to_date(config.projection_start_date, r.month),
                &config.block_id.to_string(),
            )
        })
        .collect();
    let reins_cash_flows: Vec<PeriodCashFlows> = results
        .iter()
        .filter_map(|r| {
            reinsurance_period_cash_flows(
                r,
                add_months_to_date(config.projection_start_date, r.month),
            )
        })
        .collect();
    let has_reinsurance = !reins_cash_flows.is_empty();
    period_cash_flows.extend(reins_cash_flows);

    if period_cash_flows.is_empty() {
        return Ok(Vec::new());
    }

    // Honor deprecated `Custom("expense_charge")` mappings on block-level ALM
    // configs when `Custom("block_overhead")` is not explicitly mapped so
    // existing callers continue booking overhead without falling through to suspense.
    let block_overhead_cat = CashFlowCategory::Custom("block_overhead".to_string());
    let legacy_expense_cat = CashFlowCategory::Custom("expense_charge".to_string());
    let mut mappings: std::borrow::Cow<'_, ExtensibleAccountMappings> = if !config
        .account_mappings
        .category_accounts
        .contains_key(&block_overhead_cat)
        && !config.account_mappings.is_unassigned(&block_overhead_cat)
        && let Some(legacy_mapping) = config.account_mappings.mapping_for(&legacy_expense_cat)
    {
        tracing::warn!(
            "deprecated ALM category mapping `expense_charge` used for block overhead; \
                 rename to `block_overhead`"
        );
        let mut cloned = config.account_mappings.clone();
        cloned
            .category_accounts
            .insert(block_overhead_cat, legacy_mapping);
        std::borrow::Cow::Owned(cloned)
    } else if !config
        .account_mappings
        .category_accounts
        .contains_key(&block_overhead_cat)
        && config.account_mappings.is_unassigned(&legacy_expense_cat)
    {
        let mut cloned = config.account_mappings.clone();
        cloned = cloned.with_unassigned(block_overhead_cat);
        std::borrow::Cow::Owned(cloned)
    } else {
        std::borrow::Cow::Borrowed(&config.account_mappings)
    };
    if has_reinsurance {
        apply_reinsurance_sub_accounts(mappings.to_mut());
    }

    // Step 2: Generate domain-level transactions via the existing generator
    let generated = generate_transactions_from_cash_flows(
        config.block_id,
        None, // block-aggregate, not per-policy
        &period_cash_flows,
        &mappings,
        "alm_projection",
        config.projection_run_id,
    )
    .map_err(|source| ProjectionError::CalculationFailed {
        // Block-aggregate transactions have no policy; the source error
        // carries the block/period/category context.
        policy_id: Uuid::nil(),
        source,
    })?;

    // Step 3: Convert GeneratedTransaction → TransactionRequest via the shared bridge helper
    convert_generated_transactions(&generated, chart).map_err(|err| match err {
        AccountingBridgeError::AccountNotFound { account_id } => {
            ProjectionError::AccountCodeNotFound { account_id }
        }
        other => ProjectionError::CalculationFailed {
            policy_id: Uuid::nil(),
            source: actuarial_math::ActuarialError::InvalidParameter {
                name: "transaction_conversion",
                value: String::new(),
                reason: other.to_string(),
            },
        },
    })
}

/// One block-month's cash flows as a [`PeriodCashFlows`], or `None` when there
/// is nothing to post.
///
/// SHARED deliberately. This conversion existed twice — here and inlined in
/// `src/bin/rips-engine/projection.rs`, which is the copy production actually
/// runs. Both carried the same hardcoded list of five, so widening one of them
/// changed nothing about the ledger; the engine kept posting four categories
/// while the library posted nineteen, and only a database query showed it.
/// One function, two callers, no way for them to disagree again.
pub fn period_cash_flows_for(
    result: &MonthlyBlockResult,
    projection_date: NaiveDate,
    block_id: &str,
) -> Option<PeriodCashFlows> {
    build_period_cash_flows(
        &result.cash_flows,
        result,
        projection_date,
        block_id,
        BlockExtras::Include,
    )
}

/// Whether a converted stream carries the block-level extras.
///
/// Block overhead and realized gains belong to the BLOCK, not to any product in
/// it: the first is company expense the orchestrator adds on top of the policy
/// march, the second is the portfolio's doing. When a block's flows are split
/// per product they must be emitted ONCE alongside, never once per product, or
/// a two-product block reports its overhead twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockExtras {
    Include,
    Omit,
}

/// One stream per product in the block, carrying that product's items only.
///
/// Empty when the result has no per-product split — a hand-built result, or one
/// from the inception month where there are no flows to split. The caller then
/// falls back to `period_cash_flows_for`, which is the whole block as one
/// stream, exactly as before this existed.
pub fn product_period_cash_flows(
    result: &MonthlyBlockResult,
    projection_date: NaiveDate,
    block_id: &str,
) -> Vec<(String, PeriodCashFlows)> {
    result
        .by_product
        .iter()
        .filter_map(|(product_id, flows)| {
            build_period_cash_flows(flows, result, projection_date, block_id, BlockExtras::Omit)
                .map(|period| (product_id.clone(), period))
        })
        .collect()
}

fn hedge_ledger_extras_present(result: &MonthlyBlockResult) -> bool {
    result.hedge_attribution.as_deref().is_some_and(|a| {
        a.hedge_realized_cash_pnl != 0.0 || (a.transaction_costs + a.roll_costs) != 0.0
    })
}

/// Attach default reinsurance `sub_account` tags (`"coinsurance"` on
/// `ceded_premium` and `"yrt"` on `yrt_premium`, both sharing `00519000`) when
/// mapped without an explicit override (`spec/reinsurance-engine-wiring` REQ-303).
pub fn apply_reinsurance_sub_accounts(mappings: &mut ExtensibleAccountMappings) {
    for (cat_name, tag) in [("ceded_premium", "coinsurance"), ("yrt_premium", "yrt")] {
        let cat = CashFlowCategory::Custom(cat_name.to_string());
        if mappings.category_accounts.contains_key(&cat)
            && !mappings.sub_accounts.contains_key(&cat)
        {
            mappings.sub_accounts.insert(cat, tag.to_string());
        }
    }
}

/// One block-month's cash-settled reinsurance legs as a [`PeriodCashFlows`],
/// stamped with `Emitter::new(EmitterKind::Reinsurance, treaty_id)` (`REQ-303`).
///
/// Includes Month-0 coinsurance `initial_consideration` (`ceded_premium`) and
/// `initial_commission` (`ceding_commission`) alongside ongoing ceded premiums,
/// YRT premiums, ceding commissions, and claim/surrender/maturity recoveries.
/// Returns `None` when reinsurance is inactive or every leg is zero.
pub fn reinsurance_period_cash_flows(
    result: &MonthlyBlockResult,
    projection_date: NaiveDate,
) -> Option<PeriodCashFlows> {
    use actuarial_math::product::CashFlowDirection;

    let reins = result.reinsurance.as_deref()?;
    let mut period = PeriodCashFlows::new(result.month + 1, projection_date);
    for (treaty_id, tr) in &reins.by_treaty {
        let emitter = Emitter::new(EmitterKind::Reinsurance, treaty_id.as_str());
        let legs = [
            (
                "ceded_premium",
                tr.flows.ceded_premium + tr.initial_consideration,
                CashFlowDirection::Outgo,
            ),
            (
                "yrt_premium",
                tr.flows.yrt_premium,
                CashFlowDirection::Outgo,
            ),
            (
                "ceding_commission",
                tr.flows.ceding_commission + tr.initial_commission,
                CashFlowDirection::Income,
            ),
            (
                "ceded_death_claim",
                tr.flows.ceded_death_claim,
                CashFlowDirection::Income,
            ),
            (
                "ceded_surrender",
                tr.flows.ceded_surrender,
                CashFlowDirection::Income,
            ),
            (
                "ceded_maturity_benefit",
                tr.flows.ceded_maturity_benefit,
                CashFlowDirection::Income,
            ),
        ];
        for (cat_name, amount, direction) in legs {
            // Propagate non-finite amounts so the generator's finiteness pre-pass fails loudly.
            if !amount.is_finite() || amount.abs() > 1e-10 {
                period.items.push(
                    CashFlowItem::with_direction(
                        CashFlowCategory::Custom(cat_name.to_string()),
                        amount,
                        direction,
                    )
                    .from_emitter(emitter.clone()),
                );
            }
        }
    }
    if period.items.is_empty() {
        None
    } else {
        Some(period)
    }
}

/// The block-level extras on their own: overhead, realized gains, and dynamic
/// hedging realized P&L/costs, with no product items. The companion to
/// `product_period_cash_flows`.
pub fn block_level_period_cash_flows(
    result: &MonthlyBlockResult,
    projection_date: NaiveDate,
    block_id: &str,
) -> Option<PeriodCashFlows> {
    if result.cash_flows.expenses_paid == 0.0
        && result.realized_gains == 0.0
        && !hedge_ledger_extras_present(result)
    {
        return None;
    }
    let empty = crate::alm::types::BlockCashFlows::default();
    build_period_cash_flows(
        &empty,
        result,
        projection_date,
        block_id,
        BlockExtras::Include,
    )
}

fn build_period_cash_flows(
    flows: &crate::alm::types::BlockCashFlows,
    result: &MonthlyBlockResult,
    projection_date: NaiveDate,
    block_id: &str,
    extras: BlockExtras,
) -> Option<PeriodCashFlows> {
    let extras_present = extras == BlockExtras::Include
        && (result.cash_flows.expenses_paid != 0.0
            || result.realized_gains != 0.0
            || hedge_ledger_extras_present(result));
    if !has_nonzero_cash_flows(flows) && !extras_present {
        return None;
    }
    let mut period = PeriodCashFlows::new(result.month + 1, projection_date);
    // The block's READABLE identity — `ul_standard_M_PF_age49`, the same thing
    // `source` carries. The generator's own fallback would use the `Uuid` it was
    // handed, and on the engine path that is a fresh `Uuid::new_v4()` minted per
    // block per RUN: it identifies nothing across runs and can be joined to
    // nothing. Stamping it here is what makes the emitter worth recording.
    let from_block = Emitter::new(EmitterKind::AlmBlock, block_id);

    // EVERY item the policy march produced, not the four that happen
    // to have a named field. `items` is already keyed by
    // `ProjectionItem`, so the category, the DR/CR side and the
    // counterpart all come from the item rather than from a list
    // repeated here — the list that lost `coi_charge`.
    //
    // The four that posted before still post identically: their
    // categories are the standard ones (`ProjectionItem::category`)
    // and their amounts are the same sums the named fields hold.
    // Stating the direction explicitly changes nothing for them —
    // `is_income()` is true only for `PremiumReceived`, which is what
    // `posting_direction()` says too.
    for (item, amount) in &flows.items {
        if *amount == 0.0 {
            continue;
        }
        period.items.push(
            CashFlowItem::with_direction(item.category(), *amount, item.posting_direction())
                .from_emitter(from_block.clone()),
        );
    }

    // Block overhead. NOT an item: it is company expense the
    // orchestrator adds on top of the policy march, and its category
    // is `block_overhead` — clearly distinct from the per-policy
    // `expense_charges` item deducted from account value.
    if extras == BlockExtras::Include && result.cash_flows.expenses_paid != 0.0 {
        period.items.push(
            CashFlowItem::new(
                CashFlowCategory::Custom("block_overhead".to_string()),
                result.cash_flows.expenses_paid,
            )
            // NOT the policy march. This is company overhead the orchestrator
            // adds on top, belonging to no policy — exactly the distinction a
            // transaction-level emitter could not make, since it shares a
            // transaction with the march's own entries.
            .from_emitter(Emitter::new(EmitterKind::BlockAdjustment, "block_overhead")),
        );
    }
    // Realized G/L from forced sales (reinvest-liquidation R5,
    // REQ-432). Sign-aware: gain = Income (DR Cash / CR R4030),
    // loss = Outgo (DR R4030 / CR Cash); amounts always positive.
    if extras == BlockExtras::Include && result.realized_gains != 0.0 {
        use actuarial_math::product::CashFlowDirection;
        let (amount, direction) = if result.realized_gains > 0.0 {
            (result.realized_gains, CashFlowDirection::Income)
        } else {
            (-result.realized_gains, CashFlowDirection::Outgo)
        };
        period.items.push(
            CashFlowItem::with_direction(
                CashFlowCategory::RealizedCapitalGainLoss,
                amount,
                direction,
            )
            // The asset side, not the liability side: a forced sale is the
            // portfolio's doing, not any policy's.
            .from_emitter(Emitter::new(EmitterKind::AssetModel, "realized_gains")),
        );
    }

    // Dynamic VA hedging realized cash P&L (00413520) and trading/roll costs
    // (00513520) (`spec/va-dynamic-hedging` D4, REQ-402).
    if extras == BlockExtras::Include
        && let Some(attr) = result.hedge_attribution.as_deref()
    {
        use actuarial_math::product::CashFlowDirection;
        if attr.hedge_realized_cash_pnl != 0.0 {
            let (amount, direction) = if attr.hedge_realized_cash_pnl > 0.0 {
                (attr.hedge_realized_cash_pnl, CashFlowDirection::Income)
            } else {
                (-attr.hedge_realized_cash_pnl, CashFlowDirection::Outgo)
            };
            period.items.push(
                CashFlowItem::with_direction(
                    CashFlowCategory::Custom("hedge_realized_pnl".to_string()),
                    amount,
                    direction,
                )
                .from_emitter(Emitter::new(EmitterKind::AssetModel, "hedge_realized_pnl")),
            );
        }
        let trading_costs = attr.transaction_costs + attr.roll_costs;
        if trading_costs > 0.0 {
            period.items.push(
                CashFlowItem::with_direction(
                    CashFlowCategory::Custom("hedge_trading_costs".to_string()),
                    trading_costs,
                    CashFlowDirection::Outgo,
                )
                .from_emitter(Emitter::new(EmitterKind::AssetModel, "hedge_trading_costs")),
            );
        }
    }

    Some(period)
}

/// Which memo quantity a statistical posting carries.
///
/// A closed set rather than a string, for the same reason `EmitterKind` is one:
/// a reader grouping by it should get a vocabulary, not whatever somebody typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoQuantity {
    /// Total account value in force.
    AccountValue,
    /// Fractional lives in force — the actuarial exposure measure.
    LivesInForce,
    /// Outstanding policy loan balance.
    ///
    /// MEMO rather than the asset account, and that is the resolution to a
    /// blocker rather than a dodge. A loan advance should be
    /// `DR loan asset / CR cash`, but the engine's loan has no funding leg:
    /// `loan.loaned_av` PARTITIONS account value without reducing it, and the
    /// asset side is `market_value = cash + policy_loans` with `policy_loans`
    /// assigned from the liability total each month. Booking the advance would
    /// manufacture a cash movement the model never made.
    ///
    /// Carried as memo, the balance is visible and reconcilable without
    /// asserting economics that did not happen — which is where the supplied
    /// design note puts the closely related collateral figure anyway:
    /// *"insurers rarely book 'collateral' as a liability or contra-asset"*.
    PolicyLoanBalance,
    /// Insurance in force — the death benefit, weighted by inforce.
    ///
    /// The classic statutory memo quantity, and the reason the series exists.
    FaceAmountInForce,
    /// Cash surrender value in force, weighted by inforce.
    SurrenderValueInForce,
    /// Guaranteed cash value in force, weighted by inforce: ISWL's schedule
    /// value, beside the fund and the statutory reserve (spec/iswl T-301).
    GuaranteedCashValueInForce,
    /// Par WL's paid-up additions in force, face weighted by inforce
    /// (`spec/par-wl` T-301).
    PuaFaceInForce,
}

impl MemoQuantity {
    /// Every memo quantity currently posted.
    pub const ALL: &'static [Self] = &[
        Self::AccountValue,
        Self::LivesInForce,
        Self::PolicyLoanBalance,
        Self::FaceAmountInForce,
        Self::SurrenderValueInForce,
        Self::GuaranteedCashValueInForce,
        Self::PuaFaceInForce,
    ];

    /// The `[alm.accounts]` key naming this quantity's memo account.
    pub const fn mapping_key(self) -> &'static str {
        match self {
            Self::AccountValue => "memo_account_value",
            Self::LivesInForce => "memo_lives_in_force",
            Self::PolicyLoanBalance => "memo_policy_loan_balance",
            Self::FaceAmountInForce => "memo_face_amount",
            Self::SurrenderValueInForce => "memo_surrender_value",
            Self::GuaranteedCashValueInForce => "memo_guaranteed_cash_value",
            Self::PuaFaceInForce => "memo_pua_face_in_force",
        }
    }

    /// The level this quantity reads from a block-month.
    pub fn level(self, result: &MonthlyBlockResult) -> f64 {
        match self {
            Self::AccountValue => result.total_account_value,
            Self::LivesInForce => result.total_eom_inforce,
            Self::PolicyLoanBalance => result.total_policy_loans,
            Self::FaceAmountInForce => result.total_face_amount,
            Self::SurrenderValueInForce => result.total_surrender_value,
            Self::GuaranteedCashValueInForce => result.total_guaranteed_cash_value,
            Self::PuaFaceInForce => result.par_wl.pua_face_in_force,
        }
    }

    /// The `sub_account` tag, so one offset account stays decomposable.
    pub const fn tag(self) -> &'static str {
        match self {
            Self::AccountValue => "account_value",
            Self::LivesInForce => "lives_in_force",
            Self::PolicyLoanBalance => "policy_loan_balance",
            Self::FaceAmountInForce => "face_amount",
            Self::SurrenderValueInForce => "surrender_value",
            Self::GuaranteedCashValueInForce => "guaranteed_cash_value",
            Self::PuaFaceInForce => "pua_face_in_force",
        }
    }
}

/// A memo quantity that is a FLOW: the month's amount, posted as it is, so
/// the account's running balance is the amount to date (`spec/par-wl` D-11,
/// T-301). `MemoQuantity` posts a level's change; posting a flow's change
/// would make the balance this month's flow, which nobody asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoFlow {
    /// The month's expense on the dividend basis: the expected expense the
    /// expense component is measured against. Never a statement item.
    ExpectedExpense,
    /// The anniversary dividend by component, each after its floor, base and
    /// PUA summed. The pro-rata dividends at death and maturity are not split
    /// (`par_wl.rs` sets the components at the anniversary only), so the
    /// dividends posted exceed the three by those.
    DividendInterestComponent,
    DividendMortalityComponent,
    DividendExpenseComponent,
    /// Paid-up additions face bought by dividends.
    PuaFaceBought,
    /// One-year term bought by dividends.
    OytBought,
}

impl MemoFlow {
    /// Every memo flow currently posted.
    pub const ALL: &'static [Self] = &[
        Self::ExpectedExpense,
        Self::DividendInterestComponent,
        Self::DividendMortalityComponent,
        Self::DividendExpenseComponent,
        Self::PuaFaceBought,
        Self::OytBought,
    ];

    /// The accounts-section key naming this flow's memo account.
    pub const fn mapping_key(self) -> &'static str {
        match self {
            Self::ExpectedExpense => "memo_expected_expense",
            Self::DividendInterestComponent => "memo_dividend_interest_component",
            Self::DividendMortalityComponent => "memo_dividend_mortality_component",
            Self::DividendExpenseComponent => "memo_dividend_expense_component",
            Self::PuaFaceBought => "memo_pua_face_bought",
            Self::OytBought => "memo_oyt_bought",
        }
    }

    /// The month's amount.
    pub fn amount(self, result: &MonthlyBlockResult) -> f64 {
        let t = &result.par_wl;
        match self {
            Self::ExpectedExpense => t.expected_expense,
            Self::DividendInterestComponent => t.interest_component,
            Self::DividendMortalityComponent => t.mortality_component,
            Self::DividendExpenseComponent => t.expense_component,
            Self::PuaFaceBought => t.pua_face_bought,
            Self::OytBought => t.oyt_bought,
        }
    }

    /// The `sub_account` tag on the offset.
    pub const fn tag(self) -> &'static str {
        match self {
            Self::ExpectedExpense => "expected_expense",
            Self::DividendInterestComponent => "dividend_interest_component",
            Self::DividendMortalityComponent => "dividend_mortality_component",
            Self::DividendExpenseComponent => "dividend_expense_component",
            Self::PuaFaceBought => "pua_face_bought",
            Self::OytBought => "oyt_bought",
        }
    }
}

/// The memo keys par WL adds to the six the loader names: its level memo and
/// its flow memos.
pub const PAR_WL_MEMO_KEYS: &[&str] = &[
    "memo_pua_face_in_force",
    "memo_expected_expense",
    "memo_dividend_interest_component",
    "memo_dividend_mortality_component",
    "memo_dividend_expense_component",
    "memo_pua_face_bought",
    "memo_oyt_bought",
];

/// Memo entries for one block-month: the CHANGE in each statistical level.
///
/// The change, not the level. A ledger accumulates and a level does not, so
/// posting `total_account_value` every month would make the account's balance
/// the sum of 360 monthly levels. Posting the change makes the running balance
/// equal the level at any month, which is the only reading that means anything —
/// and a test checks exactly that against a multi-month sequence.
///
/// `previous` is `None` for the first month of a block, where the whole level is
/// the change.
///
/// Each quantity posts against the statistical OFFSET, so a memo entry balances
/// like any other. `is_balanced` needs no exception, which is the point: the
/// alternative is single-sided entries the balance check has to know to skip,
/// coupling the balance rule to an account list.
/// Default reserve valuation basis booked to the ledger.
pub const BOOKED_RESERVE_BASIS: &str = "statutory";

/// Non-statutory reserve bases that may be configured to post to their own
/// 8-digit `AA-BB-CC-DD` GL accounts (`(basis_name, liability_key, expense_key)`),
/// using distinct `DD` subtypes (e.g. `00214001`/`00514051` GAAP,
/// `00214002`/`00514052` Tax) so bases never aggregate into the same account.
pub const NON_STATUTORY_RESERVE_BASES: &[(&str, &str, &str)] = &[
    ("gaap", "gaap_reserve", "gaap_reserve_expense"),
    ("tax", "tax_reserve", "tax_reserve_expense"),
    (
        "ag43_cte70",
        "ag43_cte70_reserve",
        "ag43_cte70_reserve_expense",
    ),
    (
        "ag43_cte95",
        "ag43_cte95_reserve",
        "ag43_cte95_reserve_expense",
    ),
];

/// Convert a finite `f64` amount to `Decimal` (2 dp), failing loudly on `NaN`,
/// `±Inf`, or `Decimal` overflow (REQ-104 — never silently zero or drop).
fn checked_decimal(value: f64, label: &str, month: u32) -> ActuarialResult<rust_decimal::Decimal> {
    if !value.is_finite() {
        return Err(ActuarialError::Validation(format!(
            "non-finite {label} amount ({value}) in block month {month}"
        )));
    }
    actuarial_math::integration::transaction_generator::f64_to_decimal(value).ok_or_else(|| {
        ActuarialError::Validation(format!(
            "{label} amount ({value}) in block month {month} overflows Decimal"
        ))
    })
}

/// Reserve movements for a block-month across all configured booked bases:
/// - Always checks [`BOOKED_RESERVE_BASIS`] (`"statutory"`), reading from
///   `mappings.reserve_basis_accounts["statutory"]` or falling back to
///   `mappings.category_accounts[ReserveChange]` (`reserve_expense` counterpart).
/// - Also posts every additional basis configured in
///   `mappings.reserve_basis_accounts` (e.g. `"gaap"`, `"tax"`) to its own
///   dedicated 8-digit `AA-BB-CC-DD` `(liability, expense)` account pair in
///   deterministic `BTreeMap` order, keeping each basis's balance separated
///   from every other basis (AGENTS.md §7).
///
/// Each basis posts DR reserve expense / CR reserve liability on an increase and
/// the reverse on a release (SSAP No. 51R ¶35 — a reserve change is not a cash flow).
///
/// Fails loudly with `ActuarialError::Validation` if any booked reserve level,
/// change, or carry-movement leg is non-finite or overflows `Decimal` (REQ-104).
pub fn reserve_entries(
    result: &MonthlyBlockResult,
    previous: Option<&MonthlyBlockResult>,
    mappings: &ExtensibleAccountMappings,
    emitter: &Emitter,
) -> ActuarialResult<Vec<GeneratedJournalEntry>> {
    let mut entries = Vec::new();

    // 1. Statutory basis: explicit override in `reserve_basis_accounts` or
    //    classic `ReserveChange` + `reserve_expense` mapping.
    let stat_pair = mappings
        .reserve_basis_accounts
        .get(BOOKED_RESERVE_BASIS)
        .or_else(|| {
            mappings
                .category_accounts
                .get(&CashFlowCategory::ReserveChange)
        })
        .and_then(|m| m.counterpart.map(|exp| (m.account, exp)));

    if let Some((liability, expense)) = stat_pair {
        entries.extend(reserve_entries_for_basis(
            BOOKED_RESERVE_BASIS,
            liability,
            expense,
            result,
            previous,
            emitter,
        )?);
    }

    // 2. Additional configured bases (e.g. "gaap", "tax") on their own separate
    //    AA-BB-CC-DD account pairs (distinct DD subtypes).
    for (basis, mapping) in &mappings.reserve_basis_accounts {
        if basis == BOOKED_RESERVE_BASIS {
            continue;
        }
        let Some(expense) = mapping.counterpart else {
            continue;
        };
        entries.extend(reserve_entries_for_basis(
            basis,
            mapping.account,
            expense,
            result,
            previous,
            emitter,
        )?);
    }

    // 3. Coinsurance ceded statutory reserve credit movement (`00219000` vs.
    //    `reserve_expense`; SSAP No. 61R ¶37, `spec/reinsurance-engine-wiring` REQ-303).
    //    Increase in credit -> DR 00219000 / CR reserve_expense; release -> reverse.
    let ceded_cat = CashFlowCategory::Custom(CashFlowCategory::CEDED_RESERVE_CHANGE.to_string());
    if let Some((credit_acct, expense_acct)) = mappings
        .category_accounts
        .get(&ceded_cat)
        .and_then(|m| m.counterpart.map(|exp| (m.account, exp)))
    {
        entries.extend(ceded_reserve_credit_entries(
            credit_acct,
            expense_acct,
            result,
            previous,
            emitter,
        )?);
    }

    Ok(entries)
}

fn ceded_reserve_credit_entries(
    credit_account: Uuid,
    expense_account: Uuid,
    result: &MonthlyBlockResult,
    previous: Option<&MonthlyBlockResult>,
    fallback_emitter: &Emitter,
) -> ActuarialResult<Vec<GeneratedJournalEntry>> {
    let credit_level = |r: &MonthlyBlockResult| match r
        .reinsurance
        .as_deref()
        .and_then(|re| re.reserve_credit.get(BOOKED_RESERVE_BASIS))
    {
        Some(&v) => v,
        None => 0.0,
    };
    let curr = credit_level(result);
    let prev = previous.map_or(0.0, credit_level);
    if !curr.is_finite() || !prev.is_finite() {
        return Err(ActuarialError::Validation(format!(
            "non-finite ceded statutory reserve credit in block month {} (curr={curr}, prev={prev})",
            result.month
        )));
    }
    let change = curr - prev;
    if !change.is_finite() {
        return Err(ActuarialError::Validation(format!(
            "non-finite ceded statutory reserve credit change ({change}) in block month {}",
            result.month
        )));
    }
    if change.abs() < 1e-10 {
        return Ok(Vec::new());
    }
    let signed = checked_decimal(
        change,
        "ceded statutory reserve credit change",
        result.month,
    )?;
    if signed.is_zero() {
        return Ok(Vec::new());
    }
    let treaty_ids: Vec<&str> = result
        .reinsurance
        .as_deref()
        .or_else(|| previous.and_then(|p| p.reinsurance.as_deref()))
        .map(|re| {
            re.by_treaty
                .values()
                .filter(|tr| tr.treaty_kind == "coinsurance")
                .map(|tr| tr.treaty_id.as_str())
                .collect()
        })
        .unwrap_or_default();
    let emitter_id = if treaty_ids.is_empty() {
        fallback_emitter.id.clone()
    } else {
        treaty_ids.join(",")
    };
    let reins_emitter = Emitter::new(EmitterKind::Reinsurance, emitter_id);
    let amount = signed.abs();
    // Contra-liability increase reduces net reserve expense: DR 00219000 / CR reserve_expense.
    let (dr, cr) = if signed.is_sign_positive() {
        (credit_account, expense_account)
    } else {
        (expense_account, credit_account)
    };
    let memo = Some("ceded statutory reserve credit change".to_string());
    let tag = Some(BOOKED_RESERVE_BASIS.to_string());
    Ok(vec![
        GeneratedJournalEntry::debit(dr, amount, memo.clone())
            .from_emitter(reins_emitter.clone())
            .tagged(tag.clone()),
        GeneratedJournalEntry::credit(cr, amount, memo)
            .from_emitter(reins_emitter)
            .tagged(tag),
    ])
}

fn reserve_entries_for_basis(
    basis: &str,
    liability: Uuid,
    expense: Uuid,
    result: &MonthlyBlockResult,
    previous: Option<&MonthlyBlockResult>,
    emitter: &Emitter,
) -> ActuarialResult<Vec<GeneratedJournalEntry>> {
    let level = |r: &MonthlyBlockResult| r.total_reserves.get(basis).copied().unwrap_or(0.0);
    let curr = level(result);
    let prev = previous.map_or(0.0, level);
    if !curr.is_finite() || !prev.is_finite() {
        return Err(ActuarialError::Validation(format!(
            "non-finite reserve balance for basis '{basis}' in block month {} (curr={curr}, prev={prev})",
            result.month
        )));
    }
    let change = curr - prev;
    if !change.is_finite() {
        return Err(ActuarialError::Validation(format!(
            "non-finite reserve change ({change}) for basis '{basis}' in block month {}",
            result.month
        )));
    }
    if change.abs() < 1e-10 {
        return Ok(Vec::new());
    }
    let total = checked_decimal(change, &format!("{basis} reserve change"), result.month)?;
    // spec/reserve-carry-path FR-6: with a movement record the change posts
    // as three legs — release, accrual, true-up — on the same account pair.
    // Each leg rounds to the cent on its own and the accrual takes the
    // residue, so the three sum to the single posting to the cent. Without
    // a record (a basis the carry does not cover) the single posting stands.
    let legs: Vec<(&str, rust_decimal::Decimal)> = match result.reserve_movements.get(basis) {
        Some(mv) => {
            let release = checked_decimal(
                mv.release,
                &format!("{basis} reserve release"),
                result.month,
            )?;
            let true_up = checked_decimal(
                mv.true_up,
                &format!("{basis} reserve true-up"),
                result.month,
            )?;
            let accrual = total
                .checked_sub(release)
                .and_then(|d| d.checked_sub(true_up))
                .ok_or_else(|| {
                    ActuarialError::Validation(format!(
                        "decimal overflow computing {basis} reserve accrual in block month {} \
                         (total={total}, release={release}, true_up={true_up})",
                        result.month
                    ))
                })?;
            vec![
                ("release", release),
                ("accrual", accrual),
                ("true-up", true_up),
            ]
        }
        None => vec![("change", total)],
    };
    let tag = Some(basis.to_string());
    let mut entries = Vec::with_capacity(6);
    for (kind, signed) in legs {
        if signed.is_zero() {
            continue;
        }
        let amount = signed.abs();
        let (dr, cr) = if signed.is_sign_positive() {
            (expense, liability)
        } else {
            (liability, expense)
        };
        let memo = Some(format!("{basis} reserve {kind}"));
        entries.push(
            GeneratedJournalEntry::debit(dr, amount, memo.clone())
                .from_emitter(emitter.clone())
                .tagged(tag.clone()),
        );
        entries.push(
            GeneratedJournalEntry::credit(cr, amount, memo)
                .from_emitter(emitter.clone())
                .tagged(tag.clone()),
        );
    }
    Ok(entries)
}

/// The mapping keys of par WL's dividend liability (`spec/par-wl` T-301):
/// the liability, and the dividend expense its change accrues to.
pub const DIVIDEND_LIABILITY_KEY: &str = "dividend_liability";
pub const DIVIDEND_ACCRUAL_KEY: &str = "dividend_accrual";

/// The change in par WL's dividend liability for a block-month (REQ-603):
/// the dividend earned so far this policy year, accrued DR the dividend
/// expense / CR the liability as it grows, and reversed as it is paid at the
/// anniversary. Dividends incurred are then the dividends paid or applied
/// plus this change. Posts only where the mapping names both keys.
///
/// Fails loudly with `ActuarialError::Validation` if the dividend liability
/// balance or change is non-finite or overflows `Decimal` (REQ-104).
pub fn dividend_liability_entries(
    result: &MonthlyBlockResult,
    previous: Option<&MonthlyBlockResult>,
    mappings: &ExtensibleAccountMappings,
    emitter: &Emitter,
) -> ActuarialResult<Vec<GeneratedJournalEntry>> {
    let account = |key: &str| {
        mappings
            .category_accounts
            .get(&CashFlowCategory::Custom(key.to_string()))
            .map(|m| m.account)
    };
    let (Some(liability), Some(expense)) = (
        account(DIVIDEND_LIABILITY_KEY),
        account(DIVIDEND_ACCRUAL_KEY),
    ) else {
        return Ok(Vec::new());
    };
    let level = |r: &MonthlyBlockResult| r.par_wl.dividend_liability;
    let curr = level(result);
    let prev = previous.map_or(0.0, level);
    if !curr.is_finite() || !prev.is_finite() {
        return Err(ActuarialError::Validation(format!(
            "non-finite dividend liability balance in block month {} (curr={curr}, prev={prev})",
            result.month
        )));
    }
    let change = curr - prev;
    let amount = checked_decimal(change.abs(), "dividend liability change", result.month)?;
    if amount.is_zero() {
        return Ok(Vec::new());
    }
    let (dr, cr) = if change > 0.0 {
        (expense, liability)
    } else {
        (liability, expense)
    };
    let memo = Some("dividend liability change".to_string());
    let tag = Some("accrual".to_string());
    Ok(vec![
        GeneratedJournalEntry::debit(dr, amount, memo.clone())
            .from_emitter(emitter.clone())
            .tagged(tag.clone()),
        GeneratedJournalEntry::credit(cr, amount, memo)
            .from_emitter(emitter.clone())
            .tagged(tag),
    ])
}

/// The mapping key naming the account an ISWL side fund's opening balance is
/// funded from (`spec/iswl` T-301): the deposit account its premiums go to.
pub const FUND_OPENING_KEY: &str = "fund_opening";

/// The mapping key naming the account par WL's opening deposits are funded
/// from (`spec/par-wl` T-301).
pub const DEPOSIT_OPENING_KEY: &str = "deposit_opening";

/// The mapping key naming the account the whole-life loans in force at the
/// extract are opened against (`spec/policy-loans` D-10, T-301).
pub const LOAN_OPENING_KEY: &str = "loan_opening";

/// The opening balance of a block's side fund, on the block's first row only.
/// Thereafter the fund moves only by its items, so the liability's running
/// balance is the fund. Posts only where the mapping names `fund_opening`,
/// which only the ISWL sections do. Two legs:
/// - the positive funds in force, DR the deposit account / CR the fund
///   liability;
/// - what the negative funds owe (`total_side_fund_owed`), DR the fund
///   liability / CR the uncollected-charges account. A negative fund carried
///   in is charges assessed and never recognised, so it opens there, and a
///   later collection or release comes out of a balance that holds it
///   (actuary, 2026-11-03).
///
/// Net, the liability opens at the unfloored fund (`total_side_fund`).
///
/// Par WL's deposits open the same way where the mapping names
/// `deposit_opening`: DR it / CR the deposit liability, by the deposits in
/// force (`total_account_value`, which for par WL is its deposits).
///
/// Fails loudly with `ActuarialError::Validation` if any opening balance is
/// non-finite or overflows `Decimal` (REQ-104).
pub fn fund_opening_entries(
    result: &MonthlyBlockResult,
    previous: Option<&MonthlyBlockResult>,
    mappings: &ExtensibleAccountMappings,
    emitter: &Emitter,
) -> ActuarialResult<Vec<GeneratedJournalEntry>> {
    if previous.is_some() {
        return Ok(Vec::new());
    }
    let account = |key: &str| {
        mappings
            .category_accounts
            .get(&CashFlowCategory::Custom(key.to_string()))
            .map(|m| m.account)
    };
    // The fund and deposit legs open a liability; the loan leg does not.
    let fund = mappings.counterpart_account(actuarial_math::product::Counterpart::PolicyLiability);
    let mut entries = Vec::new();
    let month = result.month;
    let mut post = |level: f64, dr, cr, memo: &str, tag: &str| -> ActuarialResult<()> {
        let amount = checked_decimal(level.abs(), memo, month)?;
        if amount.is_zero() {
            return Ok(());
        }
        let (dr, cr) = if level > 0.0 { (dr, cr) } else { (cr, dr) };
        let memo = Some(memo.to_string());
        let tag = Some(tag.to_string());
        entries.push(
            GeneratedJournalEntry::debit(dr, amount, memo.clone())
                .from_emitter(emitter.clone())
                .tagged(tag.clone()),
        );
        entries.push(
            GeneratedJournalEntry::credit(cr, amount, memo)
                .from_emitter(emitter.clone())
                .tagged(tag),
        );
        Ok(())
    };
    if let (Some(deposit), Some(fund)) = (account(FUND_OPENING_KEY), fund) {
        let owed = result.total_side_fund_owed;
        if !result.total_side_fund.is_finite() || !owed.is_finite() {
            return Err(ActuarialError::Validation(format!(
                "non-finite side fund opening balance in block month {month} \
                 (total_side_fund={}, total_side_fund_owed={owed})",
                result.total_side_fund
            )));
        }
        let uncollected =
            account(actuarial_math::product::ProjectionItem::UncollectedFundCharges.field_name());
        // Without an uncollected-charges account the owed leg has nowhere to
        // go, so the deposit leg carries the net fund as it did before the
        // split.
        let (positive, owed) = match uncollected {
            Some(_) => (result.total_side_fund + owed, owed),
            None => (result.total_side_fund, 0.0),
        };
        const MEMO: &str = "side fund opening balance";
        post(positive, deposit, fund, MEMO, FUND_OPENING_KEY)?;
        if let Some(uncollected) = uncollected {
            post(owed, fund, uncollected, MEMO, FUND_OPENING_KEY)?;
        }
    }
    // The whole-life loans in force at the extract (`spec/policy-loans`
    // D-10): DR the loan asset / CR the opening account, so the asset's
    // running balance is the loans in force from the first row. UL's
    // sections name no `loan_opening`, so this posts only where a whole-life
    // section offering loans does.
    if let (Some(opening), Some(asset)) = (
        account(LOAN_OPENING_KEY),
        mappings.counterpart_account(actuarial_math::product::Counterpart::PolicyLoan),
    ) {
        post(
            result.total_policy_loans,
            asset,
            opening,
            "policy loans opening balance",
            LOAN_OPENING_KEY,
        )?;
    }
    // Par WL's deposits (`spec/par-wl` T-301): the dividend accumulations
    // and premium-reduction deposits in force, which are its account value,
    // DR the opening account / CR the deposit liability.
    if let (Some(opening), Some(fund)) = (account(DEPOSIT_OPENING_KEY), fund) {
        post(
            result.total_account_value,
            opening,
            fund,
            "dividend accumulations opening balance",
            DEPOSIT_OPENING_KEY,
        )?;
    }
    Ok(entries)
}

pub fn memo_entries(
    result: &MonthlyBlockResult,
    previous: Option<&MonthlyBlockResult>,
    mappings: &ExtensibleAccountMappings,
    emitter: &Emitter,
) -> ActuarialResult<Vec<GeneratedJournalEntry>> {
    let Some(offset) = mappings.memo_offset else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::new();

    for quantity in MemoQuantity::ALL {
        let Some(account) = mappings.memo_accounts.get(quantity.mapping_key()).copied() else {
            continue;
        };
        let curr = quantity.level(result);
        let prev = previous.map_or(0.0, |p| quantity.level(p));
        if !curr.is_finite() || !prev.is_finite() {
            return Err(ActuarialError::Validation(format!(
                "non-finite memo quantity '{}' in block month {} (curr={curr}, prev={prev})",
                quantity.tag(),
                result.month
            )));
        }
        let change = curr - prev;
        if !change.is_finite() {
            return Err(ActuarialError::Validation(format!(
                "non-finite memo quantity '{}' change ({change}) in block month {}",
                quantity.tag(),
                result.month
            )));
        }
        if change.abs() < 1e-10 {
            continue;
        }
        let amount = checked_decimal(
            change.abs(),
            &format!("memo quantity '{}'", quantity.tag()),
            result.month,
        )?;

        let tag = Some(quantity.tag().to_string());
        let (dr, cr) = if change > 0.0 {
            (account, offset)
        } else {
            (offset, account)
        };
        entries.push(
            GeneratedJournalEntry::debit(dr, amount, Some(format!("{} memo", quantity.tag())))
                .from_emitter(emitter.clone())
                .tagged(tag.clone()),
        );
        entries.push(
            GeneratedJournalEntry::credit(cr, amount, Some(format!("{} memo", quantity.tag())))
                .from_emitter(emitter.clone())
                .tagged(tag),
        );
    }

    // The flows: the month's amount itself, not a change.
    for flow in MemoFlow::ALL {
        let Some(account) = mappings.memo_accounts.get(flow.mapping_key()).copied() else {
            continue;
        };
        let value = flow.amount(result);
        if !value.is_finite() {
            return Err(ActuarialError::Validation(format!(
                "non-finite memo flow '{}' ({value}) in block month {}",
                flow.tag(),
                result.month
            )));
        }
        if value.abs() < 1e-10 {
            continue;
        }
        let amount = checked_decimal(
            value.abs(),
            &format!("memo flow '{}'", flow.tag()),
            result.month,
        )?;
        let tag = Some(flow.tag().to_string());
        let (dr, cr) = if value > 0.0 {
            (account, offset)
        } else {
            (offset, account)
        };
        let memo = Some(format!("{} memo", flow.tag()));
        entries.push(
            GeneratedJournalEntry::debit(dr, amount, memo.clone())
                .from_emitter(emitter.clone())
                .tagged(tag.clone()),
        );
        entries.push(
            GeneratedJournalEntry::credit(cr, amount, memo)
                .from_emitter(emitter.clone())
                .tagged(tag),
        );
    }
    Ok(entries)
}

/// Check if a block's cash flows have any non-zero values.
///
/// The maturity endowment is emitted as `CashFlowCategory::MaturityBenefit`;
/// with no account mapped for it (the chart carries no maturity-benefit code
/// yet) `generate_transactions_from_cash_flows` skips it, so until that
/// mapping exists the endowment leaves the asset portfolio via `net_cash_flow`
/// without a ledger posting. Recorded as a follow-up in
/// `completed_features.md` (audit-workbook entry).
fn has_nonzero_cash_flows(cf: &super::types::BlockCashFlows) -> bool {
    // The item map first — it covers the four named benefit/premium fields and
    // the fifteen that have no named field. Listing the named ones here was a
    // second narrowing hiding behind the first: a block-month whose only
    // activity was a COI charge read as empty and never reached the generator,
    // so even a mapped `coi_charge` would have posted nothing.
    //
    // `expenses_paid` stays named because it is block overhead, not an item.
    cf.items.values().any(|amount| *amount != 0.0) || cf.expenses_paid != 0.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alm::types::{AssetPortfolio, BlockCashFlows};
    use crate::{Account, AccountType};
    use actuarial_math::product::ProjectionItem;
    use chrono::Utc;
    use rust_decimal::Decimal;
    use std::collections::HashMap;

    /// Build a test chart of accounts with the standard ALM accounts.
    fn test_chart() -> (ChartOfAccounts, HashMap<&'static str, Uuid>) {
        let now = Utc::now();
        let mut ids = HashMap::new();

        let accounts: Vec<Account> = [
            ("A1010", "Cash", AccountType::Asset),
            ("R4010", "Premium Revenue", AccountType::Revenue),
            ("X5010", "Death Claims", AccountType::Expense),
            ("X5060", "Surrender Benefits Paid", AccountType::Expense),
            (
                "X5040",
                "General and Administrative Expense",
                AccountType::Expense,
            ),
            ("X5050", "Maturity Benefits Paid", AccountType::Expense),
            (
                "R4030",
                "Realized Capital Gains (Losses)",
                AccountType::Revenue,
            ),
            ("A1090", "Suspense", AccountType::Asset),
            (
                "L2060",
                "Policyholder Account Values",
                AccountType::Liability,
            ),
            ("A1150", "Policy Loans", AccountType::Asset),
        ]
        .iter()
        .map(|(code, desc, acct_type)| {
            let id = Uuid::new_v4();
            ids.insert(*code, id);
            Account {
                id,
                account_code: code.to_string(),
                description: desc.to_string(),
                account_type: *acct_type,
                is_active: true,
                created_at: now,
                updated_at: now,
            }
        })
        .collect();

        (ChartOfAccounts::from_accounts(accounts), ids)
    }

    fn test_mappings(ids: &HashMap<&str, Uuid>) -> ExtensibleAccountMappings {
        ExtensibleAccountMappings::new(ids["A1010"])
            .with_mapping(CashFlowCategory::PremiumReceived, ids["R4010"])
            // Premium reaches the ALM ledger partitioned by duration; both
            // halves post to R4010, which is where it posted as one item.
            .with_mapping(
                CashFlowCategory::Custom("first_year_premium".to_string()),
                ids["R4010"],
            )
            .with_mapping(
                CashFlowCategory::Custom("renewal_premium".to_string()),
                ids["R4010"],
            )
            .with_mapping(CashFlowCategory::DeathClaim, ids["X5010"])
            .with_mapping(CashFlowCategory::SurrenderBenefit, ids["X5060"])
            .with_mapping(
                CashFlowCategory::Custom("block_overhead".to_string()),
                ids["X5040"],
            )
            .with_mapping(CashFlowCategory::RealizedCapitalGainLoss, ids["R4030"])
            .with_mapping(CashFlowCategory::MaturityBenefit, ids["X5050"])
            .with_suspense(ids["A1090"])
            .with_counterpart(
                actuarial_math::product::Counterpart::PolicyLiability,
                ids["L2060"],
            )
            .with_counterpart(
                actuarial_math::product::Counterpart::PolicyLoan,
                ids["A1150"],
            )
    }

    fn make_result(
        month: u32,
        premiums: f64,
        claims: f64,
        surrenders: f64,
        expenses: f64,
    ) -> MonthlyBlockResult {
        MonthlyBlockResult {
            reserve_movements: Default::default(),
            by_product: Default::default(),
            month,
            credited_rate: 0.04,
            earned_rate: 0.045,
            cash_flows: {
                // Through `set_item`, so the map and the named fields agree —
                // the generator reads the map.
                let mut cf = BlockCashFlows {
                    expenses_paid: expenses,
                    net_cash_flow: premiums - claims - surrenders - expenses,
                    ..Default::default()
                };
                cf.set_item(ProjectionItem::FirstYearPremium, premiums);
                cf.set_item(ProjectionItem::DeathClaims, claims);
                cf.set_item(ProjectionItem::SurrenderBenefits, surrenders);
                cf
            },
            ending_asset_portfolio: AssetPortfolio::new(1_000_000.0),
            total_account_value: 500_000.0,
            total_reserves: HashMap::new(),
            total_policy_loans: 0.0,
            policy_count: 10,
            total_eom_inforce: 10.0,
            total_face_amount: 0.0,
            total_surrender_value: 0.0,
            total_guaranteed_cash_value: 0.0,
            total_side_fund: 0.0,
            total_side_fund_owed: 0.0,
            par_wl: Default::default(),
            realized_gains: 0.0,
            va_greeks: None,
            ul_greeks: None,
            hedge_attribution: None,
            reinsurance: None,
        }
    }

    /// spec/variable-annuity FR-5: a variable annuity's fund growth is
    /// signed. A falling month posts the VUL swap — the growth account is
    /// credited and the liability debited — and the journal still balances.
    #[test]
    fn negative_fund_growth_reverses_the_growth_entry_and_balances() {
        let (chart, ids) = test_chart();
        let mappings = test_mappings(&ids).with_mapping(
            CashFlowCategory::Custom("interest_credited".to_string()),
            ids["X5040"],
        );
        let mut result = make_result(1, 0.0, 0.0, 0.0, 0.0);
        result
            .cash_flows
            .set_item(ProjectionItem::InterestCredited, -1_250.0);
        result.cash_flows.net_cash_flow = 0.0;
        let config = AlmTransactionConfig {
            account_mappings: mappings,
            projection_run_id: None,
            block_id: Uuid::new_v4(),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        };
        let txns = generate_alm_transactions(&[result], &config, &chart).unwrap();
        let growth = chart.get_by_id(&ids["X5040"]).unwrap().account_code.clone();
        let liability = chart.get_by_id(&ids["L2060"]).unwrap().account_code.clone();
        // The generator keeps the sign on the entry: a falling month is the
        // same two sides with negative amounts, whose NET is the VUL swap —
        // the growth account net-credited, the liability net-debited.
        let mut debits = Decimal::ZERO;
        let mut credits = Decimal::ZERO;
        let mut growth_net = Decimal::ZERO;
        let mut liability_net = Decimal::ZERO;
        for t in &txns {
            for e in &t.entries {
                debits += e.debit;
                credits += e.credit;
                if e.account_code == growth {
                    growth_net += e.debit - e.credit;
                }
                if e.account_code == liability {
                    liability_net += e.debit - e.credit;
                }
            }
        }
        assert_eq!(debits, credits, "balanced");
        assert_eq!(growth_net, Decimal::from(-1_250), "growth net-credited");
        assert_eq!(liability_net, Decimal::from(1_250), "liability net-debited");
    }

    #[test]
    fn generates_transactions_for_block_months() {
        let (chart, ids) = test_chart();
        let mappings = test_mappings(&ids);
        let block_id = Uuid::new_v4();
        let start_date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();

        let results = vec![
            make_result(0, 5000.0, 500.0, 200.0, 100.0),
            make_result(1, 5000.0, 300.0, 0.0, 100.0),
        ];

        let config = AlmTransactionConfig {
            account_mappings: mappings,
            projection_run_id: None,
            block_id,
            projection_start_date: start_date,
        };

        let txns = generate_alm_transactions(&results, &config, &chart).unwrap();
        assert_eq!(txns.len(), 2);

        // Each transaction should have entries that balance
        for txn in &txns {
            let total_debit: Decimal = txn.entries.iter().map(|e| e.debit).sum();
            let total_credit: Decimal = txn.entries.iter().map(|e| e.credit).sum();
            assert_eq!(
                total_debit, total_credit,
                "Transaction must balance: debits={} credits={}",
                total_debit, total_credit
            );
            assert!(txn.entries.len() >= 2, "Must have at least 2 entries");
        }

        // First transaction should be dated 2025-01-01
        assert_eq!(txns[0].projection_date, start_date);
        // Second should be dated 2025-02-01
        assert_eq!(
            txns[1].projection_date,
            NaiveDate::from_ymd_opt(2025, 2, 1).unwrap()
        );
    }

    /// R5 REQ-432: realized G/L maps sign-aware — gain = DR Cash/CR R4030,
    /// loss = DR R4030/CR Cash; amounts always positive; balanced.
    #[test]
    fn realized_gl_transactions_are_sign_aware() {
        let (chart, ids) = test_chart();
        let block_id = Uuid::new_v4();
        let start_date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();

        let mut gain = make_result(0, 0.0, 0.0, 0.0, 0.0);
        gain.realized_gains = 1_500.0;
        let mut loss = make_result(1, 0.0, 0.0, 0.0, 0.0);
        loss.realized_gains = -2_000.0;

        let config = AlmTransactionConfig {
            account_mappings: test_mappings(&ids),
            projection_run_id: None,
            block_id,
            projection_start_date: start_date,
        };
        let txns = generate_alm_transactions(&[gain, loss], &config, &chart).unwrap();
        assert_eq!(txns.len(), 2);

        // Gain: DR A1010 (cash) / CR R4030.
        let g = &txns[0];
        let dr = g.entries.iter().find(|e| e.debit > Decimal::ZERO).unwrap();
        let cr = g.entries.iter().find(|e| e.credit > Decimal::ZERO).unwrap();
        assert_eq!(dr.account_code, "A1010");
        assert_eq!(cr.account_code, "R4030");
        assert_eq!(dr.debit, Decimal::new(1500, 0));

        // Loss: DR R4030 / CR A1010, positive 2000.
        let l = &txns[1];
        let dr = l.entries.iter().find(|e| e.debit > Decimal::ZERO).unwrap();
        let cr = l.entries.iter().find(|e| e.credit > Decimal::ZERO).unwrap();
        assert_eq!(dr.account_code, "R4030");
        assert_eq!(cr.account_code, "A1010");
        assert_eq!(dr.debit, Decimal::new(2000, 0));

        for txn in &txns {
            let d: Decimal = txn.entries.iter().map(|e| e.debit).sum();
            let c: Decimal = txn.entries.iter().map(|e| e.credit).sum();
            assert_eq!(d, c, "must balance");
        }
    }

    /// The point of PR-3: a COI charge computed by the march now reaches the
    /// ledger. With no revenue account chosen for it yet it lands in suspense —
    /// visible, with an amount attached — against the policyholder account
    /// value, never cash.
    #[test]
    fn a_coi_charge_reaches_the_ledger_and_lands_in_suspense() {
        let (chart, ids) = test_chart();
        let mut r = make_result(0, 1_000.0, 0.0, 0.0, 0.0);
        r.cash_flows.set_item(ProjectionItem::CoiCharge, 125.0);

        let config = AlmTransactionConfig {
            account_mappings: test_mappings(&ids),
            projection_run_id: None,
            block_id: Uuid::new_v4(),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        };
        let txns = generate_alm_transactions(&[r], &config, &chart).unwrap();

        let net = |code: &str| -> Decimal {
            txns.iter()
                .flat_map(|t| t.entries.iter())
                .filter(|e| e.account_code == code)
                .map(|e| e.debit - e.credit)
                .sum()
        };

        assert_eq!(net("A1090"), Decimal::from(-125), "COI credits suspense");
        assert_eq!(net("L2060"), Decimal::from(125), "against account value");
        assert_eq!(
            net("A1010"),
            Decimal::from(1_000),
            "cash moves for the premium only — a COI charge is not a payment"
        );
    }

    /// The maturity endowment posts as an outgo: DR X5050 (Maturity Benefits
    /// Paid) / CR cash, and a month whose only flow is the endowment still
    /// generates a transaction.
    #[test]
    fn maturity_benefit_posts_to_x5050() {
        let (chart, ids) = test_chart();
        let block_id = Uuid::new_v4();
        let start_date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();

        let mut matured = make_result(359, 0.0, 0.0, 0.0, 0.0);
        matured
            .cash_flows
            .set_item(ProjectionItem::MaturityBenefit, 21_621.04);
        matured.cash_flows.net_cash_flow = -21_621.04;

        let config = AlmTransactionConfig {
            account_mappings: test_mappings(&ids),
            projection_run_id: None,
            block_id,
            projection_start_date: start_date,
        };
        let txns = generate_alm_transactions(&[matured], &config, &chart).unwrap();
        assert_eq!(txns.len(), 1, "a maturity-only month must post");
        let t = &txns[0];
        let dr = t.entries.iter().find(|e| e.debit > Decimal::ZERO).unwrap();
        let cr = t.entries.iter().find(|e| e.credit > Decimal::ZERO).unwrap();
        assert_eq!(dr.account_code, "X5050");
        assert_eq!(cr.account_code, "A1010");
        assert_eq!(dr.debit, Decimal::new(2_162_104, 2));
        assert_eq!(dr.debit, cr.credit, "must balance");
    }

    #[test]
    fn skips_zero_cash_flow_months() {
        let (chart, ids) = test_chart();
        let mappings = test_mappings(&ids);
        let block_id = Uuid::new_v4();
        let start_date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();

        let results = vec![
            make_result(0, 5000.0, 500.0, 0.0, 100.0),
            make_result(1, 0.0, 0.0, 0.0, 0.0), // all zeros
            make_result(2, 3000.0, 200.0, 0.0, 50.0),
        ];

        let config = AlmTransactionConfig {
            account_mappings: mappings,
            projection_run_id: None,
            block_id,
            projection_start_date: start_date,
        };

        let txns = generate_alm_transactions(&results, &config, &chart).unwrap();
        assert_eq!(txns.len(), 2, "Should skip month with zero cash flows");
    }

    #[test]
    fn empty_results_returns_empty() {
        let (chart, ids) = test_chart();
        let mappings = test_mappings(&ids);
        let config = AlmTransactionConfig {
            account_mappings: mappings,
            projection_run_id: None,
            block_id: Uuid::new_v4(),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        };

        let txns = generate_alm_transactions(&[], &config, &chart).unwrap();
        assert!(txns.is_empty());
    }

    #[test]
    fn projection_run_id_propagates() {
        let (chart, ids) = test_chart();
        let mappings = test_mappings(&ids);
        let run_id = Uuid::new_v4();

        let results = vec![make_result(0, 5000.0, 500.0, 0.0, 100.0)];
        let config = AlmTransactionConfig {
            account_mappings: mappings,
            projection_run_id: Some(run_id),
            block_id: Uuid::new_v4(),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        };

        let txns = generate_alm_transactions(&results, &config, &chart).unwrap();
        assert_eq!(txns[0].projection_run_id, Some(run_id));
    }

    #[test]
    fn add_months_basic() {
        let base = NaiveDate::from_ymd_opt(2025, 1, 15).unwrap();
        assert_eq!(
            add_months_to_date(base, 0),
            NaiveDate::from_ymd_opt(2025, 1, 15).unwrap()
        );
        assert_eq!(
            add_months_to_date(base, 1),
            NaiveDate::from_ymd_opt(2025, 2, 15).unwrap()
        );
        assert_eq!(
            add_months_to_date(base, 12),
            NaiveDate::from_ymd_opt(2026, 1, 15).unwrap()
        );
    }

    #[test]
    fn add_months_clamps_day() {
        let base = NaiveDate::from_ymd_opt(2025, 1, 31).unwrap();
        // Jan 31 + 1 month → Feb 28 (2025 is not a leap year)
        assert_eq!(
            add_months_to_date(base, 1),
            NaiveDate::from_ymd_opt(2025, 2, 28).unwrap()
        );
    }

    #[test]
    fn source_is_alm_projection() {
        let (chart, ids) = test_chart();
        let mappings = test_mappings(&ids);
        let results = vec![make_result(0, 1000.0, 0.0, 0.0, 0.0)];
        let config = AlmTransactionConfig {
            account_mappings: mappings,
            projection_run_id: None,
            block_id: Uuid::new_v4(),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        };

        let txns = generate_alm_transactions(&results, &config, &chart).unwrap();
        assert_eq!(txns[0].source, "alm_projection");
    }

    #[test]
    fn deprecated_expense_charge_mapping_books_block_overhead_without_suspense() {
        let (chart, ids) = test_chart();
        let legacy_mappings = ExtensibleAccountMappings::new(ids["A1010"])
            .with_mapping(
                CashFlowCategory::Custom("expense_charge".to_string()),
                ids["X5040"],
            )
            .with_suspense(ids["A1090"]);

        let results = vec![make_result(0, 0.0, 0.0, 0.0, 250.0)];
        let cfg = AlmTransactionConfig {
            account_mappings: legacy_mappings,
            projection_run_id: None,
            block_id: Uuid::new_v4(),
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        };
        let txns = generate_alm_transactions(&results, &cfg, &chart).expect("generates cleanly");
        assert_eq!(txns.len(), 1);
        assert!(
            txns[0].entries.iter().any(
                |e| e.account_code == "X5040" && e.debit == rust_decimal::Decimal::from(250u32)
            ),
            "deprecated expense_charge mapping must route block_overhead to X5040"
        );
        assert!(
            txns[0].entries.iter().all(|e| e.account_code != "A1090"),
            "must never post block_overhead to suspense A1090"
        );
    }
}

/// Memo postings carry levels through a ledger that accumulates.
#[cfg(test)]
mod memo_tests {
    use super::*;
    use crate::alm::types::AssetPortfolio;
    use rust_decimal::prelude::ToPrimitive;
    use std::collections::HashMap;

    const MEMO_AV: Uuid = Uuid::from_u128(30614000);
    const MEMO_LIVES: Uuid = Uuid::from_u128(30619500);
    const MEMO_FACE: Uuid = Uuid::from_u128(30616020);
    const OFFSET: Uuid = Uuid::from_u128(619590);

    fn mappings() -> ExtensibleAccountMappings {
        ExtensibleAccountMappings::new(Uuid::from_u128(1))
            .with_memo("memo_account_value", MEMO_AV, OFFSET)
            .with_memo("memo_lives_in_force", MEMO_LIVES, OFFSET)
            .with_memo("memo_face_amount", MEMO_FACE, OFFSET)
    }

    fn at(month: u32, av: f64, lives: f64) -> MonthlyBlockResult {
        at_with_face(month, av, lives, 0.0)
    }

    fn at_with_face(month: u32, av: f64, lives: f64, face: f64) -> MonthlyBlockResult {
        MonthlyBlockResult {
            reserve_movements: Default::default(),
            month,
            credited_rate: 0.04,
            earned_rate: 0.045,
            cash_flows: crate::alm::types::BlockCashFlows::default(),
            by_product: Default::default(),
            ending_asset_portfolio: AssetPortfolio::new(0.0),
            total_account_value: av,
            total_reserves: HashMap::new(),
            total_policy_loans: 0.0,
            policy_count: 1,
            total_eom_inforce: lives,
            total_face_amount: face,
            total_surrender_value: 0.0,
            total_guaranteed_cash_value: 0.0,
            total_side_fund: 0.0,
            total_side_fund_owed: 0.0,
            par_wl: Default::default(),
            realized_gains: 0.0,
            va_greeks: None,
            ul_greeks: None,
            hedge_attribution: None,
            reinsurance: None,
        }
    }

    fn emitter() -> Emitter {
        Emitter::new(EmitterKind::AlmBlock, "test_block")
    }

    /// The whole reason memo postings carry the CHANGE. Walk a sequence of
    /// levels, accumulate every posting, and the running balance must equal the
    /// level at each month — which posting the level itself would not do, since
    /// a ledger sums and a level does not.
    #[test]
    fn the_running_balance_equals_the_level() {
        let m = mappings();
        let levels = [100_000.0, 103_500.0, 99_200.0, 99_200.0, 140_000.0];
        let mut balance = 0.0;
        let mut previous: Option<MonthlyBlockResult> = None;

        for (i, av) in levels.iter().enumerate() {
            let now = at(i as u32, *av, 1.0);
            for e in memo_entries(&now, previous.as_ref(), &m, &emitter()).unwrap() {
                if e.account_id == MEMO_AV {
                    balance += e.debit.to_f64().unwrap_or(0.0) - e.credit.to_f64().unwrap_or(0.0);
                }
            }
            assert!(
                (balance - av).abs() < 1e-6,
                "month {i}: balance {balance} should equal the level {av}"
            );
            previous = Some(now);
        }
    }

    /// A memo posting balances on its own, so `is_balanced` needs no exception
    /// for it. That is what buys the absence of a special case.
    #[test]
    fn memo_entries_balance_themselves() {
        let entries = memo_entries(&at(1, 50_000.0, 0.9), None, &mappings(), &emitter()).unwrap();
        assert!(!entries.is_empty());
        let dr: rust_decimal::Decimal = entries.iter().map(|e| e.debit).sum();
        let cr: rust_decimal::Decimal = entries.iter().map(|e| e.credit).sum();
        assert_eq!(dr, cr);
    }

    /// A level that did not move posts nothing. A ledger full of zero-change
    /// entries is noise, and 360 months of it per block is a lot of noise.
    #[test]
    fn an_unchanged_level_posts_nothing() {
        let a = at(1, 100.0, 1.0);
        let b = at(2, 100.0, 1.0);
        assert!(
            memo_entries(&b, Some(&a), &mappings(), &emitter())
                .unwrap()
                .is_empty()
        );
    }

    /// A falling level reverses the entry, so the balance can come down.
    #[test]
    fn a_falling_level_reverses_the_posting() {
        let a = at(1, 100.0, 1.0);
        let b = at(2, 60.0, 1.0);
        let entries = memo_entries(&b, Some(&a), &mappings(), &emitter()).unwrap();
        let memo: Vec<_> = entries.iter().filter(|e| e.account_id == MEMO_AV).collect();
        assert_eq!(memo.len(), 1);
        assert!(
            memo[0].credit > rust_decimal::Decimal::ZERO,
            "a fall credits it"
        );
    }

    /// No offset declared means no memo posting at all — the feature is opt-in,
    /// and a run that says nothing about it gets exactly today's ledger.
    #[test]
    fn without_an_offset_nothing_posts() {
        let bare = ExtensibleAccountMappings::new(Uuid::from_u128(1));
        assert!(
            memo_entries(&at(1, 100.0, 1.0), None, &bare, &emitter())
                .unwrap()
                .is_empty()
        );
    }

    /// Both quantities are tagged, so one offset account stays decomposable.
    #[test]
    fn each_quantity_carries_its_tag() {
        let entries = memo_entries(&at(1, 100.0, 0.9), None, &mappings(), &emitter()).unwrap();
        let mut tags: Vec<_> = entries
            .iter()
            .filter_map(|e| e.sub_account.clone())
            .collect();
        tags.sort();
        tags.dedup();
        assert_eq!(tags, vec!["account_value", "lives_in_force"]);
    }

    /// Insurance in force follows the same change-posting rule as the rest of
    /// the series. It is listed separately because it is the quantity a
    /// statutory in-force exhibit is built from, and a memo account that
    /// drifted from the level would be silently wrong there.
    #[test]
    fn insurance_in_force_accumulates_to_the_level() {
        let m = mappings();
        let faces = [5_000_000.0, 4_900_000.0, 4_900_000.0, 4_100_000.0];
        let mut balance = 0.0;
        let mut previous: Option<MonthlyBlockResult> = None;

        for (i, face) in faces.iter().enumerate() {
            let now = at_with_face(i as u32, 100.0, 1.0, *face);
            for e in memo_entries(&now, previous.as_ref(), &m, &emitter()).unwrap() {
                if e.account_id == MEMO_FACE {
                    assert_eq!(e.sub_account.as_deref(), Some("face_amount"));
                    balance += e.debit.to_f64().unwrap_or(0.0) - e.credit.to_f64().unwrap_or(0.0);
                }
            }
            assert!(
                (balance - face).abs() < 1e-6,
                "month {i}: balance {balance} should equal the level {face}"
            );
            previous = Some(now);
        }
    }

    /// The side fund opens in two legs, so a negative fund carried in opens
    /// as uncollected charges: DR deposit / CR fund for the positive funds,
    /// DR fund / CR uncollected for what the negative ones owe. Net, the fund
    /// opens at the unfloored fund, and the deposit carries the positive part
    /// only, so the negative fund never reaches P&L.
    #[test]
    fn a_negative_fund_carried_in_opens_as_uncollected_charges() {
        use actuarial_math::product::Counterpart;
        const DEPOSIT: Uuid = Uuid::from_u128(20514011);
        const FUND: Uuid = Uuid::from_u128(20214010);
        const UNCOLLECTED: Uuid = Uuid::from_u128(20214090);
        let m = mappings()
            .with_mapping(CashFlowCategory::Custom(FUND_OPENING_KEY.into()), DEPOSIT)
            .with_mapping(
                CashFlowCategory::Custom("uncollected_fund_charges".into()),
                UNCOLLECTED,
            )
            .with_counterpart(Counterpart::PolicyLiability, FUND);
        let mut opening = at(0, 900.0, 2.0);
        opening.total_side_fund = 900.0 - 300.0;
        opening.total_side_fund_owed = 300.0;
        let entries = fund_opening_entries(&opening, None, &m, &emitter()).unwrap();
        let balance = |id: Uuid| -> f64 {
            entries
                .iter()
                .filter(|e| e.account_id == id)
                .map(|e| (e.credit - e.debit).to_f64().unwrap())
                .sum()
        };
        assert_eq!(balance(FUND), 600.0, "the fund opens unfloored");
        assert_eq!(balance(UNCOLLECTED), 300.0, "what the negative fund owes");
        assert_eq!(balance(DEPOSIT), -900.0, "the positive funds only");
        assert!(
            fund_opening_entries(&opening, Some(&opening), &m, &emitter())
                .unwrap()
                .is_empty()
        );
    }

    fn signed(entries: &[GeneratedJournalEntry], id: Uuid) -> f64 {
        entries
            .iter()
            .filter(|e| e.account_id == id)
            .map(|e| (e.debit - e.credit).to_f64().unwrap())
            .sum()
    }

    /// Par WL's deposits open on the block's first row from `deposit_opening`,
    /// by the deposits in force, and ISWL's legs stay quiet without
    /// `fund_opening` (`spec/par-wl` T-301).
    #[test]
    fn par_wl_deposits_open_on_the_first_row() {
        use actuarial_math::product::Counterpart;
        const OPENING: Uuid = Uuid::from_u128(20514013);
        const DEPOSITS: Uuid = Uuid::from_u128(20218010);
        let m = mappings()
            .with_mapping(
                CashFlowCategory::Custom(DEPOSIT_OPENING_KEY.into()),
                OPENING,
            )
            .with_counterpart(Counterpart::PolicyLiability, DEPOSITS);
        let opening = at(0, 4_250.0, 3.0);
        let entries = fund_opening_entries(&opening, None, &m, &emitter()).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(signed(&entries, DEPOSITS), -4_250.0, "the liability opens");
        assert_eq!(signed(&entries, OPENING), 4_250.0);
        assert!(
            entries
                .iter()
                .all(|e| e.sub_account.as_deref() == Some(DEPOSIT_OPENING_KEY))
        );
        assert!(
            fund_opening_entries(&opening, Some(&opening), &m, &emitter())
                .unwrap()
                .is_empty()
        );
    }

    /// `spec/policy-loans` T-301: the whole-life loans in force open on the
    /// block's first row, DR the loan asset / CR `loan_opening`, with no
    /// liability counterpart needed; nothing after the first row, and nothing
    /// where the section names no `loan_opening` (every UL section).
    #[test]
    fn whole_life_loans_open_on_the_first_row() {
        use actuarial_math::product::Counterpart;
        const OPENING: Uuid = Uuid::from_u128(20412500);
        const ASSET: Uuid = Uuid::from_u128(20112500);
        let m = mappings()
            .with_mapping(CashFlowCategory::Custom(LOAN_OPENING_KEY.into()), OPENING)
            .with_counterpart(Counterpart::PolicyLoan, ASSET);
        let mut opening = at(0, 0.0, 3.0);
        opening.total_policy_loans = 53_050.0;
        let entries = fund_opening_entries(&opening, None, &m, &emitter()).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(signed(&entries, ASSET), 53_050.0, "the asset opens");
        assert_eq!(signed(&entries, OPENING), -53_050.0);
        assert!(
            entries
                .iter()
                .all(|e| e.sub_account.as_deref() == Some(LOAN_OPENING_KEY))
        );
        assert!(
            fund_opening_entries(&opening, Some(&opening), &m, &emitter())
                .unwrap()
                .is_empty()
        );
        let ul = mappings().with_counterpart(Counterpart::PolicyLoan, ASSET);
        assert!(
            fund_opening_entries(&opening, None, &ul, &emitter())
                .unwrap()
                .is_empty()
        );
    }

    /// The dividend liability accrues by its change: up through the year,
    /// back out at the anniversary that pays it, so its running balance is
    /// the dividend earned so far and the expense nets to what was paid.
    #[test]
    fn the_dividend_liability_accrues_and_reverses() {
        const LIABILITY: Uuid = Uuid::from_u128(20218000);
        const DIVIDENDS: Uuid = Uuid::from_u128(20518000);
        let m = mappings()
            .with_mapping(
                CashFlowCategory::Custom(DIVIDEND_LIABILITY_KEY.into()),
                LIABILITY,
            )
            .with_mapping(
                CashFlowCategory::Custom(DIVIDEND_ACCRUAL_KEY.into()),
                DIVIDENDS,
            );
        let levels = [0.0, 10.0, 20.0, 30.0, 0.0, 10.0];
        let mut balance = 0.0;
        let mut previous: Option<MonthlyBlockResult> = None;
        for (i, level) in levels.iter().enumerate() {
            let mut now = at(i as u32, 0.0, 1.0);
            now.par_wl.dividend_liability = *level;
            let entries =
                dividend_liability_entries(&now, previous.as_ref(), &m, &emitter()).unwrap();
            assert_eq!(signed(&entries, LIABILITY), -signed(&entries, DIVIDENDS));
            assert!(
                entries
                    .iter()
                    .all(|e| e.sub_account.as_deref() == Some("accrual"))
            );
            balance -= signed(&entries, LIABILITY);
            assert!(
                (balance - level).abs() < 1e-9,
                "month {i}: {balance} vs {level}"
            );
            previous = Some(now);
        }
        // Without both keys nothing posts: every other product.
        let mut now = at(1, 0.0, 1.0);
        now.par_wl.dividend_liability = 10.0;
        assert!(
            dividend_liability_entries(&now, None, &mappings(), &emitter())
                .unwrap()
                .is_empty()
        );
    }

    /// A memo FLOW posts the month's amount, not its change, so the running
    /// balance is the amount to date; the PUA face in force is a level and
    /// posts its change.
    #[test]
    fn memo_flows_post_the_amount_and_the_pua_face_its_change() {
        const BOUGHT: Uuid = Uuid::from_u128(20616021);
        const IN_FORCE: Uuid = Uuid::from_u128(20616023);
        let m = mappings()
            .with_memo(MemoFlow::PuaFaceBought.mapping_key(), BOUGHT, OFFSET)
            .with_memo(MemoQuantity::PuaFaceInForce.mapping_key(), IN_FORCE, OFFSET);
        let bought = [500.0, 0.0, 250.0];
        let mut previous: Option<MonthlyBlockResult> = None;
        let (mut to_date, mut face, mut flow_balance, mut level_balance) = (0.0, 0.0, 0.0, 0.0);
        for (i, b) in bought.iter().enumerate() {
            to_date += b;
            face += b * 0.9;
            let mut now = at(i as u32, 0.0, 1.0);
            now.par_wl.pua_face_bought = *b;
            now.par_wl.pua_face_in_force = face;
            let entries = memo_entries(&now, previous.as_ref(), &m, &emitter()).unwrap();
            flow_balance += signed(&entries, BOUGHT);
            level_balance += signed(&entries, IN_FORCE);
            assert!((flow_balance - to_date).abs() < 1e-9, "month {i}");
            assert!((level_balance - face).abs() < 1e-9, "month {i}");
            previous = Some(now);
        }
    }

    /// The loader's par WL list is every key the two enums post.
    #[test]
    fn the_par_wl_memo_keys_are_the_enums() {
        let mut from_enums: Vec<&str> = MemoFlow::ALL.iter().map(|f| f.mapping_key()).collect();
        from_enums.push(MemoQuantity::PuaFaceInForce.mapping_key());
        from_enums.sort_unstable();
        let mut listed = PAR_WL_MEMO_KEYS.to_vec();
        listed.sort_unstable();
        assert_eq!(listed, from_enums);
    }
}

/// Splitting a block's flows by product must not duplicate what belongs to the
/// block itself.
#[cfg(test)]
mod block_extras_tests {
    use super::*;
    use crate::alm::types::{AssetPortfolio, BlockCashFlows};
    use actuarial_math::product::ProjectionItem;
    use std::collections::HashMap;

    fn result_with(products: &[(&str, f64)], overhead: f64, gains: f64) -> MonthlyBlockResult {
        let mut cash_flows = BlockCashFlows::default();
        let total: f64 = products.iter().map(|(_, p)| *p).sum();
        cash_flows.set_item(ProjectionItem::RenewalPremium, total);
        cash_flows.expenses_paid = overhead;

        let by_product = products
            .iter()
            .map(|(id, premium)| {
                let mut f = BlockCashFlows::default();
                f.set_item(ProjectionItem::RenewalPremium, *premium);
                ((*id).to_string(), f)
            })
            .collect();

        MonthlyBlockResult {
            reserve_movements: Default::default(),
            month: 1,
            credited_rate: 0.04,
            earned_rate: 0.05,
            cash_flows,
            by_product,
            ending_asset_portfolio: AssetPortfolio::new(0.0),
            total_account_value: 0.0,
            total_reserves: HashMap::new(),
            total_policy_loans: 0.0,
            policy_count: 1,
            total_eom_inforce: 1.0,
            total_face_amount: 0.0,
            total_surrender_value: 0.0,
            total_guaranteed_cash_value: 0.0,
            total_side_fund: 0.0,
            total_side_fund_owed: 0.0,
            par_wl: Default::default(),
            realized_gains: gains,
            va_greeks: None,
            ul_greeks: None,
            hedge_attribution: None,
            reinsurance: None,
        }
    }

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()
    }

    /// Block overhead and realized gains are emitted ONCE, by the block-level
    /// stream, and never by a product's.
    ///
    /// A two-product block that reported its overhead twice would still
    /// balance — debits and credits both doubled — so the balance check cannot
    /// catch it. This can.
    #[test]
    fn block_extras_are_not_duplicated_across_products() {
        let r = result_with(&[("ul", 600.0), ("iul", 400.0)], 75.0, 12.0);

        let per_product = product_period_cash_flows(&r, date(), "blk");
        assert_eq!(per_product.len(), 2);
        for (product_id, period) in &per_product {
            for item in &period.items {
                assert!(
                    !matches!(item.category, CashFlowCategory::RealizedCapitalGainLoss),
                    "{product_id} carried the block's realized gains"
                );
                assert!(
                    !matches!(
                        &item.category,
                        CashFlowCategory::Custom(c) if c == "block_overhead" || c == "expense_charge"
                    ),
                    "{product_id} carried the block's overhead"
                );
            }
        }

        let block_level = block_level_period_cash_flows(&r, date(), "blk").expect("extras exist");
        assert_eq!(block_level.items.len(), 2, "overhead and realized gains");
    }

    /// Each product's stream carries its OWN premium, not the block total.
    /// Getting this wrong would post 1,000 twice and balance perfectly.
    #[test]
    fn each_products_stream_carries_only_its_own_flows() {
        let r = result_with(&[("ul", 600.0), ("iul", 400.0)], 0.0, 0.0);
        let per_product = product_period_cash_flows(&r, date(), "blk");

        let amount_for = |want: &str| -> f64 {
            per_product
                .iter()
                .find(|(id, _)| id == want)
                .map(|(_, p)| p.items.iter().map(|i| i.amount).sum::<f64>())
                .unwrap_or_else(|| panic!("no stream for {want}"))
        };

        assert!((amount_for("ul") - 600.0).abs() < 1e-9);
        assert!((amount_for("iul") - 400.0).abs() < 1e-9);
    }

    /// No split at all means no per-product streams, so the caller falls back
    /// to the whole block. A result built before `by_product` existed still
    /// posts, rather than silently posting nothing.
    #[test]
    fn a_result_without_a_split_yields_no_product_streams() {
        let mut r = result_with(&[("ul", 600.0)], 0.0, 0.0);
        r.by_product.clear();
        assert!(product_period_cash_flows(&r, date(), "blk").is_empty());
        assert!(period_cash_flows_for(&r, date(), "blk").is_some());
    }

    /// `spec/va-dynamic-hedging` D4 / REQ-401 / REQ-402: realized derivative P&L
    /// (`00413520`) and derivative trading/roll costs (`00513520`) post sign-aware,
    /// balanced, with `EmitterKind::AssetModel` and zero Suspense entries.
    #[test]
    fn hedge_realized_pnl_and_trading_costs_post_balanced_without_suspense() {
        use crate::Account;
        use actuarial_math::gpu::RateRhoMode;
        use actuarial_math::hedging::{HedgeGreekTarget, MonthlyHedgeAttribution};
        use chrono::Utc;
        use rust_decimal::Decimal;

        let now = Utc::now();
        let accounts: Vec<Account> = crate::chart_of_accounts::standard_accounts()
            .iter()
            .map(|seed| Account {
                id: Uuid::new_v4(),
                account_code: seed.code.clone(),
                description: seed.description.clone(),
                account_type: seed.account_type,
                is_active: true,
                created_at: now,
                updated_at: now,
            })
            .collect();
        let chart = ChartOfAccounts::from_accounts(accounts);
        let cash_id = chart.get_by_code("00110100").expect("cash account").id;
        let pnl_id = chart
            .get_by_code("00413520")
            .expect("00413520 Realized Derivative Gains (Losses) - Hedging")
            .id;
        let cost_id = chart
            .get_by_code("00513520")
            .expect("00513520 Derivative Transaction and Roll Costs")
            .id;
        let susp_id = chart.get_by_code("00110190").expect("suspense account").id;

        let mappings = ExtensibleAccountMappings::new(cash_id)
            .with_suspense(susp_id)
            .with_mapping(
                CashFlowCategory::Custom("hedge_realized_pnl".to_string()),
                pnl_id,
            )
            .with_mapping(
                CashFlowCategory::Custom("hedge_trading_costs".to_string()),
                cost_id,
            );
        let cfg = AlmTransactionConfig {
            projection_run_id: Some(Uuid::new_v4()),
            block_id: Uuid::new_v4(),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            account_mappings: mappings,
        };

        let make_attr = |month: u32, cash_pnl: f64, tc: f64, rc: f64| {
            Box::new(MonthlyHedgeAttribution {
                month,
                rebalanced: true,
                greeks_age_months: 0,
                greek_target: HedgeGreekTarget::Cte70,
                rate_rho_mode: RateRhoMode::RiskNeutralGbmDrift,
                equity_futures_notional: -500_000.0,
                swap_notional: 250_000.0,
                swap_fixed_rate: 0.04,
                swap_remaining_months: 120,
                swap_mtm: 0.0,
                liability_dollar_delta: -500_000.0,
                liability_rho: -2_000_000.0,
                equity_futures_pnl: cash_pnl,
                swap_carry_pnl: 0.0,
                swap_mtm_change: 0.0,
                hedge_gross_pnl: cash_pnl,
                transaction_costs: tc,
                roll_costs: rc,
                hedge_net_pnl: cash_pnl - tc - rc,
                hedge_realized_cash_pnl: cash_pnl,
                reserve_change: 0.0,
                net_guarantee_claims_paid: 0.0,
                economic_liability_change: 0.0,
                basis_risk_residual: 0.0,
            })
        };

        // Month 1: gain (+2_500) + trading/roll costs (125).
        let mut m1 = result_with(&[], 0.0, 0.0);
        m1.month = 1;
        m1.hedge_attribution = Some(make_attr(1, 2_500.0, 100.0, 25.0));
        // Month 2: loss (-1_800) + trading costs (80).
        let mut m2 = result_with(&[], 0.0, 0.0);
        m2.month = 2;
        m2.hedge_attribution = Some(make_attr(2, -1_800.0, 80.0, 0.0));

        let txns = generate_alm_transactions(&[m1, m2], &cfg, &chart)
            .expect("hedge transactions should generate");
        assert_eq!(txns.len(), 2);

        for txn in &txns {
            let dr: Decimal = txn.entries.iter().map(|e| e.debit).sum();
            let cr: Decimal = txn.entries.iter().map(|e| e.credit).sum();
            assert_eq!(dr, cr, "transaction must balance");
            assert!(
                txn.entries.iter().all(|e| e.account_code != "00110190"),
                "must never post hedge flows to suspense"
            );
        }

        // Month 1 gain: CR 00413520 = 2500, DR 00513520 = 125.
        assert!(
            txns[0]
                .entries
                .iter()
                .any(|e| e.account_code == "00413520" && e.credit == Decimal::from(2500))
        );
        assert!(
            txns[0]
                .entries
                .iter()
                .any(|e| e.account_code == "00513520" && e.debit == Decimal::from(125))
        );

        // Month 2 loss: DR 00413520 = 1800, DR 00513520 = 80.
        assert!(
            txns[1]
                .entries
                .iter()
                .any(|e| e.account_code == "00413520" && e.debit == Decimal::from(1800))
        );
        assert!(
            txns[1]
                .entries
                .iter()
                .any(|e| e.account_code == "00513520" && e.debit == Decimal::from(80))
        );
    }
}

#[cfg(test)]
mod reserve_tests {
    //! The reserve movement (issue #133 PR-3, spec fixed-products-in-blocks
    //! DEC-6): booked from the block's `statutory` level, only where the
    //! mapping declares ReserveChange with a counterpart.
    use super::*;
    use crate::alm::types::AssetPortfolio;
    use actuarial_math::integration::transaction_generator::AccountMapping;
    use actuarial_math::product::{Emitter, EmitterKind};
    use std::collections::HashMap;
    use uuid::Uuid;

    const LIABILITY: Uuid = Uuid::from_u128(0x214000);
    const EXPENSE: Uuid = Uuid::from_u128(0x514050);

    fn mappings(counterpart: Option<Uuid>) -> ExtensibleAccountMappings {
        let mut m = ExtensibleAccountMappings::new(Uuid::from_u128(1));
        m.category_accounts.insert(
            CashFlowCategory::ReserveChange,
            AccountMapping {
                account: LIABILITY,
                counterpart,
            },
        );
        m
    }

    fn at(month: u32, statutory: Option<f64>) -> MonthlyBlockResult {
        MonthlyBlockResult {
            reserve_movements: Default::default(),
            month,
            credited_rate: 0.0,
            earned_rate: 0.0,
            cash_flows: crate::alm::types::BlockCashFlows::default(),
            by_product: Default::default(),
            ending_asset_portfolio: AssetPortfolio::new(0.0),
            total_account_value: 0.0,
            total_reserves: statutory
                .map(|v| HashMap::from([(BOOKED_RESERVE_BASIS.to_string(), v)]))
                .unwrap_or_default(),
            total_policy_loans: 0.0,
            total_face_amount: 0.0,
            total_surrender_value: 0.0,
            total_guaranteed_cash_value: 0.0,
            total_side_fund: 0.0,
            total_side_fund_owed: 0.0,
            par_wl: Default::default(),
            policy_count: 1,
            total_eom_inforce: 1.0,
            realized_gains: 0.0,
            va_greeks: None,
            ul_greeks: None,
            hedge_attribution: None,
            reinsurance: None,
        }
    }

    fn emitter() -> Emitter {
        Emitter::new(EmitterKind::AlmBlock, "term_block")
    }

    #[test]
    fn an_increase_debits_expense_and_credits_the_liability_and_a_release_reverses() {
        let m = mappings(Some(EXPENSE));
        let up = reserve_entries(
            &at(1, Some(1_250.0)),
            Some(&at(0, Some(1_000.0))),
            &m,
            &emitter(),
        )
        .unwrap();
        assert_eq!(up.len(), 2);
        assert_eq!(up[0].account_id, EXPENSE);
        assert_eq!(up[0].debit, rust_decimal::Decimal::from(250u32));
        assert_eq!(up[1].account_id, LIABILITY);
        assert_eq!(up[1].credit, rust_decimal::Decimal::from(250u32));
        assert_eq!(up[0].sub_account.as_deref(), Some(BOOKED_RESERVE_BASIS));

        let down = reserve_entries(
            &at(2, Some(900.0)),
            Some(&at(1, Some(1_250.0))),
            &m,
            &emitter(),
        )
        .unwrap();
        assert_eq!(down[0].account_id, LIABILITY);
        assert_eq!(down[0].debit, rust_decimal::Decimal::from(350u32));
        assert_eq!(down[1].account_id, EXPENSE);
        assert_eq!(down[1].credit, rust_decimal::Decimal::from(350u32));
    }

    #[test]
    fn the_first_month_books_the_whole_level_and_a_flat_month_books_nothing() {
        let m = mappings(Some(EXPENSE));
        let first = reserve_entries(&at(0, Some(1_000.0)), None, &m, &emitter()).unwrap();
        assert_eq!(first[0].debit, rust_decimal::Decimal::from(1000u32));
        assert!(
            reserve_entries(
                &at(3, Some(500.0)),
                Some(&at(2, Some(500.0))),
                &m,
                &emitter()
            )
            .unwrap()
            .is_empty()
        );
        assert!(
            reserve_entries(&at(3, None), Some(&at(2, None)), &m, &emitter())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_movement_record_posts_three_legs_that_sum_to_the_change_to_the_cent() {
        // spec/reserve-carry-path FR-6. Level 1,000.00 → 1,250.0005: the
        // change rounds to 250.00. Release −100.004 → −100.00, true-up
        // 0.0015 → 0.00 (skipped), and the accrual takes the residue,
        // 350.00, so the two posted legs net to the single posting.
        let m = mappings(Some(EXPENSE));
        let mut now = at(1, Some(1_250.000_5));
        now.reserve_movements.insert(
            BOOKED_RESERVE_BASIS.to_string(),
            crate::alm::ReserveMovement {
                release: -100.004,
                accrual: 350.003,
                true_up: 0.0015,
                fired: 0,
                carried: 2,
                carried_flat: 0,
                ..Default::default()
            },
        );
        let legs = reserve_entries(&now, Some(&at(0, Some(1_000.0))), &m, &emitter()).unwrap();
        assert_eq!(
            legs.len(),
            4,
            "release and accrual pairs; the true-up rounds to zero"
        );
        // Release: a decrease — debit the liability, credit the expense.
        assert_eq!(legs[0].account_id, LIABILITY);
        assert_eq!(legs[0].debit, rust_decimal::Decimal::new(10_000, 2));
        assert_eq!(
            legs[0].description.as_deref(),
            Some("statutory reserve release")
        );
        assert_eq!(legs[1].account_id, EXPENSE);
        // Accrual: an increase — debit the expense, credit the liability.
        assert_eq!(legs[2].account_id, EXPENSE);
        assert_eq!(legs[2].debit, rust_decimal::Decimal::new(35_000, 2));
        assert_eq!(
            legs[2].description.as_deref(),
            Some("statutory reserve accrual")
        );
        assert_eq!(legs[3].account_id, LIABILITY);
        let net_liability_credit: rust_decimal::Decimal = legs
            .iter()
            .filter(|e| e.account_id == LIABILITY)
            .map(|e| e.credit - e.debit)
            .sum();
        assert_eq!(net_liability_credit, rust_decimal::Decimal::new(25_000, 2));
        for e in &legs {
            assert_eq!(e.sub_account.as_deref(), Some(BOOKED_RESERVE_BASIS));
        }
    }

    #[test]
    fn a_firing_month_posts_its_true_up_as_its_own_leg() {
        let m = mappings(Some(EXPENSE));
        let mut now = at(12, Some(1_300.0));
        now.reserve_movements.insert(
            BOOKED_RESERVE_BASIS.to_string(),
            crate::alm::ReserveMovement {
                release: 0.0,
                accrual: 280.0,
                true_up: 20.0,
                fired: 2,
                carried: 0,
                carried_flat: 0,
                ..Default::default()
            },
        );
        let legs = reserve_entries(&now, Some(&at(11, Some(1_000.0))), &m, &emitter()).unwrap();
        // No release this month, so: accrual pair, then true-up pair.
        assert_eq!(legs.len(), 4);
        assert_eq!(
            legs[0].description.as_deref(),
            Some("statutory reserve accrual")
        );
        assert_eq!(legs[0].debit, rust_decimal::Decimal::from(280u32));
        assert_eq!(
            legs[2].description.as_deref(),
            Some("statutory reserve true-up")
        );
        assert_eq!(legs[2].account_id, EXPENSE);
        assert_eq!(legs[2].debit, rust_decimal::Decimal::from(20u32));
        assert_eq!(legs[3].account_id, LIABILITY);
        assert_eq!(legs[3].credit, rust_decimal::Decimal::from(20u32));
    }

    #[test]
    fn a_product_that_declares_no_reserve_change_books_none() {
        let none = ExtensibleAccountMappings::new(Uuid::from_u128(1));
        assert!(
            reserve_entries(&at(1, Some(1_250.0)), None, &none, &emitter())
                .unwrap()
                .is_empty()
        );
        // Declared but with no counterpart: refused rather than posted against cash.
        assert!(
            reserve_entries(&at(1, Some(1_250.0)), None, &mappings(None), &emitter())
                .unwrap()
                .is_empty()
        );
    }

    /// Multi-basis reserve posting under the `AA-BB-CC-DD` `DD`-subtype
    /// convention (AGENTS.md §7): statutory (`DD=00/50`), GAAP (`DD=01/51`),
    /// and tax (`DD=02/52`) each post to their own separate 8-digit account
    /// pairs so account totals never aggregate across bases.
    #[test]
    fn multi_basis_reserves_post_to_separate_dd_subtype_accounts() {
        let gaap_liab = Uuid::from_u128(0x0021_4001);
        let gaap_exp = Uuid::from_u128(0x0051_4051);
        let tax_liab = Uuid::from_u128(0x0021_4002);
        let tax_exp = Uuid::from_u128(0x0051_4052);

        let m = mappings(Some(EXPENSE))
            .with_reserve_basis_accounts("gaap", gaap_liab, gaap_exp)
            .with_reserve_basis_accounts("tax", tax_liab, tax_exp);

        let mut prev = at(1, Some(1_000.0));
        prev.total_reserves.insert("gaap".to_string(), 900.0);
        prev.total_reserves.insert("tax".to_string(), 800.0);

        // Statutory increases +250, GAAP releases -150, Tax increases +50.
        let mut curr = at(2, Some(1_250.0));
        curr.total_reserves.insert("gaap".to_string(), 750.0);
        curr.total_reserves.insert("tax".to_string(), 850.0);

        let entries = reserve_entries(&curr, Some(&prev), &m, &emitter()).unwrap();
        // 3 bases × 2 entries (DR + CR) = 6 entries, deterministic order: statutory, gaap, tax.
        assert_eq!(entries.len(), 6);

        // Statutory: +250 => DR EXPENSE / CR LIABILITY
        assert_eq!(entries[0].account_id, EXPENSE);
        assert_eq!(entries[0].debit, rust_decimal::Decimal::from(250u32));
        assert_eq!(entries[1].account_id, LIABILITY);
        assert_eq!(entries[1].credit, rust_decimal::Decimal::from(250u32));

        // GAAP: -150 release => DR gaap_liab / CR gaap_exp (separate from statutory!)
        assert_eq!(entries[2].account_id, gaap_liab);
        assert_ne!(entries[2].account_id, LIABILITY);
        assert_eq!(entries[2].debit, rust_decimal::Decimal::from(150u32));
        assert_eq!(entries[3].account_id, gaap_exp);
        assert_ne!(entries[3].account_id, EXPENSE);
        assert_eq!(entries[3].credit, rust_decimal::Decimal::from(150u32));

        // Tax: +50 => DR tax_exp / CR tax_liab (separate from statutory and GAAP!)
        assert_eq!(entries[4].account_id, tax_exp);
        assert_ne!(entries[4].account_id, EXPENSE);
        assert_ne!(entries[4].account_id, gaap_exp);
        assert_eq!(entries[4].debit, rust_decimal::Decimal::from(50u32));
        assert_eq!(entries[5].account_id, tax_liab);
        assert_ne!(entries[5].account_id, LIABILITY);
        assert_ne!(entries[5].account_id, gaap_liab);
        assert_eq!(entries[5].credit, rust_decimal::Decimal::from(50u32));
    }

    #[test]
    fn va_ag43_cte_bases_post_to_dedicated_annuity_dd_accounts() {
        let cte70_liab = Uuid::from_u128(0x4021_4003);
        let cte70_exp = Uuid::from_u128(0x4051_4053);
        let cte95_liab = Uuid::from_u128(0x4021_4004);
        let cte95_exp = Uuid::from_u128(0x4051_4054);

        let m = ExtensibleAccountMappings::new(Uuid::from_u128(1))
            .with_reserve_basis_accounts("ag43_cte70", cte70_liab, cte70_exp)
            .with_reserve_basis_accounts("ag43_cte95", cte95_liab, cte95_exp);

        let mut prev = at(1, None);
        prev.total_reserves
            .insert("ag43_cte70".to_string(), 100_000.0);
        prev.total_reserves
            .insert("ag43_cte95".to_string(), 120_000.0);

        let mut curr = at(2, None);
        curr.total_reserves
            .insert("ag43_cte70".to_string(), 105_000.0);
        curr.total_reserves
            .insert("ag43_cte95".to_string(), 118_000.0);

        let entries = reserve_entries(&curr, Some(&prev), &m, &emitter()).unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].account_id, cte70_exp);
        assert_eq!(entries[0].debit, rust_decimal::Decimal::from(5_000u32));
        assert_eq!(entries[1].account_id, cte70_liab);
        assert_eq!(entries[1].credit, rust_decimal::Decimal::from(5_000u32));
        assert_eq!(entries[2].account_id, cte95_liab);
        assert_eq!(entries[2].debit, rust_decimal::Decimal::from(2_000u32));
        assert_eq!(entries[3].account_id, cte95_exp);
        assert_eq!(entries[3].credit, rust_decimal::Decimal::from(2_000u32));
    }

    /// Wave 4 (D3): Without non-statutory mappings configured, GAAP/tax values in
    /// `total_reserves` remain analytical-only (only statutory posts).
    #[test]
    fn unmapped_non_statutory_bases_do_not_post() {
        let m = mappings(Some(EXPENSE));
        let mut curr = at(1, Some(1_000.0));
        curr.total_reserves.insert("gaap".to_string(), 950.0);
        curr.total_reserves.insert("tax".to_string(), 850.0);

        let entries = reserve_entries(&curr, None, &m, &emitter()).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(
            entries
                .iter()
                .all(|e| e.sub_account.as_deref() == Some("statutory"))
        );
    }

    #[test]
    fn entry_generators_fail_loudly_on_non_finite_and_overflowing_amounts() {
        use actuarial_math::product::Counterpart;
        const OFFSET: Uuid = Uuid::from_u128(999);
        const MEMO_AV: Uuid = Uuid::from_u128(998);
        const MEMO_BOUGHT: Uuid = Uuid::from_u128(997);
        const DIV_LIAB: Uuid = Uuid::from_u128(996);
        const DIV_EXP: Uuid = Uuid::from_u128(995);
        const DEPOSIT: Uuid = Uuid::from_u128(994);
        const FUND: Uuid = Uuid::from_u128(993);
        const LOAN_OPEN: Uuid = Uuid::from_u128(992);
        const LOAN_ASSET: Uuid = Uuid::from_u128(991);

        let m = mappings(Some(EXPENSE))
            .with_memo(MemoQuantity::AccountValue.mapping_key(), MEMO_AV, OFFSET)
            .with_memo(MemoFlow::PuaFaceBought.mapping_key(), MEMO_BOUGHT, OFFSET)
            .with_mapping(
                CashFlowCategory::Custom(DIVIDEND_LIABILITY_KEY.into()),
                DIV_LIAB,
            )
            .with_mapping(
                CashFlowCategory::Custom(DIVIDEND_ACCRUAL_KEY.into()),
                DIV_EXP,
            )
            .with_mapping(CashFlowCategory::Custom(FUND_OPENING_KEY.into()), DEPOSIT)
            .with_mapping(CashFlowCategory::Custom(LOAN_OPENING_KEY.into()), LOAN_OPEN)
            .with_counterpart(Counterpart::PolicyLiability, FUND)
            .with_counterpart(Counterpart::PolicyLoan, LOAN_ASSET);

        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e30, -1e30] {
            // 1. Reserve balance non-finite / overflow
            assert!(
                reserve_entries(&at(1, Some(bad)), None, &m, &emitter()).is_err(),
                "reserve balance {bad} must error"
            );

            // 2. Reserve movement carry legs (release / true_up) non-finite / overflow
            let mut mv_rel = at(1, Some(1_200.0));
            mv_rel.reserve_movements.insert(
                BOOKED_RESERVE_BASIS.to_string(),
                crate::alm::ReserveMovement {
                    release: bad,
                    ..Default::default()
                },
            );
            assert!(
                reserve_entries(&mv_rel, Some(&at(0, Some(1_000.0))), &m, &emitter()).is_err(),
                "reserve release {bad} must error"
            );

            let mut mv_tu = at(1, Some(1_200.0));
            mv_tu.reserve_movements.insert(
                BOOKED_RESERVE_BASIS.to_string(),
                crate::alm::ReserveMovement {
                    true_up: bad,
                    ..Default::default()
                },
            );
            assert!(
                reserve_entries(&mv_tu, Some(&at(0, Some(1_000.0))), &m, &emitter()).is_err(),
                "reserve true_up {bad} must error"
            );

            // 3. Dividend liability non-finite / overflow
            let mut div = at(1, None);
            div.par_wl.dividend_liability = bad;
            assert!(
                dividend_liability_entries(&div, None, &m, &emitter()).is_err(),
                "dividend liability {bad} must error"
            );

            // 4. Fund / loan opening balances non-finite / overflow
            let mut fund = at(0, None);
            fund.total_side_fund = bad;
            assert!(
                fund_opening_entries(&fund, None, &m, &emitter()).is_err(),
                "side fund opening {bad} must error"
            );

            let mut loan = at(0, None);
            loan.total_policy_loans = bad;
            assert!(
                fund_opening_entries(&loan, None, &m, &emitter()).is_err(),
                "policy loan opening {bad} must error"
            );

            // 5. Memo level quantity & memo flow non-finite / overflow
            let mut memo_q = at(1, None);
            memo_q.total_account_value = bad;
            assert!(
                memo_entries(&memo_q, None, &m, &emitter()).is_err(),
                "memo quantity {bad} must error"
            );

            let mut memo_f = at(1, None);
            memo_f.par_wl.pua_face_bought = bad;
            assert!(
                memo_entries(&memo_f, None, &m, &emitter()).is_err(),
                "memo flow {bad} must error"
            );
        }
    }
}
