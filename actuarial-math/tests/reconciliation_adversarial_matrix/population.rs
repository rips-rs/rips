use std::collections::BTreeMap;

use actuarial_math::common::population::{
    PolicyMonthPopulationObservation as Obs, PopulationException as Exc,
    PopulationExceptionKind as K, PopulationVerificationReport as Rep,
    ReportedBlockMonthTotals as Tot, reconcile_population,
};

use crate::{CaseSpec, cases, cnt, pin_digest, policy, shuffle_det};

pub fn cases() -> Vec<CaseSpec> {
    cases!("population": clean, shuffled_ids, duplicate_evidence,
        missing_evidence, interior_month_gap, multi_failure_ordering, overflow_256)
}

macro_rules! ex {
    ($($ctl:expr, $k:expr, $s:expr, $b:expr, $m:expr, $p:expr => $e:expr, $o:expr, $r:expr, $d:expr);* $(;)?) => {
        vec![$(Exc {
            control_id: $ctl.into(), kind: $k, scenario_id: $s, block_id: $b.into(), month: $m,
            policy_id: $p.map(str::to_string), expected: Some($e), observed: Some($o),
            abs_residual: $r, detail: $d.into(),
        }),*]
    };
}

use serde_json::{from_value, json};

#[allow(clippy::too_many_arguments)]
fn obs(s: usize, b: &str, m: u32, p: &str, bom: f64, d: f64, l: f64, eom: f64) -> Obs {
    from_value(json!({
        "scenario_id": s, "block_id": b, "month": m, "policy_id": p,
        "product_family": "term", "timing": "explicit_counts",
        "is_anniversary": false, "is_issue_month": m == 1,
        "bom_inforce": bom, "entries": 0.0, "reinstatements": 0.0,
        "mortality_rate": 0.0, "lapse_rate": 0.0,
        "explicit_deaths": d, "explicit_lapses": l,
        "maturities": 0.0, "other_exits": 0.0, "adjustment": 0.0,
        "observed_eom_inforce": eom, "bom_active_contracts": 1,
        "entry_contracts": 0, "reinstatement_contracts": 0,
        "terminated_contracts": 0, "eom_active_contracts": 1,
        "has_exit_settlement_flow": false, "post_exit_cash_flow_kind": "none",
        "post_exit_active_flow_amount": 0.0
    }))
    .unwrap()
}

fn rep(s: usize, b: &str, m: u32, n: usize, eom: f64) -> Tot {
    Tot {
        scenario_id: s,
        block_id: b.into(),
        month: m,
        reported_policy_count: n,
        reported_total_eom_inforce: eom,
    }
}

fn fixture() -> (Vec<Obs>, Vec<Tot>) {
    let (mut o, mut r) = (Vec::new(), Vec::new());
    for s in [0, 1] {
        for (b, p) in [("B0", "P000"), ("B1", "P001")] {
            o.push(obs(s, b, 1, p, 1.0, 0.25, 0.0, 0.75));
            o.push(obs(s, b, 2, p, 0.75, 0.0, 0.25, 0.5));
            r.push(rep(s, b, 1, 1, 0.75));
            r.push(rep(s, b, 2, 1, 0.5));
        }
    }
    (o, r)
}

fn chk(r: &Rep, p: (bool, bool, bool), t: usize, tr: bool, c: &[(K, usize)], exp: &[Exc]) {
    assert_eq!((r.pop01_passed, r.pop02_passed, r.pop03_passed), p);
    assert_eq!((r.total_exception_count, r.exceptions_truncated), (t, tr));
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
    let (o, r) = fixture();
    let got = reconcile_population(&o, &r, &policy()).unwrap();
    assert!(got.all_passed());
    chk(&got, (true, true, true), 0, false, &[], &[]);
    let p = &got.portfolio;
    assert_eq!(
        (p.policy_month_count, p.bom_inforce_sum, p.deaths_sum),
        (8, 7.0, 1.0)
    );
    assert_eq!(
        (p.lapses_sum, p.expected_eom_sum, p.observed_eom_sum),
        (1.0, 5.0, 5.0)
    );
    assert_eq!(
        (p.bom_active_contracts_sum, p.eom_active_contracts_sum),
        (8, 8)
    );
    assert_eq!(p.unauthorized_residual_abs_sum, 0.0);
    pin_digest(&got)
}

fn shuffled_ids() -> String {
    let (o, r) = fixture();
    let base = reconcile_population(&o, &r, &policy()).unwrap();
    let got = reconcile_population(&shuffle_det(&o), &shuffle_det(&r), &policy()).unwrap();
    assert_eq!(got, base);
    pin_digest(&got)
}

fn duplicate_evidence() -> String {
    let (mut o, r) = fixture();
    o.push(obs(0, "B0", 1, "P000", 1.0, 0.25, 0.0, 0.75));
    let got = reconcile_population(&o, &r, &policy()).unwrap();
    let exp = ex![
        "POP-02", K::DuplicatePolicyMonth, 0, "B0", 1, Some("P000") => 1.0, 2.0, 0.0, "duplicate policy-month observation on P000 at m1";
        "POP-03", K::BlockRollupMismatch, 0, "B0", 1, None => 1.5, 0.75, 0.75, "block-month eom mismatch (0, B0, 1): sum=1.500000000000, reported=0.750000000000";
        "POP-03", K::BlockRollupMismatch, 0, "B0", 1, None => 2.0, 1.0, 1.0, "block-month policy_count mismatch (0, B0, 1): sum=2, reported=1";
    ];
    let counts = [(K::BlockRollupMismatch, 2), (K::DuplicatePolicyMonth, 1)];
    chk(&got, (true, false, false), 3, false, &counts, &exp);
    let p = &got.portfolio;
    assert_eq!((p.policy_month_count, p.observed_eom_sum), (9, 5.75));
    // Only the two BlockRollupMismatch entries (0.75 + 1.0) contribute; DuplicatePolicyMonth adds 0.0.
    assert_eq!(p.unauthorized_residual_abs_sum, 1.75);
    pin_digest(&got)
}

fn interior_month_gap() -> String {
    let o = vec![
        obs(0, "B0", 1, "P000", 1.0, 0.0, 0.0, 1.0),
        obs(0, "B0", 3, "P000", 1.0, 0.0, 0.0, 1.0),
    ];
    let r = vec![rep(0, "B0", 1, 1, 1.0), rep(0, "B0", 3, 1, 1.0)];
    let got = reconcile_population(&o, &r, &policy()).unwrap();
    let exp = ex![
        "POP-02", K::MissingInteriorMonth, 0, "B0", 3, Some("P000") => 2.0, 3.0, 0.0, "missing interior month(s) on P000 (m1 -> m3, expected m2)";
    ];
    chk(
        &got,
        (true, false, true),
        1,
        false,
        &[(K::MissingInteriorMonth, 1)],
        &exp,
    );
    assert_eq!(got.portfolio.unauthorized_residual_abs_sum, 0.0);
    pin_digest(&got)
}

fn missing_evidence() -> String {
    let (mut o, r) = fixture();
    o.retain(|x| !(x.scenario_id == 0 && x.block_id == "B0" && x.month == 1));
    let got = reconcile_population(&o, &r, &policy()).unwrap();
    let exp = ex![
        "POP-03", K::BlockRollupMismatch, 0, "B0", 1, None => 0.0, 0.75, 1.0, "reported non-zero block-month totals with no observations (0, B0, 1)";
    ];
    let counts = [(K::BlockRollupMismatch, 1)];
    chk(&got, (true, true, false), 1, false, &counts, &exp);
    let p = &got.portfolio;
    assert_eq!((p.policy_month_count, p.observed_eom_sum), (7, 4.25));
    pin_digest(&got)
}

fn multi_failure_ordering() -> String {
    let (mut o, r) = fixture();
    o[0].observed_eom_inforce = 0.625;
    (o[2].adjustment, o[2].observed_eom_inforce) = (0.125, 0.875);
    (o[3].bom_inforce, o[3].observed_eom_inforce) = (0.875, 0.625);
    o[6].observed_eom_inforce = 0.5;
    let got = reconcile_population(&shuffle_det(&o), &r, &policy()).unwrap();
    // Policy exceptions sorted by (s, b, p, m) precede block-month rollups sorted by (s, b, m).
    let (u, c) = (K::UnbalancedConservation, K::ContinuityBreak);
    let (a, b) = (K::UnauthorizedAdjustment, K::BlockRollupMismatch);
    let exp = ex![
        "POP-01", u, 0, "B0", 1, Some("P000") => 0.75, 0.625, 0.125, "conservation mismatch on P000: expected=0.750000000000, observed=0.625000000000";
        "POP-02", c, 0, "B0", 2, Some("P000") => 0.625, 0.75, 0.125, "continuity break on P000 (m1 -> m2): prev=0.625000000000, bom=0.750000000000";
        "POP-01", a, 0, "B1", 1, Some("P001") => 0.0, 0.125, 0.125, "undisclosed non-zero adjustment (0.125000000000) on P001";
        "POP-01", u, 1, "B1", 1, Some("P001") => 0.75, 0.5, 0.25, "conservation mismatch on P001: expected=0.750000000000, observed=0.500000000000";
        "POP-02", c, 1, "B1", 2, Some("P001") => 0.5, 0.75, 0.25, "continuity break on P001 (m1 -> m2): prev=0.500000000000, bom=0.750000000000";
        "POP-03", b, 0, "B0", 1, None => 0.625, 0.75, 0.125, "block-month eom mismatch (0, B0, 1): sum=0.625000000000, reported=0.750000000000";
        "POP-03", b, 0, "B1", 1, None => 0.875, 0.75, 0.125, "block-month eom mismatch (0, B1, 1): sum=0.875000000000, reported=0.750000000000";
        "POP-03", b, 0, "B1", 2, None => 0.625, 0.5, 0.125, "block-month eom mismatch (0, B1, 2): sum=0.625000000000, reported=0.500000000000";
        "POP-03", b, 1, "B1", 1, None => 0.5, 0.75, 0.25, "block-month eom mismatch (1, B1, 1): sum=0.500000000000, reported=0.750000000000";
    ];
    let counts = [(u, 2), (c, 2), (a, 1), (b, 4)];
    chk(&got, (false, false, false), 9, false, &counts, &exp);
    pin_digest(&got)
}

fn overflow_256() -> String {
    let o: Vec<_> = (0..300)
        .rev()
        .map(|i| obs(0, "B0", 1, &format!("P{i:03}"), 1.0, 0.25, 0.0, 0.5))
        .collect();
    let got = reconcile_population(&o, &[rep(0, "B0", 1, 300, 225.0)], &policy()).unwrap();
    // Post-sort cap retains P000..=P255; trailing BlockRollupMismatch is counted but dropped.
    let exp: Vec<_> = (0..256)
        .flat_map(|i| {
            let p = format!("P{i:03}");
            let m = format!(
                "conservation mismatch on {p}: expected=0.750000000000, observed=0.500000000000"
            );
            ex!["POP-01", K::UnbalancedConservation, 0, "B0", 1, Some(p.as_str()) => 0.75, 0.5, 0.25, m]
        })
        .collect();
    let c = cnt![K::UnbalancedConservation => 300; K::BlockRollupMismatch => 1];
    chk(&got, (false, true, false), 301, true, &c, &exp);
    let p = &got.portfolio;
    assert_eq!((p.expected_eom_sum, p.observed_eom_sum), (225.0, 150.0));
    pin_digest(&got)
}
