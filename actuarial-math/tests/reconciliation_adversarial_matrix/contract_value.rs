use std::collections::BTreeMap;

use actuarial_math::common::contract_value::{
    AccountRollForwardObservation as Acct, BalanceKind, ContractValueException as Exc,
    ContractValueExceptionKind as K, ContractValueVerificationReport as Rep,
    InterFundTransferObservation, PolicyMonthContractValueObservation as Obs,
    ReportedBlockValueTotals as Tot, TransferLeg, reconcile_contract_values,
};

use crate::{CaseSpec, cases, cnt, pin_digest, policy, shuffle_det};

pub fn cases() -> Vec<CaseSpec> {
    cases!("contract_value": clean, shuffled_ids, duplicate_evidence,
        missing_evidence, interior_month_gap, omitted_balance, never_observed_balance,
        multi_failure_ordering, overflow_256)
}

macro_rules! ex {
    ($($s:expr, $b:expr, $m:expr, $p:expr, $bal:expr => $k:expr, $e:expr, $a:expr, $r:expr);* $(;)?) => {
        vec![$(Exc {
            scenario_id: $s, block_id: $b.into(), month: $m, policy_id: $p.into(),
            balance_id: $bal.into(), event_seq: None, kind: $k, expected: Some($e),
            actual: Some($a), abs_diff: Some(f64::abs($a - $e)), reason: $r.into(),
        }),*]
    };
}

#[allow(clippy::too_many_arguments)]
fn obs(s: usize, b: &str, m: u32, p: &str, open: f64, pr: f64, ir: f64, cg: f64, cl: f64) -> Obs {
    let a = Acct {
        balance_id: "av".into(),
        balance_kind: BalanceKind::AccountValue,
        opening: open,
        allocated_premium: pr,
        interest_or_return: ir,
        charges: cg,
        closing: cl,
        inforce_weight: 1.0,
        inforce_weighted_closing: cl,
        ..Default::default()
    };
    serde_json::from_value(serde_json::json!({
        "scenario_id": s, "block_id": b, "month": m, "policy_id": p,
        "product_family": "universal_life", "is_exited": false,
        "eom_inforce": 1.0, "accounts": [a]
    }))
    .unwrap()
}

fn tot(s: usize, b: &str, m: u32, av: f64) -> Tot {
    Tot {
        scenario_id: s,
        block_id: b.into(),
        month: m,
        reported_account_value: av,
        ..Default::default()
    }
}

fn fixture() -> (Vec<Obs>, Vec<Tot>) {
    let (mut o, mut t) = (Vec::new(), Vec::new());
    for s in [0, 1] {
        for (b, p) in [("B0", "P000"), ("B1", "P001")] {
            o.push(obs(s, b, 1, p, 100.0, 25.0, 0.0, 5.0, 120.0));
            o.push(obs(s, b, 2, p, 120.0, 0.0, 10.0, 5.0, 125.0));
            t.push(tot(s, b, 1, 120.0));
            t.push(tot(s, b, 2, 125.0));
        }
    }
    (o, t)
}

fn chk(r: &Rep, p: (bool, bool, bool), tot: usize, tr: bool, c: &[(K, usize)], exp: &[Exc]) {
    assert_eq!((r.av01_passed, r.av02_passed, r.av03_passed), p);
    assert_eq!((r.total_exception_count, r.exceptions_truncated), (tot, tr));
    let cm: BTreeMap<_, _> = c.iter().copied().collect();
    assert_eq!(r.exception_counts_by_kind, cm);
    assert_eq!(
        r.exception_counts_by_kind.values().sum::<usize>(),
        r.total_exception_count
    );
    assert_eq!(r.exceptions, exp);
    assert_eq!(r.first_differing_event.as_ref(), r.exceptions.first());
}

fn clean() -> String {
    let (o, t) = fixture();
    let r = reconcile_contract_values(&o, &t, &policy()).unwrap();
    assert!(r.all_passed());
    chk(&r, (true, true, true), 0, false, &[], &[]);
    let av: f64 = r
        .block_scopes
        .iter()
        .map(|s| s.closing_account_value_sum)
        .sum();
    assert_eq!(
        (r.applicable_policies_checked, r.policy_month_count, av),
        (4, 8, 980.0)
    );
    pin_digest(&r)
}

fn shuffled_ids() -> String {
    let (o, t) = fixture();
    let base = reconcile_contract_values(&o, &t, &policy()).unwrap();
    let got = reconcile_contract_values(&shuffle_det(&o), &shuffle_det(&t), &policy()).unwrap();
    assert_eq!(got, base);
    pin_digest(&got)
}

fn duplicate_evidence() -> String {
    let (mut o, t) = fixture();
    o.push(obs(0, "B0", 1, "P000", 100.0, 25.0, 0.0, 5.0, 120.0));
    let got = reconcile_contract_values(&o, &t, &policy()).unwrap();
    let exp = ex![
        0, "B0", 1, "P000", "__policy_month__" => K::DuplicatePolicyMonth, 1.0, 2.0, "duplicate policy-month observation on P000 at m1";
        0, "B0", 1, "__block__", "__block_account_value__" => K::BlockRollupMismatch, 240.0, 120.0, "block total 120.000000 != 240.000000";
    ];
    let counts = [(K::BlockRollupMismatch, 1), (K::DuplicatePolicyMonth, 1)];
    chk(&got, (true, true, false), 2, false, &counts, &exp);
    let av = got.block_scopes[0].closing_account_value_sum;
    assert_eq!((got.policy_month_count, av), (9, 365.0));
    pin_digest(&got)
}

fn interior_month_gap() -> String {
    let o = vec![
        obs(0, "B0", 1, "P000", 100.0, 0.0, 0.0, 0.0, 100.0),
        obs(0, "B0", 3, "P000", 100.0, 0.0, 0.0, 0.0, 100.0),
    ];
    let t = vec![tot(0, "B0", 1, 100.0), tot(0, "B0", 3, 100.0)];
    let got = reconcile_contract_values(&o, &t, &policy()).unwrap();
    let exp = ex![
        0, "B0", 3, "P000", "__policy_month__" => K::MissingInteriorMonth, 2.0, 3.0, "missing interior month(s) on P000 (m1 -> m3, expected m2)";
    ];
    chk(
        &got,
        (true, true, false),
        1,
        false,
        &[(K::MissingInteriorMonth, 1)],
        &exp,
    );
    pin_digest(&got)
}

fn omitted_balance() -> String {
    use actuarial_math::common::contract_value::{GuaranteeBaseKind, GuaranteeBaseObservation};
    let mut o = vec![
        obs(0, "B0", 1, "P000", 100.0, 0.0, 0.0, 0.0, 100.0),
        obs(0, "B0", 2, "P000", 100.0, 0.0, 0.0, 0.0, 100.0),
    ];
    o[0].guarantees.push(GuaranteeBaseObservation {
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
    });
    let t = vec![tot(0, "B0", 1, 100.0), tot(0, "B0", 2, 100.0)];
    let got = reconcile_contract_values(&o, &t, &policy()).unwrap();
    let exp = vec![Exc {
        scenario_id: 0,
        block_id: "B0".into(),
        month: 2,
        policy_id: "P000".into(),
        balance_id: "guarantee:gmdb:gmdb".into(),
        event_seq: None,
        kind: K::OmittedBalance,
        expected: Some(500.0),
        actual: None,
        abs_diff: None,
        reason: "omitted non-zero balance `guarantee:gmdb:gmdb` (prior m1 closing 500.000000)"
            .into(),
    }];
    chk(
        &got,
        (true, true, false),
        1,
        false,
        &[(K::OmittedBalance, 1)],
        &exp,
    );
    pin_digest(&got)
}

fn never_observed_balance() -> String {
    use actuarial_math::common::contract_value::{
        ContractValueExpectedPresence, ExpectedGuaranteePresence, GuaranteeBaseKind,
    };
    let ep = ContractValueExpectedPresence {
        guarantees: vec![ExpectedGuaranteePresence {
            kind: GuaranteeBaseKind::Gmdb,
            base_id: "gmdb".into(),
            value: 500.0,
        }],
        ..Default::default()
    };
    let mut o = vec![
        obs(0, "B0", 1, "P000", 100.0, 0.0, 0.0, 0.0, 100.0),
        obs(0, "B0", 2, "P000", 100.0, 0.0, 0.0, 0.0, 100.0),
    ];
    for row in &mut o {
        row.expected_presence = Some(ep.clone());
    }
    let t = vec![tot(0, "B0", 1, 100.0), tot(0, "B0", 2, 100.0)];
    let got = reconcile_contract_values(&o, &t, &policy()).unwrap();
    let exp = vec![
        Exc {
            scenario_id: 0,
            block_id: "B0".into(),
            month: 1,
            policy_id: "P000".into(),
            balance_id: "guarantee:gmdb:gmdb".into(),
            event_seq: None,
            kind: K::OmittedBalance,
            expected: Some(500.0),
            actual: None,
            abs_diff: None,
            reason: "omitted expected balance `guarantee:gmdb:gmdb` (expected 500.000000)".into(),
        },
        Exc {
            scenario_id: 0,
            block_id: "B0".into(),
            month: 2,
            policy_id: "P000".into(),
            balance_id: "guarantee:gmdb:gmdb".into(),
            event_seq: None,
            kind: K::OmittedBalance,
            expected: Some(500.0),
            actual: None,
            abs_diff: None,
            reason: "omitted expected balance `guarantee:gmdb:gmdb` (expected 500.000000)".into(),
        },
    ];
    chk(
        &got,
        (true, true, false),
        2,
        false,
        &[(K::OmittedBalance, 2)],
        &exp,
    );
    pin_digest(&got)
}

fn missing_evidence() -> String {
    let (mut o, t) = fixture();
    o.retain(|x| !(x.scenario_id == 0 && x.block_id == "B0" && x.month == 1));
    let got = reconcile_contract_values(&o, &t, &policy()).unwrap();
    let exp = ex![
        0, "B0", 1, "__block__", "__block_account_value__" => K::BlockRollupMismatch, 0.0, 120.0, "block total 120.000000 != 0.000000";
    ];
    let counts = [(K::BlockRollupMismatch, 1)];
    chk(&got, (true, true, false), 1, false, &counts, &exp);
    let av = got.block_scopes[0].closing_account_value_sum;
    assert_eq!((got.policy_month_count, av), (7, 125.0));
    pin_digest(&got)
}

fn multi_failure_ordering() -> String {
    let (mut o, t) = fixture();
    let leg = TransferLeg {
        account_id: "av".into(),
        signed_amount: 10.0,
    };
    o[0].transfers.push(InterFundTransferObservation {
        transfer_id: "TR1".into(),
        legs: vec![leg],
        fee_deducted: 0.0,
    });
    o[3].accounts[0].inforce_weighted_closing = 124.0;
    (
        o[6].accounts[0].closing,
        o[6].accounts[0].inforce_weighted_closing,
    ) = (115.0, 115.0);
    let got = reconcile_contract_values(&shuffle_det(&o), &shuffle_det(&t), &policy()).unwrap();
    let bb = "__block_account_value__";
    let exp = ex![
        0, "B0", 1, "P000", "transfer:TR1" => K::TransferImbalance, 0.0, 10.0, "transfer net 10.000000 != 0";
        0, "B1", 2, "P001", "av" => K::UnitWeightedInconsistency, 125.0, 124.0, "unit vs weighted closing mismatch";
        0, "B1", 2, "__block__", bb => K::BlockRollupMismatch, 124.0, 125.0, "block total 125.000000 != 124.000000";
        1, "B1", 1, "P001", "av" => K::RollForwardMismatch, 120.0, 115.0, "closing 115.000000 != expected 120.000000";
        1, "B1", 1, "__block__", bb => K::BlockRollupMismatch, 115.0, 120.0, "block total 120.000000 != 115.000000";
        1, "B1", 2, "P001", "av" => K::ContinuityGap, 115.0, 120.0, "opening 120.000000 != prior 115.000000 on `av`";
    ];
    let c = cnt![K::RollForwardMismatch => 1; K::UnitWeightedInconsistency => 1; K::TransferImbalance => 1; K::ContinuityGap => 1; K::BlockRollupMismatch => 2];
    chk(&got, (false, false, false), 6, false, &c, &exp);
    pin_digest(&got)
}

fn overflow_256() -> String {
    let o: Vec<_> = (0..300)
        .rev()
        .map(|i| {
            obs(
                0,
                "B0",
                1,
                &format!("P{i:03}"),
                100.0,
                25.0,
                0.0,
                5.0,
                115.0,
            )
        })
        .collect();
    let got = reconcile_contract_values(&o, &[tot(0, "B0", 1, 36000.0)], &policy()).unwrap();
    // "P000".."P299" < "__block__" in ASCII, so post-sort cap retains P000..=P255.
    let exp: Vec<_> = (0..256)
        .flat_map(|i| {
            let p = format!("P{i:03}");
            ex![0, "B0", 1, p.as_str(), "av" => K::RollForwardMismatch, 120.0, 115.0, "closing 115.000000 != expected 120.000000"]
        })
        .collect();
    let counts = [(K::RollForwardMismatch, 300), (K::BlockRollupMismatch, 1)];
    chk(&got, (false, true, false), 301, true, &counts, &exp);
    assert_eq!(got.block_scopes[0].closing_account_value_sum, 34500.0);
    pin_digest(&got)
}
