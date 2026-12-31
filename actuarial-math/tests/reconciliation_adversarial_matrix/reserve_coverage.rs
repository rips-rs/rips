use std::collections::BTreeMap;

use actuarial_math::common::reserve_coverage::{
    ExpectedReserveKind as EK, ExpectedReserveUnit as EU, ProducedReserveKind as PK,
    ProducedReserveObservation as PO, ReportedBlockReserveBridge as Br,
    ReportedPortfolioReserveTotal as Pt, ReserveBasisRuleInput, ReserveContractInput,
    ReserveCoverageException as Exc, ReserveCoverageExceptionKind as K,
    ReserveCoverageVerificationReport as Rep, derive_expected_reserve_inventory,
    reconcile_reserve_coverage,
};
use chrono::NaiveDate;

use crate::{CaseSpec, cases, cnt, pin_digest, policy, shuffle_det};

pub fn cases() -> Vec<CaseSpec> {
    cases!("reserve_coverage": clean, shuffled_ids, duplicate_evidence,
        missing_evidence, multi_failure_ordering, carry_failures, overflow_256)
}

macro_rules! ex { ($($s:expr, $b:expr, $m:expr, $p:expr, $bs:expr => $k:expr, $e:expr, $a:expr, $r:expr);* $(;)?) => { vec![$(Exc { scenario_id: $s, block_id: $b.into(), month: $m, policy_id: $p.into(), basis: $bs.into(), kind: $k, expected: $e, actual: $a, abs_diff: Option::<f64>::zip($e, $a).map(|(x, y): (f64, f64)| (y - x).abs()), reason: $r.into() }),*] }; }

fn dt(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

macro_rules! eus { ($($s:expr, $b:expr, $m:expr, $p:expr, $bs:expr => $ek:expr, $sm:expr, $sd:expr, $md:expr);* $(;)?) => { vec![$(EU { scenario_id: $s, block_id: $b.into(), month: $m, policy_id: $p.into(), basis: $bs.into(), expected_kind: $ek, expected_source_month: Some($sm), expected_source_date: Some($sd), expected_method: $md.into(), expected_edition: "2026".into(), expected_execution_path: "cpu".into(), exemption_reason: None, allow_zero: true, allow_negative: false }),*] }; }
macro_rules! pos { ($($s:expr, $b:expr, $m:expr, $p:expr, $bs:expr => $pk:expr, $amt:expr, $sm:expr, $sd:expr, $md:expr);* $(;)?) => { vec![$(PO { scenario_id: $s, block_id: $b.into(), month: $m, policy_id: $p.into(), basis: $bs.into(), produced_kind: $pk, amount: $amt, source_month: $sm, source_date: Some($sd), method: $md.into(), edition: "2026".into(), execution_path: "cpu".into() }),*] }; }

fn br(s: usize, b: &str, m: u32, basis: &str, tot: f64) -> Br {
    Br {
        scenario_id: s,
        block_id: b.into(),
        month: m,
        basis: basis.into(),
        reported_block_total: tot,
        overlays: vec![],
    }
}
fn pt(s: usize, m: u32, basis: &str, tot: f64) -> Pt {
    Pt {
        scenario_id: s,
        month: m,
        basis: basis.into(),
        reported_portfolio_total: tot,
    }
}

fn fixture() -> (Vec<EU>, Vec<PO>, Vec<Br>, Vec<Pt>) {
    let d = dt(2026, 2, 1);
    let (mut e, mut p, mut bb, mut pts) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for s in [0, 1] {
        for (bs, md, amt) in [("stat", "vm20", 100.0), ("gaap", "ldti", 80.0)] {
            for (b, pid) in [("B0", "P000"), ("B1", "P001")] {
                e.extend(eus![s, b, 1, pid, bs => EK::FreshValuation, 1, d, md]);
                p.extend(pos![s, b, 1, pid, bs => PK::FreshValuation, amt, Some(1), d, md]);
                bb.push(br(s, b, 1, bs, amt));
            }
            pts.push(pt(s, 1, bs, amt * 2.0));
        }
    }
    (e, p, bb, pts)
}

fn chk(r: &Rep, p: (bool, bool, bool), t: usize, tr: bool, c: &[(K, usize)], exp: &[Exc]) {
    assert_eq!((r.rsv01_passed, r.rsv02_passed, r.rsv03_passed), p);
    assert_eq!((r.total_exception_count, r.exceptions_truncated), (t, tr));
    let cm: BTreeMap<_, _> = c.iter().copied().collect();
    assert_eq!(r.exception_counts_by_kind, cm);
    assert_eq!(r.exceptions, exp);
    assert_eq!(r.first_differing_event.as_ref(), exp.first());
}

fn clean() -> String {
    let (e, p, bb, pts) = fixture();
    let rule = |bs: &str, md: &str| -> ReserveBasisRuleInput {
        serde_json::from_value(serde_json::json!({
            "basis": bs, "schedule": "monthly", "method": md,
            "edition": "2026", "execution_path": "cpu"
        }))
        .unwrap()
    };
    let rules = [rule("stat", "vm20"), rule("gaap", "ldti")];
    let c = |pid: &str| {
        [ReserveContractInput {
            policy_id: pid.into(),
            inforce: true,
            policy_month: 2,
            exemption_reason: None,
        }]
    };
    let mut derived = Vec::new();
    for (s, b, pid) in [
        (0, "B0", "P000"),
        (0, "B1", "P001"),
        (1, "B0", "P000"),
        (1, "B1", "P001"),
    ] {
        derived.extend(
            derive_expected_reserve_inventory(
                s,
                b,
                1,
                dt(2026, 2, 1),
                &BTreeMap::new(),
                &c(pid),
                &rules,
            )
            .unwrap(),
        );
    }
    let key = |u: &EU| {
        (
            u.scenario_id,
            u.block_id.clone(),
            u.basis.clone(),
            u.policy_id.clone(),
        )
    };
    let (mut es, mut ds) = (e.clone(), derived);
    es.sort_by_key(key);
    ds.sort_by_key(key);
    assert_eq!(es, ds);
    let r = reconcile_reserve_coverage(&e, &p, &bb, &pts, &policy()).unwrap();
    assert!(r.all_passed());
    chk(&r, (true, true, true), 0, false, &[], &[]);
    let sum: f64 = r.basis_scopes.iter().map(|s| s.reported_block_total).sum();
    let cnts = (r.expected_units_checked, r.produced_observations_checked);
    assert_eq!((cnts, r.block_bridges_checked, sum), ((8, 8), 8, 720.0));
    pin_digest(&r)
}

fn shuffled_ids() -> String {
    let (e, p, bb, pts) = fixture();
    let base = reconcile_reserve_coverage(&e, &p, &bb, &pts, &policy()).unwrap();
    let (se, sp) = (shuffle_det(&e), shuffle_det(&p));
    let (sb, spt) = (shuffle_det(&bb), shuffle_det(&pts));
    let got = reconcile_reserve_coverage(&se, &sp, &sb, &spt, &policy()).unwrap();
    assert_eq!(got, base);
    assert_eq!(
        got.cohort_bias.worst_record_id.as_deref(),
        Some("0:B0:1:gaap")
    );
    pin_digest(&got)
}

fn duplicate_evidence() -> String {
    let (e, mut p, bb, pts) = fixture();
    p.push(p[0].clone());
    let got = reconcile_reserve_coverage(&e, &p, &bb, &pts, &policy()).unwrap();
    let exp = ex![
        0, "B0", 1, "P000", "stat" => K::DuplicatePolicyReserve, Some(1.0), Some(2.0), "2 duplicate observations for `P000`";
        0, "B0", 1, "__bridge__", "stat" => K::BlockBridgeMismatch, Some(200.0), Some(100.0), "__bridge__ 100 != expected 200.000000";
    ];
    let counts = [(K::DuplicatePolicyReserve, 1), (K::BlockBridgeMismatch, 1)];
    chk(&got, (true, false, false), 2, false, &counts, &exp);
    assert_eq!(got.produced_observations_checked, 9);
    pin_digest(&got)
}

fn missing_evidence() -> String {
    let (e, mut p, bb, pts) = fixture();
    p.retain(|x| !(x.scenario_id == 0 && x.block_id == "B0" && x.basis == "stat"));
    let got = reconcile_reserve_coverage(&e, &p, &bb, &pts, &policy()).unwrap();
    let exp = ex![
        0, "B0", 1, "P000", "stat" => K::MissingPolicyReserve, Some(1.0), Some(0.0), K::MissingPolicyReserve.reason();
        0, "B0", 1, "__basis__", "stat" => K::MissingBasis, None, Some(0.0), "basis `stat` missing from produced reserves";
        0, "B0", 1, "__bridge__", "stat" => K::BlockBridgeMismatch, Some(0.0), Some(100.0), "__bridge__ 100 != expected 0.000000";
    ];
    let c = cnt![K::MissingBasis => 1; K::MissingPolicyReserve => 1; K::BlockBridgeMismatch => 1];
    chk(&got, (false, false, false), 3, false, &c, &exp);
    pin_digest(&got)
}

fn multi_failure_ordering() -> String {
    let (mut e, mut p, mut bb, mut pts) = fixture();
    e.extend(eus![0, "B0", 2, "P000", "stat" => EK::FreshValuation, 2, dt(2026, 3, 1), "vm20"]);
    p.extend(pos![0, "B0", 2, "P000", "stat" => PK::FreshValuation, 100.0, Some(2), dt(2026, 2, 1), "vm20"]);
    bb.push(br(0, "B0", 2, "stat", 100.0));
    pts.push(pt(0, 2, "stat", 100.0));
    p[2].amount = -1.0;
    p[1].method = "other".into();
    p[4].execution_path = "gpu".into();
    let (se, sp) = (shuffle_det(&e), shuffle_det(&p));
    let (sb, spt) = (shuffle_det(&bb), shuffle_det(&pts));
    let got = reconcile_reserve_coverage(&se, &sp, &sb, &spt, &policy()).unwrap();
    // Sort key: (scenario_id, month, block_id, basis, policy_id, kind).
    let exp = ex![
        0, "B0", 1, "P000", "gaap" => K::DisallowedNegativeReserve, Some(0.0), Some(-1.0), "negative reserve -1 disallowed";
        0, "B0", 1, "__bridge__", "gaap" => K::BlockBridgeMismatch, Some(-1.0), Some(80.0), "__bridge__ 80 != expected -1.000000";
        0, "B1", 1, "P001", "stat" => K::MethodOrEditionMismatch, None, None, "method/edition (other/2026) != (vm20/2026)";
        0, "B0", 2, "P000", "stat" => K::SourceDateMismatch, None, None, "source_date Some(2026-02-01) != expected 2026-03-01";
        1, "B0", 1, "P000", "stat" => K::ExecutionPathMismatch, None, None, "execution_path gpu != cpu";
    ];
    let c = cnt![K::SourceDateMismatch => 1; K::MethodOrEditionMismatch => 1; K::ExecutionPathMismatch => 1; K::DisallowedNegativeReserve => 1; K::BlockBridgeMismatch => 1];
    chk(&got, (true, false, false), 5, false, &c, &exp);
    pin_digest(&got)
}

fn carry_failures() -> String {
    let (d0, d6, d12) = (dt(2026, 1, 1), dt(2026, 7, 1), dt(2027, 1, 1));
    let e = eus![
        0, "B0", 6, "P000", "stat" => EK::ValidCarry, 0, d0, "vm20";
        0, "B0", 6, "P001", "stat" => EK::ValidCarry, 0, d0, "vm20";
        0, "B0", 9, "P002", "stat" => EK::ValidCarry, 6, d6, "vm20";
        0, "B0", 12, "P003", "stat" => EK::FreshValuation, 12, d12, "vm20";
    ];
    let p = pos![
        0, "B0", 6, "P000", "stat" => PK::Carried, 100.0, Some(3), d0, "vm20";
        0, "B0", 6, "P001", "stat" => PK::Carried, 100.0, None, d0, "vm20";
        0, "B0", 9, "P002", "stat" => PK::CarriedFlat, 100.0, Some(3), d6, "vm20";
        0, "B0", 12, "P003", "stat" => PK::Carried, 100.0, Some(6), d12, "vm20";
    ];
    let (b, q) = (|m, t| br(0, "B0", m, "stat", t), |m, t| pt(0, m, "stat", t));
    let bb = [b(6, 200.0), b(9, 100.0), b(12, 100.0)];
    let qq = [q(6, 200.0), q(9, 100.0), q(12, 100.0)];
    let got = reconcile_reserve_coverage(&e, &p, &bb, &qq, &policy()).unwrap();
    let exp = ex![
        0, "B0", 6, "P000", "stat" => K::PrematureCarry, Some(0.0), Some(3.0), "carry source_month 3 != 0";
        0, "B0", 6, "P001", "stat" => K::PrematureCarry, Some(0.0), None, "carried reserve missing source_month";
        0, "B0", 9, "P002", "stat" => K::StaleCarry, Some(6.0), Some(3.0), "stale carry source_month 3 < expected 6";
        0, "B0", 12, "P003", "stat" => K::StaleCarry, Some(12.0), Some(6.0), "due firing at month 12 reused carried reserve";
    ];
    let counts = [(K::PrematureCarry, 2), (K::StaleCarry, 2)];
    chk(&got, (true, false, true), 4, false, &counts, &exp);
    pin_digest(&got)
}

fn overflow_256() -> String {
    let d = dt(2026, 2, 1);
    let mut e = Vec::new();
    let mut p = Vec::new();
    for i in (0..300).rev() {
        let pid = format!("P{i:03}");
        e.extend(eus![0, "B0", 1, &pid, "stat" => EK::FreshValuation, 1, d, "vm20"]);
        let mut o = pos![0, "B0", 1, &pid, "stat" => PK::FreshValuation, 1.0, Some(1), d, "vm20"];
        o[0].execution_path = "gpu".into();
        p.extend(o);
    }
    let got = reconcile_reserve_coverage(
        &e,
        &p,
        &[br(0, "B0", 1, "stat", 301.0)],
        &[pt(0, 1, "stat", 301.0)],
        &policy(),
    )
    .unwrap();
    // "P000".."P299" < "__bridge__" in ASCII, so post-sort cap retains P000..=P255.
    let mut exp = Vec::with_capacity(256);
    for i in 0..256 {
        let p = format!("P{i:03}");
        exp.extend(ex![0, "B0", 1, p.as_str(), "stat" => K::ExecutionPathMismatch, None, None, "execution_path gpu != cpu"]);
    }
    chk(
        &got,
        (true, false, false),
        301,
        true,
        &[(K::ExecutionPathMismatch, 300), (K::BlockBridgeMismatch, 1)],
        &exp,
    );
    pin_digest(&got)
}
