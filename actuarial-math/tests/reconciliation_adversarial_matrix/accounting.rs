use std::collections::BTreeMap;

use actuarial_math::common::accounting_reconciliation::{
    AccountingBasis as B, AccountingException as Exc, AccountingExceptionKind as K,
    AccountingReconciliationInput as Inp, AccountingVerificationReport as Rep,
    ExpectedActuarialEvent as Ev, ExternalBridgeState as St, JournalGroupRecord as Jg,
    PresentationRuleSpec as Pr, PresentationTarget as Pt, RollupSource as Src,
    StatementLineRecord as Sl, reconcile_accounting,
};

use crate::{CaseSpec, cases, cnt, pin_digest, policy, shuffle_det};

pub fn cases() -> Vec<CaseSpec> {
    cases!("accounting": clean, shuffled_ids, duplicate_evidence,
        missing_evidence, multi_failure_ordering, overflow_256)
}

macro_rules! ex { ($($ctl:expr, $k:expr, $s:expr, $b:expr => $ev:expr, $ac:expr, $bs:expr, $e:expr, $a:expr, $d:expr);* $(;)?) => { vec![$(Exc { control_id: $ctl.into(), kind: $k, scenario_id: $s, block_id: $b.into(), month: 1, event_id: $ev.map(str::to_string), account_code: $ac.map(str::to_string), basis: $bs, expected_minor: $e, actual_minor: $a, detail: $d.into() }),*] }; }

use serde_json::{from_value, json};

fn ev(s: usize, b: &str, eid: &str) -> Ev {
    from_value(json!({
        "scenario_id": s, "block_id": b, "month": 1, "posting_date": "2026-01-01",
        "event_id": eid, "category": "premium", "product_code": "UL", "counterpart": "cp",
        "currency": "USD", "disposition": "postable", "expected_debit_account": "00110100",
        "expected_credit_account": "30411001", "expected_sub_account": "fyp",
        "expected_amount_minor": 10_000, "rounding_residual_minor": 0.0
    }))
    .unwrap()
}

fn jg(s: usize, b: &str, eid: &str, dr: &str) -> Jg {
    let lines = json!([
        {"account_code": dr, "sub_account": "fyp", "debit_minor": 10_000, "credit_minor": 0, "currency": "USD"},
        {"account_code": "30411001", "sub_account": "fyp", "debit_minor": 0, "credit_minor": 10_000, "currency": "USD"}
    ]);
    from_value(json!({
        "journal_group_id": format!("jg_{eid}"), "scenario_id": s, "block_id": b, "month": 1,
        "posting_date": "2026-01-01", "event_id": eid, "category": "premium", "counterpart": "cp",
        "currency": "USD", "lines": lines
    }))
    .unwrap()
}

macro_rules! rows {
    ($src:expr, $s:expr, $b:expr, $ac:expr, $dr:expr, $cr:expr) => {
        from_value::<actuarial_math::common::accounting_reconciliation::RollupRowRecord>(json!({"source": $src, "scenario_id": $s, "block_id": $b, "month": 1, "account_code": $ac, "sub_account": "fyp", "debit_minor": $dr, "credit_minor": $cr, "entry_count": 1})).unwrap()
    };
}
fn sl(s: usize, b: &str, basis: B, line: &str, cls: &str, cnt: u64) -> Sl {
    from_value(json!({"scenario_id": s, "block_id": b, "month": 1, "basis": basis, "account_code": "30411001", "sub_account": "fyp", "statement_line": line, "statement_class": cls, "amount_minor": -10_000, "journal_event_count": cnt})).unwrap()
}

macro_rules! prs {
    ($($ac:expr, $def:expr, $bo:expr => $s:expr, $g:expr, $t:expr);* $(;)?) => {{
        let mp = |(l, c): (&str, &str)| Pt { line: l.into(), class: c.into() };
        vec![$(Pr {
            account: $ac.into(), default_class: $def.into(), basis_only: $bo,
            statutory: $s.map(mp), gaap: $g.map(mp), tax: $t.map(mp),
        }),*]
    }};
}

fn rules() -> Vec<Pr> {
    prs![
        "00214000", "Liability", true => Some(("Stat Reserve", "Liability")), None, None;
        "00214001", "Liability", true => None, Some(("GAAP Reserve", "Liability")), None;
        "00214002", "Liability", true => None, None, Some(("Tax Reserve", "Liability"));
        "30411001", "Revenue", false => Some(("Premium Income", "Revenue")), Some(("Policyholder Deposits", "Liability")), None;
    ]
}

fn fixture() -> Inp {
    let (mut e, mut j, mut rf, mut ws, mut pr, mut st) =
        (vec![], vec![], vec![], vec![], vec![], vec![]);
    for s in [0, 1] {
        for b in ["B0", "B1"] {
            let eid = format!("E{s}{b}");
            e.push(ev(s, b, &eid));
            j.push(jg(s, b, &eid, "00110100"));
            rf.push(json!({"scenario_id": s, "block_id": b, "month": 1, "account_code": "30411001", "sub_account": "fyp", "opening_minor": 0, "period_debits_minor": 0, "period_credits_minor": 10_000, "reported_closing_minor": -10_000}));
            ws.push(rows!(Src::WorkingStore, s, b, "00110100", 10_000, 0));
            ws.push(rows!(Src::WorkingStore, s, b, "30411001", 0, 10_000));
            pr.push(rows!(Src::PermanentRollup, s, b, "00110100", 10_000, 0));
            pr.push(rows!(Src::PermanentRollup, s, b, "30411001", 0, 10_000));
            st.push(sl(s, b, B::Statutory, "Premium Income", "Revenue", 1));
            st.push(sl(s, b, B::Gaap, "Policyholder Deposits", "Liability", 1));
        }
    }
    from_value(json!({
        "minor_unit_scale": 2, "suspense_account_codes": ["00110190"],
        "expected_events": e, "journal_groups": j, "roll_forwards": rf,
        "presentation_rules": rules(), "working_store_state": St::Verified,
        "working_store_rows": ws, "permanent_rollup_state": St::Verified,
        "permanent_rollup_rows": pr, "require_working_store": true,
        "require_permanent_rollup": true, "statement_lines": st
    }))
    .unwrap()
}

fn chk(r: &Rep, p: (bool, bool, bool), t: usize, tr: bool, c: &[(K, usize)], exp: &[Exc]) {
    assert_eq!((r.acc01_passed, r.acc02_passed, r.acc03_passed), p);
    assert_eq!((r.total_exception_count, r.exceptions_truncated), (t, tr));
    let cm: BTreeMap<_, _> = c.iter().copied().collect();
    assert_eq!(r.exception_counts_by_kind, cm);
    assert_eq!(r.exceptions, exp);
    assert_eq!(r.first_differing_event.as_ref(), exp.first());
}

fn clean() -> String {
    let r = reconcile_accounting(&fixture(), &policy());
    assert!(r.all_passed());
    chk(&r, (true, true, true), 0, false, &[], &[]);
    let c = (r.expected_postable_events, r.matched_journal_groups);
    assert_eq!(
        (c, r.rollforwards_checked, r.unbalanced_journals),
        ((4, 4), 4, 0)
    );
    pin_digest(&r)
}

fn shuffled_ids() -> String {
    let mut s = fixture();
    let base = reconcile_accounting(&s, &policy());
    s.expected_events = shuffle_det(&s.expected_events);
    s.journal_groups = shuffle_det(&s.journal_groups);
    s.roll_forwards = shuffle_det(&s.roll_forwards);
    s.working_store_rows = shuffle_det(&s.working_store_rows);
    s.permanent_rollup_rows = shuffle_det(&s.permanent_rollup_rows);
    s.statement_lines = shuffle_det(&s.statement_lines);
    let got = reconcile_accounting(&s, &policy());
    assert_eq!(got, base);
    assert_eq!(
        got.cohort_bias.as_ref().unwrap().worst_record_id.as_deref(),
        Some("0:B0:1:E0B0")
    );
    pin_digest(&got)
}

fn duplicate_evidence() -> String {
    let mut inp = fixture();
    inp.statement_lines[0].journal_event_count = 2;
    inp.working_store_rows
        .push(inp.working_store_rows[0].clone());
    let got = reconcile_accounting(&inp, &policy());
    let exp = ex![
        "ACC-03", K::DuplicatePostingOnBasis, 0, "B0" => None, Some("30411001"), Some(B::Statutory), Some(1), Some(2), "events 2 != 1";
        "ACC-03", K::DuplicateRollupImport, 0, "B0" => None, Some("00110100"), None, None, None, "working_store duplicate";
    ];
    let c = cnt![K::DuplicatePostingOnBasis => 1; K::DuplicateRollupImport => 1];
    chk(&got, (true, true, false), 2, false, &c, &exp);
    pin_digest(&got)
}

fn missing_evidence() -> String {
    let mut inp = fixture();
    inp.journal_groups
        .retain(|x| x.event_id.as_deref() != Some("E0B0"));
    inp.working_store_rows
        .retain(|x| !(x.scenario_id == 0 && x.block_id == "B1" && x.account_code == "30411001"));
    let got = reconcile_accounting(&inp, &policy());
    let exp = ex![
        "ACC-01", K::MissingJournalGroup, 0, "B0" => Some("E0B0"), Some("00110100"), None, Some(10_000), Some(0), "missing `E0B0`";
        "ACC-02", K::RollForwardMismatch, 0, "B0" => None, Some("30411001"), None, Some(0), Some(-10_000), "rf != journals";
        "ACC-03", K::MissingRollupRow, 0, "B1" => None, Some("30411001"), None, Some(-10_000), None, "working_store missing `30411001`";
    ];
    let c =
        cnt![K::MissingJournalGroup => 1; K::RollForwardMismatch => 1; K::MissingRollupRow => 1];
    chk(&got, (false, false, false), 3, false, &c, &exp);
    assert_eq!(got.matched_journal_groups, 3);
    pin_digest(&got)
}

fn multi_failure_ordering() -> String {
    let mut inp = fixture();
    inp.journal_groups[0].lines[0].account_code = "00110190".into();
    inp.working_store_rows[0].account_code = "00110190".into();
    inp.permanent_rollup_rows[0].account_code = "00110190".into();
    inp.statement_lines[2].statement_class = "Asset".into();
    inp.journal_groups
        .retain(|x| x.event_id.as_deref() != Some("E1B1"));
    inp.expected_events = shuffle_det(&inp.expected_events);
    inp.journal_groups = shuffle_det(&inp.journal_groups);
    let got = reconcile_accounting(&inp, &policy());
    let exp = ex![
        "ACC-01", K::WrongAccountMapping, 0, "B0" => Some("E0B0"), Some("00110100"), None, Some(10_000), Some(0), "wrong `00110100`";
        "ACC-01", K::SuspenseRouting, 0, "B0" => Some("E0B0"), Some("00110190"), None, Some(10_000), Some(10_000), "suspense `00110190`";
        "ACC-03", K::MisclassifiedStatementLine, 0, "B1" => None, Some("30411001"), Some(B::Statutory), None, Some(-10_000), "(Premium Income, Asset) != (Premium Income, Revenue)";
        "ACC-01", K::MissingJournalGroup, 1, "B1" => Some("E1B1"), Some("00110100"), None, Some(10_000), Some(0), "missing `E1B1`";
        "ACC-02", K::RollForwardMismatch, 1, "B1" => None, Some("30411001"), None, Some(0), Some(-10_000), "rf != journals";
    ];
    let c = cnt![K::MissingJournalGroup => 1; K::WrongAccountMapping => 1; K::SuspenseRouting => 1; K::RollForwardMismatch => 1; K::MisclassifiedStatementLine => 1];
    chk(&got, (false, false, false), 5, false, &c, &exp);
    pin_digest(&got)
}

fn overflow_256() -> String {
    let evs: Vec<_> = (0..300)
        .rev()
        .map(|i| ev(0, "B0", &format!("E{i:03}")))
        .collect();
    let stmt = vec![sl(0, "B0", B::Statutory, "Premium Income", "Asset", 0)];
    let inp: Inp = from_value(json!({
        "minor_unit_scale": 2, "suspense_account_codes": ["00110190"], "expected_events": evs,
        "presentation_rules": rules(), "working_store_state": St::Verified,
        "permanent_rollup_state": St::Verified, "require_working_store": true,
        "require_permanent_rollup": true, "statement_lines": stmt
    }))
    .unwrap();
    let got = reconcile_accounting(&inp, &policy());
    // ACC-01 < ACC-03, so post-sort cap retains E000..=E255 and drops MisclassifiedStatementLine.
    let exp: Vec<_> = (0..256)
        .flat_map(|i| {
            let eid = format!("E{i:03}");
            let m = format!("missing `{eid}`");
            ex!["ACC-01", K::MissingJournalGroup, 0, "B0" => Some(eid.as_str()), Some("00110100"), None, Some(10_000), Some(0), m]
        })
        .collect();
    let c = cnt![K::MissingJournalGroup => 300; K::MisclassifiedStatementLine => 1];
    chk(&got, (false, true, false), 301, true, &c, &exp);
    pin_digest(&got)
}
