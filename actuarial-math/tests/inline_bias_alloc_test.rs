//! Direct allocation test verifying steady-state `PopulationChunkPartial::push_observation`
//! and `ContractValueChunkPartial::push_observation` perform zero heap allocations per policy
//! on clean inline runs — including worst-case reverse policy ID order (`#809`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use actuarial_math::common::{
    ACCOUNT_VALUE_METRIC_ID, AccountRollForwardObservation, BalanceKind, ContractValueChunkPartial,
    ContractValueCursor, ContractValueExpectedPresence, ContractValueProductFamily,
    DecrementTiming, ExpectedGuaranteePresence, GuaranteeBaseKind, GuaranteeBaseObservation,
    INFORCE_EXPOSURE_METRIC_ID, NumericalPolicy, PolicyLoanObservation,
    PolicyMonthContractValueObservation, PopulationChunkPartial, PopulationRecordView,
    PostExitCashFlowKind,
};

struct ThreadCountingAlloc;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: ThreadCountingAlloc = ThreadCountingAlloc;

// SAFETY: Delegates all allocations directly to `std::alloc::System`.
unsafe impl GlobalAlloc for ThreadCountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.get() {
            ALLOCS.set(ALLOCS.get() + 1);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING.get() {
            ALLOCS.set(ALLOCS.get() + 1);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[test]
fn inline_population_and_contract_value_push_zero_alloc_even_in_reverse_order() {
    let policy = NumericalPolicy::default_policy();
    let inforce_rule = policy
        .metric(INFORCE_EXPOSURE_METRIC_ID)
        .unwrap()
        .deterministic
        .as_ref()
        .unwrap();
    let av_rule = policy
        .metric(ACCOUNT_VALUE_METRIC_ID)
        .unwrap()
        .deterministic
        .as_ref()
        .unwrap();

    // Pre-build reverse-ordered fixed-width policy IDs so every policy strictly beats the
    // running canonical minimum on 0.0 ties (worst case for buffer reuse).
    let ids: Vec<String> = (0..=256).rev().map(|i| format!("P{i:04}")).collect();

    // 1. PopulationChunkPartial::push_observation
    let mut pop_partial = PopulationChunkPartial::new();
    fn mk_pop(pid: &str) -> PopulationRecordView<'_> {
        PopulationRecordView {
            scenario_id: 0,
            block_id: "BLK_0",
            month: 1,
            policy_id: pid,
            product_family: "UL",
            timing: DecrementTiming::DeathBeforeLapse,
            is_anniversary: false,
            is_issue_month: false,
            bom_inforce: 1.0,
            entries: 0.0,
            reinstatements: 0.0,
            mortality_rate: 0.0,
            lapse_rate: 0.0,
            explicit_deaths: None,
            explicit_lapses: None,
            maturities: 0.0,
            other_exits: 0.0,
            other_exit_kind: None,
            adjustment: 0.0,
            adjustment_kind: None,
            observed_eom_inforce: 1.0,
            bom_active_contracts: 1,
            entry_contracts: 0,
            reinstatement_contracts: 0,
            terminated_contracts: 0,
            eom_active_contracts: 1,
            has_exit_settlement_flow: false,
            post_exit_cash_flow_kind: PostExitCashFlowKind::None,
            post_exit_active_flow_amount: 0.0,
        }
    }

    // Warm up once so the single PopWorstRecord string buffers are allocated.
    pop_partial
        .push_observation(mk_pop(&ids[0]), None, inforce_rule)
        .unwrap();

    ALLOCS.set(0);
    COUNTING.set(true);
    for pid in &ids[1..] {
        pop_partial
            .push_observation(mk_pop(pid), None, inforce_rule)
            .unwrap();
    }
    COUNTING.set(false);
    assert_eq!(
        ALLOCS.get(),
        0,
        "expected zero heap allocations across 256 reverse-ordered clean PopulationChunkPartial::push_observation calls"
    );

    // 2. ContractValueChunkPartial::push_observation
    let mut cv_partial = ContractValueChunkPartial::new(0, "BLK_0", 1);
    let mut obs = PolicyMonthContractValueObservation {
        scenario_id: 0,
        block_id: "BLK_0".into(),
        month: 1,
        policy_id: String::with_capacity(16),
        product_family: ContractValueProductFamily::UniversalLife,
        eom_inforce: 1.0,
        is_exited: false,
        accounts: vec![AccountRollForwardObservation {
            balance_id: "account_value".into(),
            balance_kind: BalanceKind::AccountValue,
            opening: 100.0,
            allocated_premium: 20.0,
            net_transfers: 0.0,
            interest_or_return: 5.0,
            charges: 5.0,
            withdrawals: 0.0,
            claims_released: 0.0,
            surrender_released: 0.0,
            maturity_released: 0.0,
            noncash_adjustment: 0.0,
            closing: 120.0,
            inforce_weight: 1.0,
            inforce_weighted_closing: 120.0,
            unit_basis: true,
            events: Vec::new(),
        }],
        loan: None,
        guarantees: Vec::new(),
        lapse_prevention: None,
        transfers: Vec::new(),
        expected_presence: None,
    };
    let mut cursors: Vec<ContractValueCursor> = (0..ids.len())
        .map(|_| ContractValueCursor::default())
        .collect();

    // Warm up cursors and CvWorstRecord once (cursor allocates its Box<str> key on first month;
    // here we test steady-state month 2 with warmed cursors and reversed policy IDs).
    obs.policy_id.clear();
    obs.policy_id.push_str(&ids[0]);
    cv_partial
        .push_observation(&obs, &mut cursors[0], av_rule)
        .unwrap();
    for (idx, pid) in ids[1..].iter().enumerate() {
        obs.policy_id.clear();
        obs.policy_id.push_str(pid);
        cv_partial
            .push_observation(&obs, &mut cursors[idx + 1], av_rule)
            .unwrap();
    }

    // Month 2 steady state (cursors already hold "account_value" key; reverse ID order).
    let mut cv_partial_m2 = ContractValueChunkPartial::new(0, "BLK_0", 2);
    obs.month = 2;
    obs.accounts[0].opening = 120.0;
    obs.accounts[0].allocated_premium = 0.0;
    obs.accounts[0].interest_or_return = 0.0;
    obs.accounts[0].charges = 0.0;
    obs.accounts[0].closing = 120.0;
    obs.accounts[0].inforce_weighted_closing = 120.0;

    // Warm up m2 CvWorstRecord once on first policy.
    obs.policy_id.clear();
    obs.policy_id.push_str(&ids[0]);
    cv_partial_m2
        .push_observation(&obs, &mut cursors[0], av_rule)
        .unwrap();

    ALLOCS.set(0);
    COUNTING.set(true);
    for (idx, pid) in ids[1..].iter().enumerate() {
        obs.policy_id.clear();
        obs.policy_id.push_str(pid);
        cv_partial_m2
            .push_observation(&obs, &mut cursors[idx + 1], av_rule)
            .unwrap();
    }
    COUNTING.set(false);
    assert_eq!(
        ALLOCS.get(),
        0,
        "expected zero heap allocations across 256 reverse-ordered steady-state ContractValueChunkPartial::push_observation calls"
    );

    // 3. ContractValueChunkPartial::push_observation with 17 distinct, reverse-ordered accounts
    // (above the 16-item stack sort threshold in `try_for_each_canonical`).
    let mut obs17 = obs.clone();
    obs17.month = 1;
    obs17.accounts = (0..17)
        .rev()
        .map(|i| AccountRollForwardObservation {
            balance_id: format!("acct_{i:02}"),
            balance_kind: BalanceKind::AccountValue,
            opening: 100.0,
            allocated_premium: 0.0,
            net_transfers: 0.0,
            interest_or_return: 0.0,
            charges: 0.0,
            withdrawals: 0.0,
            claims_released: 0.0,
            surrender_released: 0.0,
            maturity_released: 0.0,
            noncash_adjustment: 0.0,
            closing: 100.0,
            inforce_weight: 1.0,
            inforce_weighted_closing: 100.0,
            unit_basis: true,
            events: Vec::new(),
        })
        .collect();
    let mut cursors17: Vec<ContractValueCursor> = (0..ids.len())
        .map(|_| ContractValueCursor::default())
        .collect();
    let mut cv17_m1 = ContractValueChunkPartial::new(0, "BLK_0", 1);
    for (idx, pid) in ids.iter().enumerate() {
        obs17.policy_id.clear();
        obs17.policy_id.push_str(pid);
        cv17_m1
            .push_observation(&obs17, &mut cursors17[idx], av_rule)
            .unwrap();
    }

    let mut cv17_m2 = ContractValueChunkPartial::new(0, "BLK_0", 2);
    obs17.month = 2;
    obs17.policy_id.clear();
    obs17.policy_id.push_str(&ids[0]);
    cv17_m2
        .push_observation(&obs17, &mut cursors17[0], av_rule)
        .unwrap();

    ALLOCS.set(0);
    COUNTING.set(true);
    for (idx, pid) in ids[1..].iter().enumerate() {
        obs17.policy_id.clear();
        obs17.policy_id.push_str(pid);
        cv17_m2
            .push_observation(&obs17, &mut cursors17[idx + 1], av_rule)
            .unwrap();
    }
    COUNTING.set(false);
    assert_eq!(
        ALLOCS.get(),
        0,
        "expected zero heap allocations across 256 reverse-ordered steady-state 17-account ContractValueChunkPartial::push_observation calls"
    );

    // 4. Descending variable-length IDs (<= 64 bytes) across all three paths (PR #814 Round 4 [F1]).
    let var_ids: Vec<String> = (0..=256)
        .rev()
        .map(|i| format!("P{i:04}{}", "x".repeat((256 - i) % 32)))
        .collect();
    let mut pop_var = PopulationChunkPartial::new();
    pop_var
        .push_observation(mk_pop(&var_ids[0]), None, inforce_rule)
        .unwrap();
    ALLOCS.set(0);
    COUNTING.set(true);
    for pid in &var_ids[1..] {
        pop_var
            .push_observation(mk_pop(pid), None, inforce_rule)
            .unwrap();
    }
    COUNTING.set(false);
    assert_eq!(
        ALLOCS.get(),
        0,
        "expected zero heap allocations for variable-length descending IDs in PopulationChunkPartial"
    );

    obs.month = 1;
    let mut cursors_var: Vec<ContractValueCursor> = (0..var_ids.len())
        .map(|_| ContractValueCursor::default())
        .collect();
    let mut cv_var_m1 = ContractValueChunkPartial::new(0, "BLK_0", 1);
    for (idx, pid) in var_ids.iter().enumerate() {
        obs.policy_id.clear();
        obs.policy_id.push_str(pid);
        cv_var_m1
            .push_observation(&obs, &mut cursors_var[idx], av_rule)
            .unwrap();
    }
    let mut cv_var_m2 = ContractValueChunkPartial::new(0, "BLK_0", 2);
    obs.month = 2;
    obs.policy_id.clear();
    obs.policy_id.push_str(&var_ids[0]);
    cv_var_m2
        .push_observation(&obs, &mut cursors_var[0], av_rule)
        .unwrap();
    ALLOCS.set(0);
    COUNTING.set(true);
    for (idx, pid) in var_ids[1..].iter().enumerate() {
        obs.policy_id.clear();
        obs.policy_id.push_str(pid);
        cv_var_m2
            .push_observation(&obs, &mut cursors_var[idx + 1], av_rule)
            .unwrap();
    }
    COUNTING.set(false);
    assert_eq!(
        ALLOCS.get(),
        0,
        "expected zero heap allocations for variable-length descending IDs in 1-account ContractValueChunkPartial"
    );

    obs17.month = 1;
    let mut cursors17_var: Vec<ContractValueCursor> = (0..var_ids.len())
        .map(|_| ContractValueCursor::default())
        .collect();
    let mut cv17_var_m1 = ContractValueChunkPartial::new(0, "BLK_0", 1);
    for (idx, pid) in var_ids.iter().enumerate() {
        obs17.policy_id.clear();
        obs17.policy_id.push_str(pid);
        cv17_var_m1
            .push_observation(&obs17, &mut cursors17_var[idx], av_rule)
            .unwrap();
    }
    let mut cv17_var_m2 = ContractValueChunkPartial::new(0, "BLK_0", 2);
    obs17.month = 2;
    obs17.policy_id.clear();
    obs17.policy_id.push_str(&var_ids[0]);
    cv17_var_m2
        .push_observation(&obs17, &mut cursors17_var[0], av_rule)
        .unwrap();
    ALLOCS.set(0);
    COUNTING.set(true);
    for (idx, pid) in var_ids[1..].iter().enumerate() {
        obs17.policy_id.clear();
        obs17.policy_id.push_str(pid);
        cv17_var_m2
            .push_observation(&obs17, &mut cursors17_var[idx + 1], av_rule)
            .unwrap();
    }
    COUNTING.set(false);
    assert_eq!(
        ALLOCS.get(),
        0,
        "expected zero heap allocations for variable-length descending IDs in 17-account ContractValueChunkPartial"
    );

    // 5. Evidence-bearing steady-state `expected_presence: Some(...)` with account,
    // side fund, policy loan, and guarantee (#827).
    let mut obs_ev = obs.clone();
    obs_ev.month = 1;
    obs_ev.product_family = ContractValueProductFamily::Iswl;
    let base_a = AccountRollForwardObservation {
        balance_id: "account_value".into(),
        balance_kind: BalanceKind::AccountValue,
        opening: 100.0,
        closing: 100.0,
        inforce_weight: 1.0,
        inforce_weighted_closing: 100.0,
        unit_basis: true,
        ..Default::default()
    };
    let sf_a = AccountRollForwardObservation {
        balance_id: "side_fund".into(),
        balance_kind: BalanceKind::SideFund,
        opening: 50.0,
        closing: 50.0,
        inforce_weighted_closing: 50.0,
        ..base_a.clone()
    };
    obs_ev.accounts = vec![base_a, sf_a];
    obs_ev.loan = Some(PolicyLoanObservation {
        opening_principal: 20.0,
        closing_balance: 20.0,
        ..Default::default()
    });
    obs_ev.guarantees = vec![GuaranteeBaseObservation {
        kind: GuaranteeBaseKind::GuaranteedCashValue,
        base_id: "iswl_gcv".into(),
        opening: 80.0,
        rollup_or_credit: 0.0,
        reset_adjustment: 0.0,
        withdrawal_adjustment: 0.0,
        fee_or_amortization: 0.0,
        floor_cap_adjustment: 0.0,
        closing: 80.0,
        is_noncash: true,
        floor_applied: true,
        cap_applied: false,
    }];
    obs_ev.expected_presence = Some(ContractValueExpectedPresence {
        account_balance_id: Some("account_value".into()),
        account_value: Some(100.0),
        side_fund: Some(50.0),
        policy_loan: Some(20.0),
        guarantees: vec![ExpectedGuaranteePresence {
            kind: GuaranteeBaseKind::GuaranteedCashValue,
            base_id: "iswl_gcv".into(),
            value: 80.0,
        }],
    });
    let mut cursors_ev: Vec<ContractValueCursor> = (0..ids.len())
        .map(|_| ContractValueCursor::default())
        .collect();
    let mut cv_ev_m1 = ContractValueChunkPartial::new(0, "BLK_0", 1);
    for (idx, pid) in ids.iter().enumerate() {
        obs_ev.policy_id.clear();
        obs_ev.policy_id.push_str(pid);
        cv_ev_m1
            .push_observation(&obs_ev, &mut cursors_ev[idx], av_rule)
            .unwrap();
    }
    let mut cv_ev_m2 = ContractValueChunkPartial::new(0, "BLK_0", 2);
    obs_ev.month = 2;
    obs_ev.policy_id.clear();
    obs_ev.policy_id.push_str(&ids[0]);
    cv_ev_m2
        .push_observation(&obs_ev, &mut cursors_ev[0], av_rule)
        .unwrap();
    ALLOCS.set(0);
    COUNTING.set(true);
    for (idx, pid) in ids[1..].iter().enumerate() {
        obs_ev.policy_id.clear();
        obs_ev.policy_id.push_str(pid);
        cv_ev_m2
            .push_observation(&obs_ev, &mut cursors_ev[idx + 1], av_rule)
            .unwrap();
    }
    COUNTING.set(false);
    assert_eq!(
        ALLOCS.get(),
        0,
        "expected zero heap allocations for steady-state expected_presence: Some(...) ContractValueChunkPartial::push_observation"
    );
}
