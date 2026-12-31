use std::collections::BTreeMap;

use actuarial_math::common::reinsurance_reconciliation::{
    GrossCededNetLine as Line, PolicyMonthReinsuranceObservation as Obs,
    ReinsuranceCoveredObservation as Ros, ReinsuranceException as Exc,
    ReinsuranceExceptionKind as K, ReinsuranceExpectedEvidence, ReinsuranceFlowKind as F,
    ReinsuranceVerificationReport as Rep, ReportedBlockReinsuranceTotals as Blk,
    ReportedReinsuranceLedgerTotals as Ldg, reconcile_reinsurance,
    reconcile_reinsurance_with_roster,
};
use actuarial_math::reinsurance::CededMonthFlows;

use crate::{CaseSpec, cases, cnt, pin_digest, policy, shuffle_det};

pub fn cases() -> Vec<CaseSpec> {
    cases!("reinsurance": clean, shuffled_ids, duplicate_evidence,
        missing_evidence, omitted_line, missing_observation, multi_failure_ordering, overflow_256)
}

macro_rules! ex {
    ($($s:expr, $b:expr, $t:expr, $p:expr, $c:expr => $fk:expr, $k:expr, $e:expr, $a:expr, $r:expr);* $(;)?) => {
        vec![$(Exc {
            scenario_id: $s, block_id: $b.into(), month: 1, treaty_id: $t.into(),
            policy_id: $p.into(), coverage_id: $c.into(), flow_kind: $fk, kind: $k,
            expected: Some($e), actual: Some($a), abs_diff: Some(f64::abs($a - $e)), reason: $r.into(),
        }),*]
    };
}

fn line(gross: f64, ceded: f64, net: f64) -> Line {
    Line {
        flow_kind: F::Premium,
        coverage_id: "base".into(),
        gross,
        ceded,
        net,
        expected_share: Some(0.5),
        ..Default::default()
    }
}

fn obs(s: usize, b: &str, p: &str, lines: Vec<Line>) -> Obs {
    Obs {
        scenario_id: s,
        block_id: b.into(),
        month: 1,
        policy_id: p.into(),
        product_id: "term".into(),
        treaty_id: "T0".into(),
        treaty_kind: "coinsurance".into(),
        treaty_order: 1,
        expected_applicable: true,
        active_on_date: true,
        bom_inforce: 1.0,
        lines,
        ..Default::default()
    }
}

fn blk(s: usize, b: &str, prem: f64) -> Blk {
    Blk {
        scenario_id: s,
        block_id: b.into(),
        month: 1,
        treaty_id: "T0".into(),
        treaty_kind: "coinsurance".into(),
        flows: CededMonthFlows {
            ceded_premium: prem,
            ..Default::default()
        },
        net_ceded_cash_flow: -prem,
        ..Default::default()
    }
}

fn ldg(s: usize, b: &str, prem: f64) -> Ldg {
    Ldg {
        scenario_id: s,
        block_id: b.into(),
        month: 1,
        coinsurance_ceded_premium_posted: prem,
        ..Default::default()
    }
}

fn fixture() -> (Vec<Obs>, Vec<Blk>, Vec<Ldg>) {
    let (mut o, mut bt, mut lt) = (Vec::new(), Vec::new(), Vec::new());
    for s in [0, 1] {
        for (b, p) in [("B0", "P000"), ("B1", "P001")] {
            o.push(obs(s, b, p, vec![line(100.0, 50.0, 50.0)]));
            bt.push(blk(s, b, 50.0));
            lt.push(ldg(s, b, 50.0));
        }
    }
    (o, bt, lt)
}

fn chk(r: &Rep, p: (bool, bool, bool), t: usize, tr: bool, c: &[(K, usize)], exp: &[Exc]) {
    assert_eq!((r.rei01_passed, r.rei02_passed, r.rei03_passed), p);
    assert_eq!((r.total_exception_count, r.exceptions_truncated), (t, tr));
    let cm: BTreeMap<_, _> = c.iter().copied().collect();
    assert_eq!(r.exception_counts_by_kind, cm);
    assert_eq!(r.exceptions, exp);
    assert_eq!(r.first_differing_event.as_ref(), exp.first());
}

fn clean() -> String {
    let (o, bt, lt) = fixture();
    let r = reconcile_reinsurance(&o, &bt, &lt, &policy()).unwrap();
    assert!(r.all_passed());
    chk(&r, (true, true, true), 0, false, &[], &[]);
    let ceded: f64 = r
        .block_scopes
        .iter()
        .map(|s| s.ceded_cash_flow_abs_sum)
        .sum();
    let net: f64 = r
        .block_scopes
        .iter()
        .map(|s| s.net_ceded_cash_flow_sum)
        .sum();
    assert_eq!(
        (r.observations_checked, r.block_months_checked, ceded, net),
        (4, 4, 200.0, -200.0)
    );
    pin_digest(&r)
}

fn shuffled_ids() -> String {
    let (o, bt, lt) = fixture();
    let base = reconcile_reinsurance(&o, &bt, &lt, &policy()).unwrap();
    let (so, sb, sl) = (shuffle_det(&o), shuffle_det(&bt), shuffle_det(&lt));
    let got = reconcile_reinsurance(&so, &sb, &sl, &policy()).unwrap();
    assert_eq!(got, base);
    pin_digest(&got)
}

fn duplicate_evidence() -> String {
    let (mut o, bt, lt) = fixture();
    o[0].lines.push(line(100.0, 50.0, 50.0));
    let got = reconcile_reinsurance(&o, &bt, &lt, &policy()).unwrap();
    let exp = ex![
        0, "B0", "T0", "P000", "base" => F::Premium, K::DuplicateRecovery, 1.0, 2.0, K::DuplicateRecovery.reason();
        0, "B0", "T0", "__block__", "" => F::Premium, K::BlockRollupMismatch, 100.0, 50.0, "block rollup != policy-month sum: 50.000000 != 100.000000";
        0, "B0", "T0", "__block__", "" => F::TreatyAdjustment, K::BlockRollupMismatch, -100.0, -50.0, "block rollup != policy-month sum: -50.000000 != -100.000000";
    ];
    let counts = [(K::DuplicateRecovery, 1), (K::BlockRollupMismatch, 2)];
    chk(&got, (true, false, true), 3, false, &counts, &exp);
    let sc = &got.block_scopes[0];
    assert_eq!(
        (sc.ceded_cash_flow_abs_sum, sc.net_ceded_cash_flow_sum),
        (100.0, -50.0)
    );
    pin_digest(&got)
}

fn missing_evidence() -> String {
    let (mut o, bt, lt) = fixture();
    o[0].lines.clear();
    let got = reconcile_reinsurance(&o, &bt, &lt, &policy()).unwrap();
    let exp = ex![
        0, "B0", "T0", "P000", "" => F::Premium, K::SkippedTreaty, 1.0, 0.0, K::SkippedTreaty.reason();
        0, "B0", "T0", "__block__", "" => F::Premium, K::BlockRollupMismatch, 0.0, 50.0, "block rollup != policy-month sum: 50.000000 != 0.000000";
        0, "B0", "T0", "__block__", "" => F::TreatyAdjustment, K::BlockRollupMismatch, 0.0, -50.0, "block rollup != policy-month sum: -50.000000 != 0.000000";
    ];
    let counts = [(K::SkippedTreaty, 1), (K::BlockRollupMismatch, 2)];
    chk(&got, (true, false, true), 3, false, &counts, &exp);
    let sc = &got.block_scopes[0];
    assert_eq!(
        (sc.ceded_cash_flow_abs_sum, sc.net_ceded_cash_flow_sum),
        (0.0, -50.0)
    );
    pin_digest(&got)
}

fn omitted_line() -> String {
    use actuarial_math::common::reinsurance_reconciliation::ReinsuranceExpectedEvidence;
    let mut o = obs(0, "B0", "P000", vec![line(100.0, 50.0, 50.0)]);
    o.expected_evidence = Some(ReinsuranceExpectedEvidence {
        gross_premium: 100.0,
        gross_death_claims: 40.0,
        coinsurance_share: Some(0.5),
        ..Default::default()
    });
    let got = reconcile_reinsurance(
        &[o],
        &[blk(0, "B0", 50.0)],
        &[ldg(0, "B0", 50.0)],
        &policy(),
    )
    .unwrap();
    let exp = vec![Exc {
        scenario_id: 0,
        block_id: "B0".into(),
        month: 1,
        treaty_id: "T0".into(),
        policy_id: "P000".into(),
        coverage_id: "base".into(),
        flow_kind: F::DeathClaim,
        kind: K::MissingExpectedLine,
        expected: Some(20.0),
        actual: None,
        abs_diff: None,
        reason: K::MissingExpectedLine.reason().into(),
    }];
    chk(
        &got,
        (true, false, true),
        1,
        false,
        &[(K::MissingExpectedLine, 1)],
        &exp,
    );
    pin_digest(&got)
}

fn missing_observation() -> String {
    let mut o0 = obs(0, "B0", "P000", vec![line(100.0, 50.0, 50.0)]);
    o0.expected_evidence = Some(ReinsuranceExpectedEvidence {
        gross_premium: 100.0,
        coinsurance_share: Some(0.5),
        ..Default::default()
    });
    let roster = ["P000", "P001"].map(|p| Ros {
        scenario_id: 0,
        block_id: "B0".into(),
        month: 1,
        policy_id: p.into(),
        treaty_id: "T0".into(),
    });
    let got = reconcile_reinsurance_with_roster(
        &[o0],
        &roster,
        &[blk(0, "B0", 50.0)],
        &[ldg(0, "B0", 50.0)],
        &policy(),
    )
    .unwrap();
    let exp = vec![Exc {
        scenario_id: 0,
        block_id: "B0".into(),
        month: 1,
        treaty_id: "T0".into(),
        policy_id: "P001".into(),
        coverage_id: "".into(),
        flow_kind: F::Premium,
        kind: K::MissingExpectedObservation,
        expected: Some(1.0),
        actual: None,
        abs_diff: None,
        reason: K::MissingExpectedObservation.reason().into(),
    }];
    chk(
        &got,
        (true, false, true),
        1,
        false,
        &[(K::MissingExpectedObservation, 1)],
        &exp,
    );
    assert_eq!(
        (
            got.observations_checked,
            got.block_months_checked,
            got.block_scopes[0].exception_count,
            got.cohort_bias.sample_size
        ),
        (1, 1, 1, 1)
    );
    pin_digest(&got)
}

fn multi_failure_ordering() -> String {
    let (mut o, bt, mut lt) = fixture();
    o[0].lines[0] = line(100.0, 45.0, 55.0);
    lt[0].coinsurance_ceded_premium_posted = 49.0;
    o[3].lines[0] = line(100.0, 50.0, 40.0);
    let (so, sb, sl) = (shuffle_det(&o), shuffle_det(&bt), shuffle_det(&lt));
    let got = reconcile_reinsurance(&so, &sb, &sl, &policy()).unwrap();
    // treaty_id "*" (ASCII 42) sorts before "T0" (ASCII 84), putting ledger tie-out first.
    let exp = ex![
        0, "B0", "*", "__ledger__", "00519000_coinsurance" => F::Premium, K::LedgerTieOutMismatch, 50.0, 49.0, "ledger posting != block total: 49.000000 != 50.000000";
        0, "B0", "T0", "P000", "base" => F::Premium, K::ExpectedCededShareMismatch, 50.0, 45.0, K::ExpectedCededShareMismatch.reason();
        0, "B0", "T0", "__block__", "" => F::Premium, K::BlockRollupMismatch, 45.0, 50.0, "block rollup != policy-month sum: 50.000000 != 45.000000";
        0, "B0", "T0", "__block__", "" => F::TreatyAdjustment, K::BlockRollupMismatch, -45.0, -50.0, "block rollup != policy-month sum: -50.000000 != -45.000000";
        1, "B1", "T0", "P001", "base" => F::Premium, K::GrossCededNetMismatch, 50.0, 40.0, K::GrossCededNetMismatch.reason();
    ];
    let c = cnt![K::GrossCededNetMismatch => 1; K::ExpectedCededShareMismatch => 1; K::BlockRollupMismatch => 2; K::LedgerTieOutMismatch => 1];
    chk(&got, (false, false, true), 5, false, &c, &exp);
    pin_digest(&got)
}

fn overflow_256() -> String {
    let o: Vec<_> = (0..300)
        .rev()
        .map(|i| obs(0, "B0", &format!("P{i:03}"), vec![line(100.0, 50.0, 40.0)]))
        .collect();
    let got = reconcile_reinsurance(
        &o,
        &[blk(0, "B0", 15000.0)],
        &[ldg(0, "B0", 14999.0)],
        &policy(),
    )
    .unwrap();
    // LedgerTieOutMismatch (treaty_id="*") sorts at index 0; P000..=P254 fill indices 1..=255.
    let mut exp = ex![
        0, "B0", "*", "__ledger__", "00519000_coinsurance" => F::Premium, K::LedgerTieOutMismatch, 15000.0, 14999.0, "ledger posting != block total: 14999.000000 != 15000.000000";
    ];
    exp.extend((0..255).flat_map(|i| {
        let p = format!("P{i:03}");
        ex![0, "B0", "T0", p.as_str(), "base" => F::Premium, K::GrossCededNetMismatch, 50.0, 40.0, K::GrossCededNetMismatch.reason()]
    }));
    let c = cnt![K::GrossCededNetMismatch => 300; K::LedgerTieOutMismatch => 1];
    chk(&got, (false, false, true), 301, true, &c, &exp);
    pin_digest(&got)
}
