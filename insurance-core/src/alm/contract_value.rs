//! ALM Phase-2 contract value, loan & guarantee observation capture and reconciliation (`#634` PR 2).

use std::collections::HashMap;

use actuarial_math::common::{
    AccountRollForwardObservation, BalanceKind, ContractValueEventStep,
    ContractValueExpectedPresence, ContractValueProductFamily, ContractValueVerificationReport,
    ExpectedGuaranteePresence, GuaranteeBaseKind, GuaranteeBaseObservation,
    InterFundTransferObservation, LapsePreventionObservation, NumericalPolicy,
    PolicyLoanObservation, PolicyMonthContractValueObservation, ReportedBlockValueTotals,
    TransferLeg, reconcile_contract_values,
};
use flexible_engine::MonthlyPeriod;

use super::block_product::BlockProduct;
use super::types::{ContractState, MonthlyBlockResult, PolicyStateEntry};

const DA_GUARANTEE_KINDS: [(GuaranteeBaseKind, &str); 7] = [
    (GuaranteeBaseKind::Gmdb, "gmdb"),
    (GuaranteeBaseKind::Gwb, "glwb"),
    (GuaranteeBaseKind::GmwbBalance, "gmwb_balance"),
    (GuaranteeBaseKind::Gmab, "gmab"),
    (GuaranteeBaseKind::Gmmb, "gmmb"),
    (GuaranteeBaseKind::Gmib, "gmib"),
    (GuaranteeBaseKind::Mgsv, "mgsv"),
];

/// BOM contract snapshot captured before `lapse_before_cycle` / `step_one_policy`.
#[derive(Debug, Clone)]
pub(super) struct PreStepContractSnapshot {
    pub raw_account_value: f64,
    pub credited_fund: f64,
    pub side_fund_raw: f64,
    pub inforce: f64,
    pub loan_principal: f64,
    pub loan_capitalised_interest: f64,
    pub loan_accrued_interest: f64,
    pub da_bases: Option<[f64; 7]>,
    pub iswl_gcv: f64,
}

impl PreStepContractSnapshot {
    pub fn capture(entry: &PolicyStateEntry, iswl_gcv: f64) -> Self {
        let inf = entry.state.inforce;
        let side_fund_raw = match &entry.contract {
            ContractState::Iswl { fund, .. } => fund.value,
            _ => 0.0,
        };
        let (ul_p, ul_acc) = entry
            .state
            .loan_state
            .as_ref()
            .map_or((0.0, 0.0), |l| (l.loan_balance, l.accrued_interest));
        let (wl_p, wl_cap, wl_acc) = entry.policy_loan().map_or((0.0, 0.0, 0.0), |l| {
            (l.loan.principal, l.loan.capitalised, l.loan.accrued)
        });
        let da_bases = match &entry.contract {
            ContractState::DeferredAnnuity { state } => Some([
                state.gmdb_base,
                state.gwb,
                state.gmwb_balance,
                state.gmab_base,
                state.gmmb_base,
                state.gmib_base,
                state.mgsv,
            ]),
            _ => None,
        };
        Self {
            raw_account_value: entry.state.account_value,
            credited_fund: entry.credited_fund(),
            side_fund_raw,
            inforce: inf,
            loan_principal: (ul_p + wl_p) * inf,
            loan_capitalised_interest: wl_cap * inf,
            loan_accrued_interest: (ul_acc + wl_acc) * inf,
            da_bases,
            iswl_gcv,
        }
    }

    pub fn loan_pool(&self) -> f64 {
        self.loan_principal + self.loan_capitalised_interest + self.loan_accrued_interest
    }
}

fn product_family_of(product: Option<&BlockProduct>) -> ContractValueProductFamily {
    match product {
        Some(BlockProduct::UniversalLife(_)) | None => ContractValueProductFamily::UniversalLife,
        Some(BlockProduct::DeferredAnnuity(_)) => ContractValueProductFamily::DeferredAnnuity,
        Some(BlockProduct::Iswl(_)) => ContractValueProductFamily::Iswl,
        Some(BlockProduct::ParWl(_)) => ContractValueProductFamily::ParWl,
        Some(BlockProduct::Fixed(_)) => ContractValueProductFamily::Fixed,
    }
}

/// Reusable chunk-local observation scratch buffer for zero-reallocation inline Phase-2 checks (`#791`).
///
/// Unused nested `AccountRollForwardObservation`, `ContractValueEventStep`,
/// `GuaranteeBaseObservation`, `InterFundTransferObservation`, and `TransferLeg`
/// items are moved into side pools on [`Self::recycle`] rather than dropped via
/// `Vec::truncate`, keeping all inner `String` and `Vec` capacities intact across
/// alternating product shapes (UL, DA, ISWL, ParWL, Fixed, and departures).
pub(super) struct CvScratch {
    pub(super) obs: PolicyMonthContractValueObservation,
    accounts_pool: Vec<AccountRollForwardObservation>,
    events_pool: Vec<ContractValueEventStep>,
    guarantees_pool: Vec<GuaranteeBaseObservation>,
    transfers_pool: Vec<InterFundTransferObservation>,
    legs_pool: Vec<TransferLeg>,
    expected_acct_id_pool: Option<String>,
    expected_guarantees_pool: Vec<ExpectedGuaranteePresence>,
    #[cfg(test)]
    instance_id: u64,
}

impl CvScratch {
    pub(super) fn new() -> Self {
        #[cfg(test)]
        let instance_id = {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT_ID: AtomicU64 = AtomicU64::new(1);
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        };
        Self {
            obs: PolicyMonthContractValueObservation {
                scenario_id: 0,
                block_id: String::new(),
                month: 0,
                policy_id: String::new(),
                product_family: ContractValueProductFamily::UniversalLife,
                is_exited: false,
                eom_inforce: 0.0,
                accounts: Vec::new(),
                loan: None,
                guarantees: Vec::new(),
                lapse_prevention: None,
                transfers: Vec::new(),
                expected_presence: Some(ContractValueExpectedPresence::default()),
            },
            accounts_pool: Vec::new(),
            events_pool: Vec::new(),
            guarantees_pool: Vec::new(),
            transfers_pool: Vec::new(),
            legs_pool: Vec::new(),
            expected_acct_id_pool: None,
            expected_guarantees_pool: Vec::new(),
            #[cfg(test)]
            instance_id,
        }
    }

    #[cfg(test)]
    pub(super) fn instance_id(&self) -> u64 {
        self.instance_id
    }

    pub(super) fn recycle(&mut self) {
        while let Some(mut acct) = self.obs.accounts.pop() {
            self.events_pool.append(&mut acct.events);
            self.accounts_pool.push(acct);
        }
        self.guarantees_pool.append(&mut self.obs.guarantees);
        while let Some(mut tr) = self.obs.transfers.pop() {
            self.legs_pool.append(&mut tr.legs);
            self.transfers_pool.push(tr);
        }
        self.obs.loan = None;
        self.obs.lapse_prevention = None;
        if let Some(exp) = self.obs.expected_presence.as_mut() {
            if let Some(mut id) = exp.account_balance_id.take() {
                id.clear();
                self.expected_acct_id_pool = Some(id);
            }
            exp.account_value = None;
            exp.side_fund = None;
            exp.policy_loan = None;
            self.expected_guarantees_pool.append(&mut exp.guarantees);
        } else {
            self.obs.expected_presence = Some(ContractValueExpectedPresence::default());
        }
    }

    fn set_expected_account(&mut self, bal_id: &str, val: Option<f64>) {
        let exp = self
            .obs
            .expected_presence
            .get_or_insert_with(ContractValueExpectedPresence::default);
        match val {
            Some(v) => {
                let mut id = exp
                    .account_balance_id
                    .take()
                    .or_else(|| self.expected_acct_id_pool.take())
                    .unwrap_or_default();
                id.clear();
                id.push_str(bal_id);
                exp.account_balance_id = Some(id);
                exp.account_value = Some(v);
            }
            None => {
                if let Some(mut id) = exp.account_balance_id.take() {
                    id.clear();
                    self.expected_acct_id_pool = Some(id);
                }
                exp.account_value = None;
            }
        }
    }

    fn set_expected_side_fund(&mut self, val: Option<f64>) {
        self.obs
            .expected_presence
            .get_or_insert_with(ContractValueExpectedPresence::default)
            .side_fund = val;
    }

    fn set_expected_loan(&mut self, val: Option<f64>) {
        self.obs
            .expected_presence
            .get_or_insert_with(ContractValueExpectedPresence::default)
            .policy_loan = val;
    }

    fn push_expected_guarantee(&mut self, kind: GuaranteeBaseKind, base_id: &str, value: f64) {
        let exp = self
            .obs
            .expected_presence
            .get_or_insert_with(ContractValueExpectedPresence::default);
        let mut g = self
            .expected_guarantees_pool
            .pop()
            .unwrap_or(ExpectedGuaranteePresence {
                kind,
                base_id: String::new(),
                value: 0.0,
            });
        g.kind = kind;
        g.base_id.clear();
        g.base_id.push_str(base_id);
        g.value = value;
        exp.guarantees.push(g);
    }

    #[allow(clippy::too_many_arguments)]
    fn reset_header(
        &mut self,
        scenario_id: usize,
        block_id: &str,
        month: u32,
        policy_id: &str,
        product_family: ContractValueProductFamily,
        is_exited: bool,
        eom_inforce: f64,
    ) {
        self.recycle();
        self.obs.scenario_id = scenario_id;
        if self.obs.block_id != block_id {
            self.obs.block_id.clear();
            self.obs.block_id.push_str(block_id);
        }
        self.obs.month = month;
        self.obs.policy_id.clear();
        self.obs.policy_id.push_str(policy_id);
        self.obs.product_family = product_family;
        self.obs.is_exited = is_exited;
        self.obs.eom_inforce = eom_inforce;
    }

    fn take_account(
        &mut self,
        balance_id: &str,
        kind: BalanceKind,
    ) -> AccountRollForwardObservation {
        let mut a = self.accounts_pool.pop().unwrap_or_default();
        a.balance_id.clear();
        a.balance_id.push_str(balance_id);
        a.balance_kind = kind;
        a.opening = 0.0;
        a.allocated_premium = 0.0;
        a.net_transfers = 0.0;
        a.interest_or_return = 0.0;
        a.charges = 0.0;
        a.withdrawals = 0.0;
        a.claims_released = 0.0;
        a.surrender_released = 0.0;
        a.maturity_released = 0.0;
        a.noncash_adjustment = 0.0;
        a.closing = 0.0;
        a.inforce_weight = 0.0;
        a.inforce_weighted_closing = 0.0;
        a.unit_basis = false;
        debug_assert!(a.events.is_empty());
        a
    }

    fn push_step(
        &mut self,
        events: &mut Vec<ContractValueEventStep>,
        name: &str,
        delta: f64,
        is_noncash: bool,
    ) {
        if delta != 0.0 {
            let seq = (events.len() + 1) as u32;
            let mut ev = self.events_pool.pop().unwrap_or_default();
            ev.seq = seq;
            ev.event_name.clear();
            ev.event_name.push_str(name);
            ev.delta = delta;
            ev.is_noncash = is_noncash;
            events.push(ev);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_guarantee(
        &mut self,
        kind: GuaranteeBaseKind,
        base_id: &str,
        opening: f64,
        rollup_or_credit: f64,
        reset_adjustment: f64,
        withdrawal_adjustment: f64,
        fee_or_amortization: f64,
        floor_cap_adjustment: f64,
        closing: f64,
        is_noncash: bool,
        floor_applied: bool,
        cap_applied: bool,
    ) {
        let mut g = self
            .guarantees_pool
            .pop()
            .unwrap_or(GuaranteeBaseObservation {
                kind,
                base_id: String::new(),
                opening: 0.0,
                rollup_or_credit: 0.0,
                reset_adjustment: 0.0,
                withdrawal_adjustment: 0.0,
                fee_or_amortization: 0.0,
                floor_cap_adjustment: 0.0,
                closing: 0.0,
                is_noncash: false,
                floor_applied: false,
                cap_applied: false,
            });
        g.kind = kind;
        g.base_id.clear();
        g.base_id.push_str(base_id);
        g.opening = opening;
        g.rollup_or_credit = rollup_or_credit;
        g.reset_adjustment = reset_adjustment;
        g.withdrawal_adjustment = withdrawal_adjustment;
        g.fee_or_amortization = fee_or_amortization;
        g.floor_cap_adjustment = floor_cap_adjustment;
        g.closing = closing;
        g.is_noncash = is_noncash;
        g.floor_applied = floor_applied;
        g.cap_applied = cap_applied;
        self.obs.guarantees.push(g);
    }

    fn push_transfer_pair(
        &mut self,
        transfer_id: &str,
        src_account: &str,
        dst_account: &str,
        amount: f64,
    ) {
        let mut tr = self.transfers_pool.pop().unwrap_or_default();
        tr.transfer_id.clear();
        tr.transfer_id.push_str(transfer_id);
        debug_assert!(tr.legs.is_empty());
        let mut l0 = self.legs_pool.pop().unwrap_or_default();
        l0.account_id.clear();
        l0.account_id.push_str(src_account);
        l0.signed_amount = -amount;
        let mut l1 = self.legs_pool.pop().unwrap_or_default();
        l1.account_id.clear();
        l1.account_id.push_str(dst_account);
        l1.signed_amount = amount;
        tr.legs.push(l0);
        tr.legs.push(l1);
        tr.fee_deducted = 0.0;
        self.obs.transfers.push(tr);
    }
}

/// Expected balance magnitude from opening/closing inputs, checking finiteness
/// before `abs().max()` so `NaN` operands are never discarded (`#827`).
#[inline]
fn expected_magnitude(opening: f64, closing: f64) -> Option<f64> {
    if !opening.is_finite() {
        return Some(opening);
    }
    if !closing.is_finite() {
        return Some(closing);
    }
    let mag = opening.abs().max(closing.abs());
    (mag > 0.0).then_some(mag)
}

/// Expected magnitude for balances gated by `opening > 0.0 || closing > 0.0`,
/// preserving non-finite operands before applying the positive filter (`#827`).
#[inline]
fn expected_positive_magnitude(opening: f64, closing: f64) -> Option<f64> {
    if !opening.is_finite() {
        return Some(opening);
    }
    if !closing.is_finite() {
        return Some(closing);
    }
    let mag = opening.max(closing);
    (mag > 0.0).then_some(mag)
}

/// Expected loan magnitude checking all source inputs for finiteness before
/// applying the positive activity filter (`#827`).
#[inline]
fn expected_loan_magnitude(
    pre: &PreStepContractSnapshot,
    entry: &PolicyStateEntry,
    period: &MonthlyPeriod,
    still_inforce: bool,
) -> Option<f64> {
    let eom_loan = if still_inforce {
        (entry.state.loan_owed() + entry.policy_loan().map_or(0.0, |l| l.loan.balance()))
            * entry.state.inforce
    } else {
        0.0
    };
    let fin_inputs = [
        pre.loan_principal,
        pre.loan_capitalised_interest,
        pre.loan_accrued_interest,
        pre.loan_pool(),
        eom_loan,
        period.loan_advanced,
        period.loan_repaid,
        period.loan_interest,
        period.loan_released_at_death,
        period.loan_released_at_surrender,
        period.loan_released_at_maturity,
        period.loan_loss,
    ];
    if let Some(&bad) = fin_inputs.iter().find(|v| !v.is_finite()) {
        return Some(bad);
    }
    let active_inputs = [
        pre.loan_pool(),
        eom_loan,
        period.loan_advanced,
        period.loan_repaid,
        period.loan_interest,
        period.loan_released_at_death,
        period.loan_released_at_surrender,
        period.loan_released_at_maturity,
        period.loan_loss,
    ];
    let mag = active_inputs
        .iter()
        .copied()
        .filter(|&v| v > 0.0)
        .fold(0.0_f64, f64::max);
    (mag > 0.0).then_some(mag)
}

fn loan_observation(
    pre: &PreStepContractSnapshot,
    entry: &PolicyStateEntry,
    period: &MonthlyPeriod,
    still_inforce: bool,
) -> Option<PolicyLoanObservation> {
    let eom_loan = if still_inforce {
        (entry.state.loan_owed() + entry.policy_loan().map_or(0.0, |l| l.loan.balance()))
            * entry.state.inforce
    } else {
        0.0
    };
    let active = pre.loan_pool() > 0.0
        || eom_loan > 0.0
        || period.loan_advanced > 0.0
        || period.loan_repaid > 0.0
        || period.loan_interest > 0.0
        || period.loan_released_at_death > 0.0
        || period.loan_released_at_surrender > 0.0
        || period.loan_released_at_maturity > 0.0
        || period.loan_loss > 0.0;
    if !active {
        return None;
    }
    Some(PolicyLoanObservation {
        opening_principal: pre.loan_principal,
        opening_capitalised_interest: pre.loan_capitalised_interest,
        opening_accrued_interest: pre.loan_accrued_interest,
        advances: period.loan_advanced,
        interest_accrued: period.loan_interest,
        interest_capitalised: 0.0,
        repayments: period.loan_repaid,
        settled_at_death: period.loan_released_at_death,
        settled_at_surrender: period.loan_released_at_surrender,
        settled_at_maturity: period.loan_released_at_maturity,
        loan_loss: period.loan_loss,
        closing_balance: eom_loan,
        loan_limit: None,
        is_overloan: period.overloan,
    })
}

/// Populate `scratch` when `lapse_before_cycle` or a policy step error retires a policy.
#[allow(clippy::too_many_arguments)]
pub(super) fn fill_departure(
    scratch: &mut CvScratch,
    scenario_id: usize,
    block_id: &str,
    month: u32,
    entry: &PolicyStateEntry,
    pre: &PreStepContractSnapshot,
    product: Option<&BlockProduct>,
    dep: &MonthlyPeriod,
) {
    let family = product_family_of(product);
    scratch.reset_header(
        scenario_id,
        block_id,
        month,
        &entry.policy_id,
        family,
        true,
        0.0,
    );
    let opening = pre.credited_fund * pre.inforce;
    if family.supports_account_or_fund() {
        let bal_id = if family == ContractValueProductFamily::ParWl {
            "dividend_deposits"
        } else {
            "account_value"
        };
        scratch.set_expected_account(bal_id, expected_positive_magnitude(opening, 0.0));
        if opening > 0.0 {
            let mut a = scratch.take_account(bal_id, BalanceKind::AccountValue);
            a.opening = opening;
            a.surrender_released = opening;
            scratch.obs.accounts.push(a);
        }
    }
    if family == ContractValueProductFamily::Iswl {
        let sf_open = pre.side_fund_raw * pre.inforce;
        scratch.set_expected_side_fund(expected_magnitude(sf_open, 0.0));
        if sf_open != 0.0 {
            let mut a = scratch.take_account("side_fund", BalanceKind::SideFund);
            a.opening = sf_open;
            a.surrender_released = sf_open.max(0.0);
            a.noncash_adjustment = (-sf_open).max(0.0);
            scratch.obs.accounts.push(a);
        }
        if let Some(mag) = expected_positive_magnitude(pre.iswl_gcv, 0.0) {
            scratch.push_expected_guarantee(
                GuaranteeBaseKind::GuaranteedCashValue,
                "iswl_gcv",
                mag,
            );
        }
        if pre.iswl_gcv > 0.0 {
            scratch.push_guarantee(
                GuaranteeBaseKind::GuaranteedCashValue,
                "iswl_gcv",
                pre.iswl_gcv,
                0.0,
                0.0,
                pre.iswl_gcv,
                0.0,
                0.0,
                0.0,
                true,
                true,
                false,
            );
        }
    }
    if family == ContractValueProductFamily::DeferredAnnuity
        && let Some(pre_b) = pre.da_bases
    {
        for (idx, &(kind, id)) in DA_GUARANTEE_KINDS.iter().enumerate() {
            let op = pre_b[idx];
            if let Some(mag) = expected_positive_magnitude(op, 0.0) {
                scratch.push_expected_guarantee(kind, id, mag);
            }
            if op > 0.0 {
                scratch.push_guarantee(
                    kind,
                    id,
                    op,
                    0.0,
                    0.0,
                    op,
                    0.0,
                    0.0,
                    0.0,
                    true,
                    kind == GuaranteeBaseKind::Mgsv,
                    false,
                );
            }
        }
    }
    scratch.set_expected_loan(expected_loan_magnitude(pre, entry, dep, false));
    scratch.obs.loan = loan_observation(pre, entry, dep, false);
}

/// Populate `scratch` for a policy stepped through `step_one_policy`.
#[allow(clippy::too_many_arguments)]
pub(super) fn fill_stepped_policy(
    scratch: &mut CvScratch,
    scenario_id: usize,
    block_id: &str,
    month: u32,
    entry: &PolicyStateEntry,
    pre: &PreStepContractSnapshot,
    product: Option<&BlockProduct>,
    period: &MonthlyPeriod,
) {
    let family = product_family_of(product);
    let still_inforce = entry.state.is_inforce();
    let eom_inforce = if still_inforce {
        entry.state.inforce
    } else {
        0.0
    };
    let closing_pool = if still_inforce {
        entry.credited_fund() * eom_inforce
    } else {
        0.0
    };
    scratch.reset_header(
        scenario_id,
        block_id,
        month,
        &entry.policy_id,
        family,
        !still_inforce,
        eom_inforce,
    );

    match family {
        ContractValueProductFamily::UniversalLife => {
            let opening = pre.credited_fund * pre.inforce;
            scratch
                .set_expected_account("account_value", expected_magnitude(opening, closing_pool));
            let charges = period.coi_charge
                + period.expense_charges
                + period.withdrawal_surrender_charge
                + period.withdrawal_fee;
            let raw_eom_pool = entry.state.account_value * eom_inforce;
            let raw_bom_pool = pre.raw_account_value * pre.inforce;
            // Named floor / shortfall noncash adjustment when AV drops below 0 or recovers deficit.
            let floor_delta = (closing_pool - raw_eom_pool) - (opening - raw_bom_pool);
            let mut a = scratch.take_account("account_value", BalanceKind::AccountValue);
            scratch.push_step(&mut a.events, "premium", period.premium, false);
            scratch.push_step(&mut a.events, "charges", -charges, false);
            scratch.push_step(&mut a.events, "interest", period.interest_credited, false);
            scratch.push_step(
                &mut a.events,
                "withdrawals",
                -period.withdrawal_amount,
                false,
            );
            scratch.push_step(
                &mut a.events,
                "death_release",
                -period.av_released_at_death,
                false,
            );
            scratch.push_step(
                &mut a.events,
                "lapse_release",
                -period.av_released_at_lapse,
                false,
            );
            scratch.push_step(
                &mut a.events,
                "maturity_release",
                -period.av_released_at_maturity,
                false,
            );
            scratch.push_step(&mut a.events, "floor_shortfall", floor_delta, true);
            a.opening = opening;
            a.allocated_premium = period.premium;
            a.interest_or_return = period.interest_credited;
            a.charges = charges;
            a.withdrawals = period.withdrawal_amount;
            a.claims_released = period.av_released_at_death;
            a.surrender_released = period.av_released_at_lapse;
            a.maturity_released = period.av_released_at_maturity;
            a.noncash_adjustment = floor_delta;
            a.closing = closing_pool;
            a.inforce_weight = eom_inforce;
            a.inforce_weighted_closing = closing_pool;
            scratch.obs.accounts.push(a);
        }
        ContractValueProductFamily::DeferredAnnuity => {
            let opening = pre.credited_fund * pre.inforce;
            scratch
                .set_expected_account("account_value", expected_magnitude(opening, closing_pool));
            let charges = period.expense_charges
                + period.gmdb_fee
                + period.glwb_fee
                + period.gmab_fee
                + period.gmmb_fee
                + period.gmib_fee;
            let interest_or_return = period.interest_credited + period.gmab_topup;
            let mut a = scratch.take_account("account_value", BalanceKind::AccountValue);
            scratch.push_step(&mut a.events, "premium", period.premium, false);
            scratch.push_step(
                &mut a.events,
                "withdrawals",
                -period.withdrawal_amount,
                false,
            );
            scratch.push_step(&mut a.events, "interest_topup", interest_or_return, false);
            scratch.push_step(&mut a.events, "charges", -charges, false);
            scratch.push_step(
                &mut a.events,
                "death_release",
                -period.av_released_at_death,
                false,
            );
            scratch.push_step(
                &mut a.events,
                "lapse_release",
                -period.av_released_at_lapse,
                false,
            );
            scratch.push_step(
                &mut a.events,
                "maturity_release",
                -period.av_released_at_maturity,
                false,
            );
            a.opening = opening;
            a.allocated_premium = period.premium;
            a.interest_or_return = interest_or_return;
            a.charges = charges;
            a.withdrawals = period.withdrawal_amount;
            a.claims_released = period.av_released_at_death;
            a.surrender_released = period.av_released_at_lapse;
            a.maturity_released = period.av_released_at_maturity;
            a.closing = closing_pool;
            a.inforce_weight = eom_inforce;
            a.inforce_weighted_closing = closing_pool;
            scratch.obs.accounts.push(a);

            if let (Some(pre_b), ContractState::DeferredAnnuity { state }) =
                (pre.da_bases, &entry.contract)
            {
                let post_b = [
                    state.gmdb_base,
                    state.gwb,
                    state.gmwb_balance,
                    state.gmab_base,
                    state.gmmb_base,
                    state.gmib_base,
                    state.mgsv,
                ];
                for (idx, &(kind, id)) in DA_GUARANTEE_KINDS.iter().enumerate() {
                    let (op, cl) = (pre_b[idx], if still_inforce { post_b[idx] } else { 0.0 });
                    if let Some(mag) = expected_positive_magnitude(op, cl) {
                        scratch.push_expected_guarantee(kind, id, mag);
                    }
                    if op > 0.0 || cl > 0.0 {
                        let net = cl - op;
                        scratch.push_guarantee(
                            kind,
                            id,
                            op,
                            net.max(0.0),
                            0.0,
                            (-net).max(0.0),
                            0.0,
                            0.0,
                            cl,
                            true,
                            kind == GuaranteeBaseKind::Mgsv,
                            false,
                        );
                    }
                }
            }
        }
        ContractValueProductFamily::Iswl => {
            let sf_open = pre.side_fund_raw * pre.inforce;
            let sf_close = if still_inforce {
                entry.side_fund_in_force()
            } else {
                0.0
            };
            scratch.set_expected_side_fund(expected_magnitude(sf_open, sf_close));
            let charges = period.coi_charge + period.expense_charges;
            let neg_fund_release = period.uncollected_fund_charges
                - (period.coi_charge_shortfall + period.expense_charges_shortfall
                    - period.uncollectable_charges_collected);
            let mut sf = scratch.take_account("side_fund", BalanceKind::SideFund);
            sf.opening = sf_open;
            sf.allocated_premium = period.premium_to_fund;
            sf.net_transfers = -period.premium_from_fund;
            sf.interest_or_return = period.interest_credited;
            sf.charges = charges;
            sf.claims_released = period.av_released_at_death;
            sf.surrender_released = period.av_released_at_lapse;
            sf.maturity_released = period.av_released_at_maturity;
            sf.noncash_adjustment = -neg_fund_release;
            sf.closing = sf_close;
            sf.inforce_weight = eom_inforce;
            sf.inforce_weighted_closing = sf_close;
            scratch.obs.accounts.push(sf);

            // Also record floored credited_fund as AccountValue so block AV matches MonthlyBlockResult.
            let av_open = pre.credited_fund * pre.inforce;
            scratch
                .set_expected_account("account_value", expected_magnitude(av_open, closing_pool));
            let sf_floor = (closing_pool - sf_close) - (av_open - sf_open);
            let mut av = scratch.take_account("account_value", BalanceKind::AccountValue);
            av.opening = av_open;
            av.allocated_premium = period.premium_to_fund;
            av.net_transfers = -period.premium_from_fund;
            av.interest_or_return = period.interest_credited;
            av.charges = charges;
            av.claims_released = period.av_released_at_death;
            av.surrender_released = period.av_released_at_lapse;
            av.maturity_released = period.av_released_at_maturity;
            av.noncash_adjustment = sf_floor - neg_fund_release;
            av.closing = closing_pool;
            av.inforce_weight = eom_inforce;
            av.inforce_weighted_closing = closing_pool;
            scratch.obs.accounts.push(av);

            if period.premium_from_fund > 0.0 {
                scratch.push_transfer_pair(
                    "iswl_premium_offset",
                    "side_fund",
                    "premium",
                    period.premium_from_fund,
                );
            }
            let gcv_open = pre.iswl_gcv;
            let gcv_close = if still_inforce {
                period.guaranteed_cash_value
            } else {
                0.0
            };
            if let Some(mag) = expected_positive_magnitude(gcv_open, gcv_close) {
                scratch.push_expected_guarantee(
                    GuaranteeBaseKind::GuaranteedCashValue,
                    "iswl_gcv",
                    mag,
                );
            }
            if gcv_open > 0.0 || gcv_close > 0.0 {
                scratch.push_guarantee(
                    GuaranteeBaseKind::GuaranteedCashValue,
                    "iswl_gcv",
                    gcv_open,
                    (gcv_close - gcv_open).max(0.0),
                    0.0,
                    (gcv_open - gcv_close).max(0.0),
                    0.0,
                    0.0,
                    gcv_close,
                    true,
                    true,
                    false,
                );
            }
        }
        ContractValueProductFamily::ParWl => {
            let opening = pre.credited_fund * pre.inforce;
            scratch.set_expected_account(
                "dividend_deposits",
                expected_magnitude(opening, closing_pool),
            );
            let (rel_d, rel_l, rel_m) = period.par_wl.as_deref().map_or((0.0, 0.0, 0.0), |d| {
                (
                    d.deposit_paid_at_death,
                    d.deposit_paid_at_lapse,
                    d.deposit_paid_at_maturity,
                )
            });
            let mut a = scratch.take_account("dividend_deposits", BalanceKind::AccountValue);
            a.opening = opening;
            a.allocated_premium = period.dividend_to_deposit;
            a.net_transfers = -period.premium_from_fund;
            a.interest_or_return = period.interest_credited;
            a.claims_released = rel_d;
            a.surrender_released = rel_l;
            a.maturity_released = rel_m;
            a.closing = closing_pool;
            a.inforce_weight = eom_inforce;
            a.inforce_weighted_closing = closing_pool;
            scratch.obs.accounts.push(a);

            if period.premium_from_fund > 0.0 {
                scratch.push_transfer_pair(
                    "par_wl_premium_reduction",
                    "dividend_deposits",
                    "premium",
                    period.premium_from_fund,
                );
            }
        }
        ContractValueProductFamily::Fixed => {}
    }

    scratch.set_expected_loan(expected_loan_magnitude(pre, entry, period, still_inforce));
    scratch.obs.loan = loan_observation(pre, entry, period, still_inforce);
    scratch.obs.lapse_prevention = (period.lapse_prevention_gap > 0.0
        || period.lapse_prevention_top_up > 0.0)
        .then(|| LapsePreventionObservation {
            raw_gap: period.lapse_prevention_gap,
            applied_top_up: period.lapse_prevention_top_up,
            cap: None,
            budget_shortfall: (period.lapse_prevention_gap - period.lapse_prevention_top_up)
                .max(0.0),
        });
}

/// Extract block-month reported totals for one marched [`MonthlyBlockResult`] (`None` for month 0).
pub(super) fn reported_value_totals_for_month(
    scenario_id: usize,
    block_id: &str,
    m: &MonthlyBlockResult,
) -> Option<ReportedBlockValueTotals> {
    if m.month == 0 {
        return None;
    }
    Some(ReportedBlockValueTotals {
        scenario_id,
        block_id: block_id.to_string(),
        month: m.month,
        reported_account_value: m.total_account_value,
        reported_policy_loans: m.total_policy_loans,
        reported_side_fund: m.total_side_fund,
    })
}

/// Extract block-month reported totals from marched ALM [`MonthlyBlockResult`]s (`month >= 1`).
pub fn reported_value_totals_from_block_results(
    scenario_id: usize,
    block_results: &HashMap<String, Vec<MonthlyBlockResult>>,
) -> Vec<ReportedBlockValueTotals> {
    let mut block_ids: Vec<&String> = block_results.keys().collect();
    block_ids.sort();
    let mut out = Vec::new();
    for block_id in block_ids {
        for m in &block_results[block_id] {
            if let Some(bt) = reported_value_totals_for_month(scenario_id, block_id, m) {
                out.push(bt);
            }
        }
    }
    out
}

/// Reconcile a scenario's Phase-2 contract-value observations against its [`MonthlyBlockResult`]s.
pub fn reconcile_alm_contract_values(
    scenario_id: usize,
    observations: &[PolicyMonthContractValueObservation],
    block_results: &HashMap<String, Vec<MonthlyBlockResult>>,
    numerical_policy: &NumericalPolicy,
) -> Result<ContractValueVerificationReport, String> {
    let reported = reported_value_totals_from_block_results(scenario_id, block_results);
    reconcile_contract_values(observations, &reported, numerical_policy)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;

    use actuarial_math::annuity::{DeferredAnnuityTemplate, FixedAnnuityTemplate};
    use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
    use actuarial_math::fixed::FixedProductTemplate;
    use chrono::NaiveDate;
    use flexible_engine::{
        FlexibleAssumptions, PolicyOverrides, PolicyState, UniversalLifeProduct,
    };

    use super::*;
    use crate::alm::asset_model::SimpleAssetModel;
    use crate::alm::credited_rate::PriorMonthEarned;
    use crate::alm::tests::test_mortality;
    use crate::alm::types::{
        AlmRunConfig, AssetPortfolio, BlockState, EconomicScenario, MonthlyEconomicData,
    };
    use crate::alm::{
        AlmOrchestrator, AlmParallelConfig, AssetModel, CreditedRateStrategy,
        DeferredAnnuityBlockProduct, FixedBlockProduct,
    };

    fn mk_entry(id: &str, pid: &str, pkey: &str, age: u32, av: f64, inf: f64) -> PolicyStateEntry {
        let mut state = PolicyState::with_details(av, 100_000.0, age);
        state.inforce = inf;
        PolicyStateEntry {
            policy_id: id.into(),
            product_id: pid.into(),
            product_key: pkey.into(),
            issue_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            state,
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 1_200.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract: ContractState::None,
        }
    }

    fn mk_products() -> HashMap<String, Arc<BlockProduct>> {
        let ul = UniversalLifeProduct::new("UL_TEST", 40, 100_000.0, 1_200.0);
        let term = FixedBlockProduct {
            product_code: "TERM_1".into(),
            issue_age: 40,
            template: FixedProductTemplate::Term {
                term_years: 1,
                premium_term: None,
                is_decreasing: false,
            },
            characteristics: HashMap::new(),
            loan_utilization: 0.0,
        };
        let da = DeferredAnnuityBlockProduct::new(
            "MYGA".into(),
            55,
            DeferredAnnuityTemplate::Fixed(FixedAnnuityTemplate {
                product_code: "MYGA".into(),
                declared_rate: 0.04,
                gmir: 0.01,
                guarantee_years: 5,
                nonforfeiture_rate: 0.02,
                surrender_charge: vec![0.05],
                free_withdrawal_pct: 0.10,
            }),
            HashMap::new(),
        );
        HashMap::from([
            ("ul_k".into(), Arc::new(BlockProduct::UniversalLife(ul))),
            ("term_k".into(), Arc::new(BlockProduct::Fixed(term))),
            ("myga_k".into(), Arc::new(BlockProduct::DeferredAnnuity(da))),
        ])
    }

    fn mk_block(policies: Vec<PolicyStateEntry>) -> BlockState {
        BlockState {
            block_id: "mixed".into(),
            asset_portfolio: AssetPortfolio::new(500_000.0),
            policies,
            credited_rates: BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        }
    }

    fn mk_econ(months: u32) -> AlmRunConfig {
        AlmRunConfig {
            projection_months: months,
            seed_credited_rate: 0.04,
            economic_scenario: EconomicScenario {
                months: (0..=months)
                    .map(|m| MonthlyEconomicData {
                        month: m,
                        risk_free_rate: 0.04,
                        credit_spread: 0.01,
                        yield_curve: None,
                        factor_values: None,
                        derived: Vec::new(),
                        equity_return: Some(0.0),
                    })
                    .collect(),
            },
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        }
    }

    #[test]
    fn mixed_block_passes_contract_value_verification_and_seq_par_bit_identical() {
        let mortality = test_mortality();
        let lapse = LapseTable::new_simple(
            vec![0.02; 50],
            LapseMetadata::new(
                "L".into(),
                "UL".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            50,
        )
        .unwrap();
        let base_a = FlexibleAssumptions::new(&mortality, 0.04).with_lapse(&lapse);
        let products = mk_products();
        let assumptions: HashMap<String, FlexibleAssumptions<'_>> = products
            .keys()
            .map(|k| (k.clone(), base_a.clone()))
            .collect();
        let asset_models: HashMap<String, Box<dyn AssetModel>> =
            HashMap::from([("mixed".into(), Box::new(SimpleAssetModel) as _)]);
        let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("mixed".into(), Box::new(PriorMonthEarned) as _)]);

        let mut policies = vec![
            mk_entry("P_UL_NEG", "UL_TEST", "ul_k", 40, -10.0, 1.0),
            mk_entry("P_TERM1", "TERM_1", "term_k", 40, 0.0, 0.85),
            mk_entry("P_MYGA", "MYGA", "myga_k", 55, 10_000.0, 1.0),
        ];
        for i in 0..80 {
            policies.push(mk_entry(
                &format!("P_UL_{i:02}"),
                "UL_TEST",
                "ul_k",
                30 + (i % 25) as u32,
                2_000.0 + i as f64 * 100.0,
                if i % 7 == 0 { 0.85 } else { 1.0 },
            ));
        }
        let block = mk_block(policies);
        let econ = mk_econ(6);

        let seq_res = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit)
        .run(
            &mut [block.clone()],
            &econ,
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );
        let par_res = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig {
                block_parallel_threshold: 1,
                policy_parallel_threshold: 1,
            },
        )
        .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit)
        .run(
            &mut [block.clone()],
            &econ,
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );

        let seq_cv = seq_res
            .contract_value_verification
            .as_ref()
            .expect("contract_value_verification present");
        assert!(seq_cv.all_passed(), "{:?}", seq_cv.exceptions);
        assert_eq!(
            seq_res.contract_value_observations.len(),
            par_res.contract_value_observations.len()
        );
        assert_eq!(
            seq_res.contract_value_verification,
            par_res.contract_value_verification
        );
        assert_eq!(
            serde_json::to_string(&seq_res.contract_value_observations).unwrap(),
            serde_json::to_string(&par_res.contract_value_observations).unwrap()
        );

        // InlineInvariants: seq vs par byte-identical JSON, empty retained obs, parity with FullAudit.
        let in_seq = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        )
        .run(
            &mut [block.clone()],
            &econ,
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );
        let in_par = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig {
                block_parallel_threshold: 1,
                policy_parallel_threshold: 1,
            },
        )
        .run(
            &mut [block.clone()],
            &econ,
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );
        let mut rev_block = block;
        rev_block.policies.reverse();
        let in_rev = AlmOrchestrator::with_parallel_config(
            products,
            AlmParallelConfig {
                block_parallel_threshold: 1,
                policy_parallel_threshold: 1,
            },
        )
        .run(
            &mut [rev_block],
            &econ,
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );
        assert!(in_seq.contract_value_observations.is_empty());
        assert!(in_par.contract_value_observations.is_empty());
        assert_eq!(
            in_seq.assurance_timing.contract_value.mode,
            Some(actuarial_math::common::FamilyReconciliationMode::inline())
        );
        assert_eq!(
            in_seq.assurance_timing.contract_value.evaluated[0].count,
            seq_res.contract_value_observations.len() as u64
        );
        assert_eq!(in_seq.assurance_timing.contract_value.retained[0].count, 0);
        assert_eq!(
            serde_json::to_string(&in_seq.contract_value_verification).unwrap(),
            serde_json::to_string(&in_par.contract_value_verification).unwrap()
        );
        let in_cv = in_seq.contract_value_verification.as_ref().unwrap();
        let rev_cv = in_rev.contract_value_verification.as_ref().unwrap();
        assert!(in_cv.all_passed(), "{:?}", in_cv.exceptions);
        assert!(in_cv.cohort_bias.percentiles_omitted);
        assert_eq!(
            in_cv.cohort_bias.worst_record_id,
            seq_cv.cohort_bias.worst_record_id
        );
        assert_eq!(
            rev_cv.cohort_bias.worst_record_id,
            seq_cv.cohort_bias.worst_record_id
        );
        assert_eq!(
            in_cv.applicable_policies_checked,
            seq_cv.applicable_policies_checked
        );
        assert_eq!(in_cv.policy_month_count, seq_cv.policy_month_count);
        assert_eq!(in_cv.total_exception_count, seq_cv.total_exception_count);
        assert_eq!(in_cv.exceptions, seq_cv.exceptions);
    }

    #[test]
    fn inline_cv_cursor_safety_scratch_reuse_audit_retention_and_abort() {
        use std::collections::HashSet;

        use crate::alm::population::ContractValueCursorSet;
        use crate::alm::run_state::AlmEvidence as Ev;
        use actuarial_math::common::{ContractValueCursor, ReconciliationMode};

        // 1. ContractValueCursorSet ID-safety and measured heap footprint.
        let p0 = mk_entry("P0", "UL_TEST", "ul_k", 40, 1_000.0, 1.0);
        let p1 = mk_entry("P1", "UL_TEST", "ul_k", 40, 2_000.0, 1.0);
        let p2 = mk_entry("P2", "UL_TEST", "ul_k", 40, 3_000.0, 1.0);
        assert!(ContractValueCursorSet::init(0, "BLK", &[p0.clone(), p0.clone()]).is_err());
        let mut cs = ContractValueCursorSet::init(0, "BLK", &[p0.clone(), p1.clone()]).unwrap();
        assert!(cs.validate(0, "BLK", &[p0.clone(), p1.clone()]).is_ok());
        assert!(cs.validate(1, "BLK", &[p0.clone(), p1.clone()]).is_err());
        assert!(cs.validate(0, "OTHER", &[p0.clone(), p1.clone()]).is_err());
        assert!(cs.validate(0, "BLK", std::slice::from_ref(&p0)).is_err());
        assert!(cs.validate(0, "BLK", &[p1.clone(), p0.clone()]).is_err());
        assert!(cs.validate(0, "BLK", &[p0.clone(), p2.clone()]).is_err());
        assert!(cs.validate(0, "BLK", &[p0.clone(), p0.clone()]).is_err());

        let base_bytes = cs.heap_bytes_estimate();
        assert!(
            base_bytes
                >= std::mem::size_of::<ContractValueCursorSet>()
                    + 2 * (std::mem::size_of::<crate::alm::population::ContractValueCursorEntry>()
                        + 2)
        );
        let rule = NumericalPolicy::default_policy()
            .metric(actuarial_math::common::ACCOUNT_VALUE_METRIC_ID)
            .unwrap()
            .deterministic
            .clone()
            .unwrap();
        let mut scratch = CvScratch::new();
        let pre_ul = PreStepContractSnapshot::capture(&p0, 0.0);
        let per = MonthlyPeriod {
            premium: 100.0,
            coi_charge: 10.0,
            interest_credited: 5.0,
            ..Default::default()
        };
        let mut p0_post = p0.clone();
        p0_post.state.account_value = 1_095.0;
        fill_stepped_policy(&mut scratch, 0, "BLK", 1, &p0_post, &pre_ul, None, &per);
        let mut part = actuarial_math::common::ContractValueChunkPartial::new(0, "BLK", 1);
        part.push_observation(&scratch.obs, &mut cs.entries_mut()[0].state, &rule)
            .unwrap();
        let after_first_key = cs.entries_mut()[0].state.heap_bytes();
        assert!(after_first_key > 0);
        // Steady-state second month allocates zero additional cursor bytes.
        let pre_m2 = PreStepContractSnapshot::capture(&p0_post, 0.0);
        let mut per2 = MonthlyPeriod::default();
        fill_stepped_policy(&mut scratch, 0, "BLK", 2, &p0_post, &pre_m2, None, &per2);
        let mut part2 = actuarial_math::common::ContractValueChunkPartial::new(0, "BLK", 2);
        part2
            .push_observation(&scratch.obs, &mut cs.entries_mut()[0].state, &rule)
            .unwrap();
        assert_eq!(cs.entries_mut()[0].state.heap_bytes(), after_first_key);
        eprintln!(
            "cv_cursor_metrics: size_of::<ContractValueCursor>()={} size_of::<ContractValueCursorEntry>()={} single_account_heap_bytes={} two_policy_set_base_bytes={} two_policy_set_after_one_key_bytes={}",
            std::mem::size_of::<ContractValueCursor>(),
            std::mem::size_of::<crate::alm::population::ContractValueCursorEntry>(),
            after_first_key,
            base_bytes,
            cs.heap_bytes_estimate(),
        );
        let _ = ContractValueCursor::default().heap_bytes();

        // 2. CvScratch zero-reallocation stability across alternating product shapes after warm-up.
        let products = mk_products();
        let da_prod = products.get("myga_k").map(|a| &**a);
        let term_prod = products.get("term_k").map(|a| &**a);
        let ul_prod = products.get("ul_k").map(|a| &**a);
        let mut da_entry = mk_entry("P_DA", "MYGA", "myga_k", 55, 10_000.0, 1.0);
        da_entry.contract = ContractState::DeferredAnnuity {
            state: actuarial_math::policy_month::deferred_annuity::DeferredAnnuityState {
                gmdb_base: 10_000.0,
                gwb: 10_000.0,
                mgsv: 9_000.0,
                ..Default::default()
            },
        };
        use actuarial_math::policy_month::fund::CoiMode;
        use actuarial_math::policy_month::iswl::CoiRateBasis;
        use actuarial_math::policy_month::iswl_template::{IswlCell, IswlTemplate, LoadDesign};
        use actuarial_math::policy_month::par_wl_template::ParWlTemplate;
        let mut par_entry = mk_entry("P_PAR", "PAR_WL", "par_k", 40, 500.0, 1.0);
        let par_prod = BlockProduct::ParWl(crate::alm::ParWlBlockProduct {
            product_code: "PAR_WL".into(),
            issue_age: 40,
            template: ParWlTemplate {
                premium_years: 100,
                cash_value_factors: vec![0.0; 75],
                minimum_accumulation_rate: 0.03,
                loan: None,
            },
            characteristics: HashMap::new(),
            loan_utilization: 0.0,
        });
        let iswl_entry = mk_entry("P_ISWL", "ISWL", "iswl_k", 40, 1_000.0, 1.0);
        let iswl_prod = BlockProduct::Iswl(crate::alm::IswlBlockProduct {
            product_code: "ISWL".into(),
            issue_age: 40,
            template: IswlTemplate {
                premium_years: 100,
                cash_value_factors: vec![0.0; 75],
                guaranteed_rate: 0.03,
                coi_rates: "u".into(),
                coi_rate_basis: CoiRateBasis::Monthly,
                coi_mode: CoiMode::Monthly,
                load_design: LoadDesign::NetPremium {
                    net_premium_per_unit_table: "u".into(),
                },
                loan: None,
            },
            cell: IswlCell {
                coi_rates_monthly_per_1000: vec![0.08; 75],
                net_premium_per_unit: 15.0,
            },
            characteristics: HashMap::new(),
            loan_utilization: 0.0,
        });
        let term_entry = mk_entry("P_TM", "TERM_1", "term_k", 40, 0.0, 1.0);
        let per_ul = MonthlyPeriod {
            premium: 100.0,
            coi_charge: 10.0,
            interest_credited: 5.0,
            withdrawal_amount: 2.0,
            ..Default::default()
        };
        let per_tr = MonthlyPeriod {
            premium_from_fund: 50.0,
            guaranteed_cash_value: 100.0,
            ..Default::default()
        };
        par_entry.state.account_value = 500.0;
        per2.interest_credited = 0.0;
        let run_shapes = |s: &mut CvScratch| {
            let pre = PreStepContractSnapshot::capture(&p0, 0.0);
            fill_stepped_policy(s, 0, "BLK", 1, &p0_post, &pre, ul_prod, &per_ul);
            s.recycle();
            let pre = PreStepContractSnapshot::capture(&da_entry, 0.0);
            fill_stepped_policy(s, 0, "BLK", 1, &da_entry, &pre, da_prod, &per2);
            s.recycle();
            let pre = PreStepContractSnapshot::capture(&iswl_entry, 100.0);
            fill_stepped_policy(s, 0, "BLK", 1, &iswl_entry, &pre, Some(&iswl_prod), &per_tr);
            s.recycle();
            let pre = PreStepContractSnapshot::capture(&par_entry, 0.0);
            fill_stepped_policy(s, 0, "BLK", 1, &par_entry, &pre, Some(&par_prod), &per_tr);
            s.recycle();
            let pre = PreStepContractSnapshot::capture(&term_entry, 0.0);
            fill_stepped_policy(s, 0, "BLK", 1, &term_entry, &pre, term_prod, &per2);
            assert_eq!(
                s.obs.expected_presence.as_ref(),
                Some(&ContractValueExpectedPresence::default()),
                "Fixed product must have no stale expected_presence after other families"
            );
            s.recycle();
            let pre = PreStepContractSnapshot::capture(&da_entry, 0.0);
            fill_departure(s, 0, "BLK", 1, &da_entry, &pre, da_prod, &per2);
            s.recycle();
        };
        let mut s = CvScratch::new();
        // Warm up across all shapes twice so LIFO pool slots settle at max static label lengths.
        run_shapes(&mut s);
        run_shapes(&mut s);
        #[derive(Debug, PartialEq, Eq)]
        struct CapSnapshot {
            top: [usize; 13],
            accounts: Vec<(usize, usize)>,
            events: Vec<usize>,
            guarantees: Vec<usize>,
            expected_guarantees: Vec<usize>,
            transfers: Vec<(usize, usize)>,
            legs: Vec<usize>,
        }
        let cap_snapshot = |sc: &CvScratch| CapSnapshot {
            top: [
                sc.obs.block_id.capacity(),
                sc.obs.policy_id.capacity(),
                sc.obs.accounts.capacity(),
                sc.obs.guarantees.capacity(),
                sc.obs.transfers.capacity(),
                sc.accounts_pool.capacity(),
                sc.events_pool.capacity(),
                sc.guarantees_pool.capacity(),
                sc.transfers_pool.capacity(),
                sc.legs_pool.capacity(),
                sc.expected_acct_id_pool
                    .as_ref()
                    .map_or(0, String::capacity),
                sc.obs
                    .expected_presence
                    .as_ref()
                    .map_or(0, |e| e.guarantees.capacity()),
                sc.expected_guarantees_pool.capacity(),
            ],
            accounts: sc
                .accounts_pool
                .iter()
                .map(|a| (a.balance_id.capacity(), a.events.capacity()))
                .collect(),
            events: sc
                .events_pool
                .iter()
                .map(|e| e.event_name.capacity())
                .collect(),
            guarantees: sc
                .guarantees_pool
                .iter()
                .map(|g| g.base_id.capacity())
                .collect(),
            expected_guarantees: sc
                .expected_guarantees_pool
                .iter()
                .map(|g| g.base_id.capacity())
                .collect(),
            transfers: sc
                .transfers_pool
                .iter()
                .map(|t| (t.transfer_id.capacity(), t.legs.capacity()))
                .collect(),
            legs: sc
                .legs_pool
                .iter()
                .map(|l| l.account_id.capacity())
                .collect(),
        };
        let before = cap_snapshot(&s);
        for _ in 0..20 {
            run_shapes(&mut s);
        }
        assert_eq!(
            cap_snapshot(&s),
            before,
            "CvScratch capacities must stay strictly stable across alternating shapes after warm-up"
        );

        // 3. Zero / partial / complete audit_policy_ids retention invariance.
        let mortality = test_mortality();
        let lapse = LapseTable::new_simple(
            vec![0.02; 50],
            LapseMetadata::new(
                "L".into(),
                "UL".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            50,
        )
        .unwrap();
        let base_a = FlexibleAssumptions::new(&mortality, 0.04).with_lapse(&lapse);
        let assumptions: HashMap<String, FlexibleAssumptions<'_>> = products
            .keys()
            .map(|k| (k.clone(), base_a.clone()))
            .collect();
        let asset_models: HashMap<String, Box<dyn AssetModel>> =
            HashMap::from([("mixed".into(), Box::new(SimpleAssetModel) as _)]);
        let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("mixed".into(), Box::new(PriorMonthEarned) as _)]);
        let blk = mk_block(vec![
            mk_entry("PA", "UL_TEST", "ul_k", 40, 2_000.0, 1.0),
            mk_entry("PB", "UL_TEST", "ul_k", 42, 3_000.0, 1.0),
        ]);
        let econ = mk_econ(3);
        let mut reports = Vec::new();
        for (audit, want_retained) in [
            (HashSet::new(), 0usize),
            (HashSet::from(["PA".to_string()]), 3usize),
            (HashSet::from(["PA".to_string(), "PB".to_string()]), 6usize),
        ] {
            let mut orch = AlmOrchestrator::with_parallel_config(
                products.clone(),
                AlmParallelConfig::sequential(),
            )
            .with_reconciliation_mode(ReconciliationMode::InlineInvariants);
            orch.audit_policy_ids = audit;
            let res = orch.run(
                &mut [blk.clone()],
                &econ,
                &asset_models,
                &strategies,
                &assumptions,
                None,
                None,
            );
            assert_eq!(res.contract_value_observations.len(), want_retained);
            assert_eq!(res.assurance_timing.contract_value.evaluated[0].count, 6);
            assert_eq!(
                res.assurance_timing.contract_value.retained[0].count,
                want_retained as u64
            );
            reports.push(res.contract_value_verification.unwrap());
        }
        assert_eq!(reports[0], reports[1]);
        assert_eq!(reports[1], reports[2]);

        // 4. Post-Phase-2 missing-asset-model abort taints InlineContractValue.
        let orch = AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
            .with_reconciliation_mode(ReconciliationMode::InlineInvariants);
        orch.begin_scenario_run();
        let mut blk_abort = blk;
        let dc = crate::diagnostics::DiagnosticCollector::new();
        let disp = crate::alm::events::AlmEventDispatcher::default();
        let step = orch.run_block_month_step_outer(
            &mut blk_abort,
            1,
            &econ,
            &HashMap::new(),
            &strategies,
            &assumptions,
            &dc,
            &disp,
        );
        assert!(step.is_none());
        let st = orch.scenario_state();
        assert!(st.is_tainted(Ev::InlineContractValue));
        assert!(st.inline_contract_value_error.lock().unwrap().is_some());
    }

    #[test]
    fn cv_scratch_reuse_matches_fresh_scratch() {
        use crate::alm::types::{ContractState, PolicyStateEntry};
        use chrono::NaiveDate;
        use flexible_engine::{MonthlyPeriod, PolicyOverrides, PolicyState};

        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mk_entry = |id: &str, av: f64| PolicyStateEntry {
            policy_id: id.into(),
            product_id: "UL_TEST".into(),
            product_key: "ul_k".into(),
            issue_date: start,
            state: PolicyState::with_details(av, 100_000.0, 40),
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 1_200.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract: ContractState::None,
        };
        let mut reused = CvScratch::new();
        let sequence = [
            ("BLK_A", 1u32, "P1", 10_000.0, 10_200.0, 100.0),
            ("BLK_A", 1u32, "P2", 20_000.0, 20_150.0, 200.0),
            ("BLK_B", 2u32, "P3", 5_000.0, 5_050.0, 50.0),
            ("BLK_A", 3u32, "P4", 8_000.0, 8_100.0, 0.0),
        ];
        for (block_id, month, pid, bom_av, eom_av, prem) in sequence {
            let entry = mk_entry(pid, eom_av);
            let pre = PreStepContractSnapshot {
                raw_account_value: bom_av,
                credited_fund: bom_av,
                side_fund_raw: 0.0,
                inforce: 1.0,
                loan_principal: 0.0,
                loan_capitalised_interest: 0.0,
                loan_accrued_interest: 0.0,
                iswl_gcv: 0.0,
                da_bases: None,
            };
            let period = MonthlyPeriod {
                month,
                premium: prem,
                eom_account_value: eom_av,
                ..Default::default()
            };
            fill_stepped_policy(&mut reused, 0, block_id, month, &entry, &pre, None, &period);
            let mut fresh = CvScratch::new();
            fill_stepped_policy(&mut fresh, 0, block_id, month, &entry, &pre, None, &period);
            assert_eq!(reused.obs, fresh.obs);
            reused.recycle();
        }
    }

    #[test]
    fn all_five_families_par_wl_departure_and_da_guarantee_omission() {
        use crate::alm::{
            DividendScaleBook, DividendScaleOpening, ParWlReserveSchedule, PolicyLoan,
        };
        use actuarial_math::common::{
            ContractValueExceptionKind as K, ReconciliationMode, reconcile_contract_values,
        };
        use actuarial_math::fixed::{crvm_whole_life_reserves, whole_life_values};
        use actuarial_math::policy_month::{
            deferred_annuity::{CreditState, DeferredAnnuityState},
            deposit::Deposit,
            fund::{CoiMode, Fund},
            iswl::CoiRateBasis,
            iswl_template::{IswlCell, IswlTemplate, LoadDesign},
            loan::{Loan, LoanTerms},
            par_wl::{Election, ParWlCell, ParWlState},
            par_wl_template::ParWlTemplate,
        };
        use chrono::NaiveDate;
        use flexible_engine::assumption_bundle::{Frequency, InflationConfig, InflationMode};
        use flexible_engine::{MonthlyPeriod, assumptions::resolved::ResolvedExpenses};

        let start = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        let mut products = mk_products();
        let factors: Vec<f64> = (0..75).map(|y| (0.02 * y as f64).min(0.9)).collect();
        macro_rules! ins {
            ($k:expr; $v:expr) => {
                products.insert($k.into(), Arc::new($v));
            };
        }
        ins!("iswl_k"; BlockProduct::Iswl(crate::alm::IswlBlockProduct { product_code: "ISWL".into(), issue_age: 45, template: IswlTemplate { premium_years: 100, cash_value_factors: factors.clone(), guaranteed_rate: 0.03, coi_rates: "u".into(), coi_rate_basis: CoiRateBasis::Monthly, coi_mode: CoiMode::Monthly, load_design: LoadDesign::NetPremium { net_premium_per_unit_table: "u".into() }, loan: None }, cell: IswlCell { coi_rates_monthly_per_1000: vec![0.08; 75], net_premium_per_unit: 15.0 }, characteristics: HashMap::new(), loan_utilization: 0.0 }));
        ins!("par_k"; BlockProduct::ParWl(crate::alm::ParWlBlockProduct { product_code: "PAR_WL".into(), issue_age: 45, template: ParWlTemplate { premium_years: 100, cash_value_factors: factors.clone(), minimum_accumulation_rate: 0.03, loan: None }, characteristics: HashMap::new(), loan_utilization: 0.0 }));
        ins!("wl_k"; BlockProduct::Fixed(FixedBlockProduct { product_code: "WL_L".into(), issue_age: 45, template: FixedProductTemplate::WholeLife { premium_years: 20, cash_value_factors: Some((0..50).map(|y| (0.03 * y as f64).min(0.9)).collect()), loan: Some(LoanTerms::new(0.06).unwrap()) }, characteristics: HashMap::new(), loan_utilization: 0.0 }));

        let mut iswl_e = mk_entry("P_ISWL", "ISWL", "iswl_k", 45, 0.0, 1.0);
        iswl_e.issue_date = start;
        iswl_e.state.policy_month = 11; // crosses anniversary at month 2 (GCV 0 -> positive)
        iswl_e.overrides.annual_premium = 2_400.0;
        iswl_e.contract = ContractState::Iswl {
            fund: Fund { value: 2_000.0 },
            charge_excess_total: 0.0,
            offset_elected: false,
            loan: None,
        };
        let mut da_e = mk_entry("P_DA", "MYGA", "myga_k", 55, 10_000.0, 1.0);
        da_e.issue_date = start;
        da_e.contract = ContractState::DeferredAnnuity {
            state: DeferredAnnuityState {
                account_value: 10_000.0,
                free_wd_base: 10_000.0,
                free_wd_remaining: 1_000.0,
                credit: CreditState::declared(0.04, 60, 0.01),
                mgsv: 9_000.0,
                ..Default::default()
            },
        };
        let mut par_e = mk_entry("P_PAR", "PAR_WL", "par_k", 45, 0.0, 1.0);
        par_e.issue_date = start;
        par_e.overrides.annual_premium = 2_400.0;
        par_e.contract = ContractState::ParWl {
            state: ParWlState {
                accumulate: Deposit { value: 500.0 },
                ..Default::default()
            },
            election: Election {
                accumulate: 1.0,
                ..Election::default()
            },
            loan: None,
        };
        let mut wl_e = mk_entry("P_WL", "WL_L", "wl_k", 45, 0.0, 1.0);
        wl_e.issue_date = start;
        wl_e.state.policy_month = 37;
        wl_e.contract = ContractState::WholeLife {
            loan: PolicyLoan {
                terms: LoanTerms::new(0.06).unwrap(),
                loan: Loan {
                    principal: 1_000.0,
                    ..Loan::default()
                },
            },
        };
        let mut ul_e = mk_entry("P_UL", "UL_TEST", "ul_k", 40, 2_000.0, 1.0);
        ul_e.issue_date = start;

        let par_dep_prod = products["par_k"].clone();
        let par_dep_entry = par_e.clone();
        let par_exp = Arc::new(ResolvedExpenses::new(
            "test".into(),
            InflationConfig {
                mode: InflationMode::Flat,
                base_date: None,
                rate: Some(0.0),
                vector: None,
                vector_frequency: Frequency::default(),
                scenario_index: None,
                real_rate: None,
                margin: None,
                rationale: String::new(),
            },
            Vec::new(),
        ));
        let mortality = test_mortality();
        let base_a = FlexibleAssumptions::new(&mortality, 0.04);
        let mut assumptions: HashMap<String, FlexibleAssumptions<'_>> = products
            .keys()
            .map(|k| (k.clone(), base_a.clone()))
            .collect();
        assumptions.get_mut("par_k").unwrap().expenses = Some(&par_exp);
        let asset_models: HashMap<String, Box<dyn AssetModel>> =
            HashMap::from([("mixed".into(), Box::new(SimpleAssetModel) as _)]);
        let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("mixed".into(), Box::new(PriorMonthEarned) as _)]);
        let mut econ = mk_econ(3);
        econ.projection_start_date = start;
        let mut block = mk_block(vec![ul_e, da_e, iswl_e, par_e, wl_e]);
        block.dividend_scales.insert(
            "PAR_WL".into(),
            DividendScaleBook::open(
                &DividendScaleOpening {
                    interest_rate: 0.048,
                    expense_per_unit: 0.0003,
                    deposit_rate: 0.04,
                    ytd_income: 0.0,
                    ytd_base: 0.0,
                    ytd_expected_expense: 0.0,
                    ytd_actual_expense: 0.0,
                },
                0.005,
                0.01,
            ),
        );
        let mut orch = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_reconciliation_mode(ReconciliationMode::FullAudit);
        let crvm = crvm_whole_life_reserves(45, None, 100, &mortality, 0.04).unwrap();
        let par_cell = ParWlCell {
            base_reserve: ParWlCell::base_reserve_by_year(&crvm.terminal, &factors),
            dividend_bundle: "div_test".into(),
            expected_interest: 0.04,
            expected_mortality: Arc::new(mortality.clone()),
            guaranteed: whole_life_values(45, None, &mortality, 0.03).unwrap(),
            valuation: whole_life_values(45, None, &mortality, 0.04).unwrap(),
        };
        let par_sched = Arc::new(ParWlReserveSchedule {
            basis: "statutory".into(),
            crvm_terminal: crvm.terminal,
            cash_value_factors: factors,
            cell: Arc::new(par_cell),
            expected_expenses: par_exp.clone(),
        });
        orch.par_wl_reserves
            .insert("par_k".into(), par_sched.clone());
        let res = orch.run(
            &mut [block.clone()],
            &econ,
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );
        let cv = res.contract_value_verification.as_ref().unwrap();
        assert!(cv.all_passed(), "{:?}", cv.exceptions);
        assert_eq!(cv.exception_counts_by_kind.get(&K::OmittedBalance), None);
        assert!(
            res.contract_value_observations.iter().any(|o| {
                o.policy_id == "P_ISWL"
                    && o.guarantees
                        .iter()
                        .any(|g| g.base_id == "iswl_gcv" && g.opening == 0.0 && g.closing > 0.0)
            }),
            "expected ISWL GCV 0 -> positive anniversary transition"
        );
        assert!(res.contract_value_observations.iter().any(|o| {
            o.policy_id == "P_PAR"
                && o.accounts
                    .iter()
                    .any(|a| a.balance_id == "dividend_deposits" && a.closing > 0.0)
        }));
        assert!(
            res.contract_value_observations
                .iter()
                .any(|o| o.policy_id == "P_WL" && o.loan.is_some())
        );

        // Mutation: drop a real DA guarantee base from month 2 (totals have no guarantee field).
        let mut obs = res.contract_value_observations.clone();
        let da_m2 = obs
            .iter_mut()
            .find(|o| o.policy_id == "P_DA" && o.month == 2 && !o.guarantees.is_empty())
            .expect("DA m2 observation with guarantee");
        let dropped = da_m2.guarantees.remove(0);
        let reported: Vec<_> = res.block_results["mixed"]
            .iter()
            .filter_map(|m| reported_value_totals_for_month(0, "mixed", m))
            .collect();
        let mut_rep =
            reconcile_contract_values(&obs, &reported, &NumericalPolicy::default_policy()).unwrap();
        assert!(mut_rep.av01_passed && mut_rep.av02_passed && !mut_rep.av03_passed);
        assert_eq!(
            mut_rep.exception_counts_by_kind.get(&K::OmittedBalance),
            Some(&1),
            "{:?}",
            mut_rep.exceptions
        );
        let ex = &mut_rep.exceptions[0];
        let want_bal = format!("guarantee:{}:{}", dropped.kind.as_str(), dropped.base_id);
        assert_eq!(
            (
                ex.month,
                ex.policy_id.as_str(),
                ex.balance_id.as_str(),
                ex.actual,
                ex.abs_diff
            ),
            (2, "P_DA", want_bal.as_str(), None, None)
        );

        // Regression: ParWl step followed by fill_departure uses "dividend_deposits" cleanly.
        let mut sc = CvScratch::new();
        let pre1 = PreStepContractSnapshot::capture(&par_dep_entry, 0.0);
        let per1 = MonthlyPeriod {
            month: 1,
            ..Default::default()
        };
        fill_stepped_policy(
            &mut sc,
            0,
            "B0",
            1,
            &par_dep_entry,
            &pre1,
            Some(&par_dep_prod),
            &per1,
        );
        let o1 = sc.obs.clone();
        sc.recycle();
        let pre2 = PreStepContractSnapshot::capture(&par_dep_entry, 0.0);
        fill_departure(
            &mut sc,
            0,
            "B0",
            2,
            &par_dep_entry,
            &pre2,
            Some(&par_dep_prod),
            &per1,
        );
        let o2 = sc.obs.clone();
        assert_eq!(o2.accounts[0].balance_id, "dividend_deposits");
        let rep =
            reconcile_contract_values(&[o1, o2], &[], &NumericalPolicy::default_policy()).unwrap();
        assert!(rep.all_passed(), "{:?}", rep.exceptions);

        // #827: NaN operands are never discarded by `f64::max` or `> 0.0` filters.
        for (o, c) in [(f64::NAN, 100.0), (100.0, f64::NAN)] {
            assert!(expected_magnitude(o, c).unwrap().is_nan());
            assert!(expected_positive_magnitude(o, c).unwrap().is_nan());
        }
        // Clean mixed-family ALM runs (FullAudit/InlineInvariants, seq/Rayon) + scenario merge.
        use actuarial_math::common::{
            ACCOUNT_VALUE_METRIC_ID, ContractValueChunkPartial, ContractValueCursor,
            ContractValueInlineAccumulator, merge_scenario_contract_value_reports,
        };
        let policy = NumericalPolicy::default_policy();
        let rule = policy
            .metric(ACCOUNT_VALUE_METRIC_ID)
            .unwrap()
            .deterministic
            .as_ref()
            .unwrap();
        for (mode, par) in [
            (ReconciliationMode::FullAudit, AlmParallelConfig::default()),
            (
                ReconciliationMode::InlineInvariants,
                AlmParallelConfig::sequential(),
            ),
            (
                ReconciliationMode::InlineInvariants,
                AlmParallelConfig::default(),
            ),
        ] {
            let mut o2 = AlmOrchestrator::with_parallel_config(products.clone(), par)
                .with_reconciliation_mode(mode);
            o2.par_wl_reserves.insert("par_k".into(), par_sched.clone());
            let r2 = o2.run(
                &mut [block.clone()],
                &econ,
                &asset_models,
                &strategies,
                &assumptions,
                None,
                None,
            );
            let cv2 = r2.contract_value_verification.as_ref().unwrap();
            assert!(cv2.all_passed(), "{mode:?}: {:?}", cv2.exceptions);
            assert_eq!(
                &merge_scenario_contract_value_reports(&[cv2], &policy).unwrap(),
                cv2
            );
        }
        // Persistent DA guarantee removal & persistent UL account_value removal (matching omitted
        // reported totals) verified in BOTH batch and inline (before settlement) at chunks [1, 2, 64].
        let (mut obs_da, mut obs_ul, mut rep_ul) = (
            res.contract_value_observations.clone(),
            res.contract_value_observations.clone(),
            reported.clone(),
        );
        let (mut rem_da, mut rem_ul) = (0usize, 0usize);
        for o in &mut obs_da {
            if o.policy_id == "P_DA" {
                let b = o.guarantees.len();
                o.guarantees.retain(|g| g.base_id != "mgsv");
                rem_da += b - o.guarantees.len();
            }
        }
        for o in &mut obs_ul {
            if o.policy_id == "P_UL" {
                let mut drop_av = 0.0;
                o.accounts.retain(|a| {
                    let drop = a.balance_id == "account_value";
                    if drop {
                        drop_av += a.inforce_weighted_closing;
                        rem_ul += 1;
                    }
                    !drop
                });
                if let Some(bt) = rep_ul.iter_mut().find(|t| t.month == o.month) {
                    bt.reported_account_value -= drop_av;
                }
            }
        }
        assert_eq!((rem_da, rem_ul), (3, 3));
        for (lbl, obs, rep_t) in [("DA", &obs_da, &reported), ("UL", &obs_ul, &rep_ul)] {
            let bat = reconcile_contract_values(obs, rep_t, &policy).unwrap();
            assert!(
                bat.av01_passed && bat.av02_passed && !bat.av03_passed,
                "{lbl}"
            );
            assert_eq!(
                (
                    bat.exception_counts_by_kind.get(&K::OmittedBalance),
                    bat.exception_counts_by_kind.get(&K::BlockRollupMismatch)
                ),
                (Some(&3), None),
                "{lbl}"
            );
            for chunk in [1usize, 2, 64] {
                let mut by_m: BTreeMap<u32, Vec<&PolicyMonthContractValueObservation>> =
                    BTreeMap::new();
                for o in obs {
                    by_m.entry(o.month).or_default().push(o);
                }
                let tm: BTreeMap<u32, &ReportedBlockValueTotals> =
                    rep_t.iter().map(|t| (t.month, t)).collect();
                let (mut cur, mut acc) = (
                    BTreeMap::<String, ContractValueCursor>::new(),
                    ContractValueInlineAccumulator::new(),
                );
                for (m, rows) in by_m {
                    let mut merged = ContractValueChunkPartial::new(0, "mixed", m);
                    for ch in rows.chunks(chunk) {
                        let mut part = ContractValueChunkPartial::new(0, "mixed", m);
                        for &o in ch {
                            part.push_observation(
                                o,
                                cur.entry(o.policy_id.clone()).or_default(),
                                rule,
                            )
                            .unwrap();
                        }
                        merged.merge(part);
                    }
                    acc.absorb_block_month(
                        0,
                        "mixed",
                        m,
                        Some(merged),
                        tm.get(&m).copied(),
                        &policy,
                    )
                    .unwrap();
                }
                let inl = acc.finish(&policy).unwrap();
                assert_eq!(
                    (&inl.exceptions, &inl.exception_counts_by_kind),
                    (&bat.exceptions, &bat.exception_counts_by_kind),
                    "{lbl} chunk={chunk}"
                );
            }
        }
    }
}
