use std::collections::BTreeMap;

use actuarial_math::common::asset_reconciliation::{
    AssetEventKind as E, AssetReconciliationException as Exc,
    AssetReconciliationExceptionKind as K, AssetVerificationReport as Rep,
    BlockMonthCashObservation as Cash, HoldingMonthAssetObservation as Hld,
    ReportedPortfolioAssetTotal as Pt, reconcile_assets,
};

use crate::{CaseSpec, cases, cnt, pin_digest, policy, shuffle_det};

pub fn cases() -> Vec<CaseSpec> {
    cases!("asset": clean, shuffled_ids, duplicate_evidence, duplicate_block_cash,
        missing_evidence, interior_block_month_gap, multi_failure_ordering, overflow_256)
}

macro_rules! ex {
    ($($s:expr, $b:expr, $m:expr, $hid:expr => $ev:expr, $k:expr, $e:expr, $a:expr, $r:expr);* $(;)?) => {
        vec![$(Exc {
            scenario_id: $s, block_id: $b.into(), month: $m, holding_id: $hid.into(),
            event_kind: $ev, kind: $k, expected: Some($e), actual: Some($a),
            abs_diff: Some(f64::abs($a - $e)), reason: $r.into(),
        }),*]
    };
}

fn hld(s: usize, b: &str, m: u32, h: &str) -> Hld {
    let mut x = Hld {
        scenario_id: s,
        block_id: b.into(),
        month: m,
        holding_id: h.into(),
        asset_class: "corp_bond".into(),
        events: vec![E::Coupon],
        ..Default::default()
    };
    (
        x.opening_units,
        x.closing_units,
        x.opening_book,
        x.closing_book,
    ) = (100.0, 100.0, 100.0, 100.0);
    (
        x.opening_market,
        x.closing_market,
        x.coupon_accrued,
        x.coupon_paid,
    ) = (100.0, 100.0, 5.0, 5.0);
    x
}

fn cash(s: usize, b: &str, m: u32, open: f64, close: f64, bv: f64, mv: f64) -> Cash {
    let mut c = Cash::default();
    (c.scenario_id, c.block_id, c.month) = (s, b.into(), m);
    (c.opening_cash, c.coupons_paid, c.closing_cash) = (open, 5.0, close);
    (c.reported_book_value, c.reported_market_value) = (bv, mv);
    c
}

fn pt(s: usize, m: u32, c: f64, bv: f64, mv: f64) -> Pt {
    let mut p = Pt::default();
    (p.scenario_id, p.month, p.reported_cash) = (s, m, c);
    (p.reported_book_value, p.reported_market_value) = (bv, mv);
    p
}

fn fixture() -> (Vec<Hld>, Vec<Cash>, Vec<Pt>) {
    let (mut h, mut c, mut pts) = (Vec::new(), Vec::new(), Vec::new());
    for s in [0, 1] {
        for (b, hid) in [("B0", "H000"), ("B1", "H001")] {
            h.push(hld(s, b, 1, hid));
            h.push(hld(s, b, 2, hid));
            c.push(cash(s, b, 1, 10.0, 15.0, 115.0, 115.0));
            c.push(cash(s, b, 2, 15.0, 20.0, 120.0, 120.0));
        }
        pts.push(pt(s, 1, 30.0, 230.0, 230.0));
        pts.push(pt(s, 2, 40.0, 240.0, 240.0));
    }
    (h, c, pts)
}

fn chk(r: &Rep, p: (bool, bool, bool), tot: usize, tr: bool, c: &[(K, usize)], exp: &[Exc]) {
    assert_eq!((r.ast01_passed, r.ast02_passed, r.ast03_passed), p);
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
    let (h, c, pts) = fixture();
    let r = reconcile_assets(&h, &c, &pts, &policy()).unwrap();
    assert!(r.all_passed());
    chk(&r, (true, true, true), 0, false, &[], &[]);
    let close: f64 = r.block_scopes.iter().map(|s| s.closing_cash).sum();
    let cnts = (r.holdings_checked, r.block_months_checked);
    assert_eq!(
        (cnts, r.portfolio_months_checked, close),
        ((8, 8), 4, 140.0)
    );
    pin_digest(&r)
}

fn shuffled_ids() -> String {
    let (h, c, pts) = fixture();
    let base = reconcile_assets(&h, &c, &pts, &policy()).unwrap();
    let (sh, sc, spt) = (shuffle_det(&h), shuffle_det(&c), shuffle_det(&pts));
    let got = reconcile_assets(&sh, &sc, &spt, &policy()).unwrap();
    assert_eq!(got, base);
    assert_eq!(
        got.cohort_bias.worst_record_id.as_deref(),
        Some("0:B0:1:H000:book")
    );
    pin_digest(&got)
}

fn duplicate_evidence() -> String {
    let (mut h, c, pts) = fixture();
    h.push(hld(0, "B0", 1, "H000"));
    let got = reconcile_assets(&h, &c, &pts, &policy()).unwrap();
    let exp = ex![
        0, "B0", 1, "H000" => E::Coupon, K::DuplicateHoldingObservation, 1.0, 2.0, "duplicate observation for holding `H000`";
    ];
    chk(
        &got,
        (true, true, false),
        1,
        false,
        &[(K::DuplicateHoldingObservation, 1)],
        &exp,
    );
    assert_eq!(got.holdings_checked, 9);
    pin_digest(&got)
}

fn duplicate_block_cash() -> String {
    let (h, mut c, pts) = fixture();
    c.push(cash(0, "B0", 1, 10.0, 15.0, 115.0, 115.0));
    let got = reconcile_assets(&h, &c, &pts, &policy()).unwrap();
    let exp = ex![
        0, "B0", 1, "__block_month__" => E::PortfolioTieOut, K::DuplicateBlockCashObservation, 1.0, 2.0, "duplicate block-cash observation for block `B0` at m1";
        0, "__portfolio__", 1, "__portfolio__" => E::PortfolioTieOut, K::PortfolioTieOutMismatch, 45.0, 30.0, "__portfolio__: expected 45.000000, got 30.000000";
        0, "__portfolio__", 1, "__portfolio__" => E::PortfolioTieOut, K::PortfolioTieOutMismatch, 345.0, 230.0, "__portfolio__: expected 345.000000, got 230.000000";
        0, "__portfolio__", 1, "__portfolio__" => E::PortfolioTieOut, K::PortfolioTieOutMismatch, 345.0, 230.0, "__portfolio__: expected 345.000000, got 230.000000";
    ];
    let counts = cnt![K::DuplicateBlockCashObservation => 1; K::PortfolioTieOutMismatch => 3];
    chk(&got, (true, true, false), 4, false, &counts, &exp);
    assert_eq!(got.block_months_checked, 9);
    pin_digest(&got)
}

fn interior_block_month_gap() -> String {
    let (mut h, mut c, mut pts) = fixture();
    for x in &mut h {
        if x.scenario_id == 0 && x.month == 2 {
            x.month = 3;
        }
    }
    for x in &mut c {
        if x.scenario_id == 0 && x.month == 2 {
            x.month = 3;
        }
    }
    for x in &mut pts {
        if x.scenario_id == 0 && x.month == 2 {
            x.month = 3;
        }
    }
    let got = reconcile_assets(&h, &c, &pts, &policy()).unwrap();
    let exp = ex![
        0, "B0", 3, "__block_month__" => E::OpeningContinuity, K::MissingInteriorBlockMonth, 2.0, 3.0, "missing interior block-cash month(s) on `B0` (m1 -> m3, expected m2)";
        0, "B1", 3, "__block_month__" => E::OpeningContinuity, K::MissingInteriorBlockMonth, 2.0, 3.0, "missing interior block-cash month(s) on `B1` (m1 -> m3, expected m2)";
    ];
    chk(
        &got,
        (true, true, false),
        2,
        false,
        &[(K::MissingInteriorBlockMonth, 2)],
        &exp,
    );
    pin_digest(&got)
}

fn missing_evidence() -> String {
    let (mut h, c, pts) = fixture();
    h.retain(|x| !(x.scenario_id == 0 && x.block_id == "B0" && x.month == 1));
    let got = reconcile_assets(&h, &c, &pts, &policy()).unwrap();
    let mut exp = ex![
        0, "B0", 1, "__block_book__" => E::PortfolioTieOut, K::BlockBookTieOutMismatch, 15.0, 115.0, "__block_book__: expected 15.000000, got 115.000000";
        0, "B0", 1, "__block_market__" => E::Revaluation, K::BlockMarketTieOutMismatch, 15.0, 115.0, "__block_market__: expected 15.000000, got 115.000000";
    ];
    exp.push(Exc {
        scenario_id: 0,
        block_id: "__cohort__".into(),
        month: 0,
        holding_id: "__cohort__".into(),
        event_kind: E::PortfolioTieOut,
        kind: K::CohortMaterialityBreached,
        expected: None,
        actual: None,
        abs_diff: None,
        reason: "cohort 'asset_reconciliation_bridges' |signed_aggregate_diff| (1.000000e2) exceeds limit 1.000000e-3; cohort 'asset_reconciliation_bridges' signed_aggregate_rel (5.952381e-2) exceeds limit 1.000000e-8; cohort 'asset_reconciliation_bridges' |mean_signed_bias| (4.347826e0) exceeds limit 1.000000e-6; worst=0:B0:1:__block_book__:block_book".into(),
    });
    let c = cnt![K::BlockBookTieOutMismatch => 1; K::BlockMarketTieOutMismatch => 1; K::CohortMaterialityBreached => 1];
    chk(&got, (true, true, false), 3, false, &c, &exp);
    assert_eq!(got.holdings_checked, 7);
    pin_digest(&got)
}

fn multi_failure_ordering() -> String {
    let (mut h, mut c, pts) = fixture();
    h[0].accrued_interest_closing = 1.0;
    c[0].reported_book_value = 116.0;
    h[2].closing_market = 98.0;
    h[6].closing_units = 99.0;
    let (sh, sc, spt) = (shuffle_det(&h), shuffle_det(&c), shuffle_det(&pts));
    let got = reconcile_assets(&sh, &sc, &spt, &policy()).unwrap();
    let mut exp = ex![
        0, "B0", 1, "H000" => E::Coupon, K::AccruedInterestMismatch, 0.0, 1.0, "H000: expected 0.000000, got 1.000000";
        0, "B0", 1, "__block_book__" => E::PortfolioTieOut, K::BlockBookTieOutMismatch, 115.0, 116.0, "__block_book__: expected 115.000000, got 116.000000";
        0, "B0", 2, "H000" => E::OpeningContinuity, K::HoldingOpeningContinuityMismatch, 1.0, 0.0, "H000: expected 1.000000, got 0.000000";
        0, "B1", 1, "H001" => E::Revaluation, K::MarketValuationMismatch, 100.0, 98.0, "H001: expected 100.000000, got 98.000000";
        0, "B1", 1, "__block_market__" => E::Revaluation, K::BlockMarketTieOutMismatch, 113.0, 115.0, "__block_market__: expected 113.000000, got 115.000000";
        0, "B1", 2, "H001" => E::OpeningContinuity, K::HoldingOpeningContinuityMismatch, 98.0, 100.0, "H001: expected 98.000000, got 100.000000";
        0, "__portfolio__", 1, "__portfolio__" => E::PortfolioTieOut, K::PortfolioTieOutMismatch, 231.0, 230.0, "__portfolio__: expected 231.000000, got 230.000000";
        1, "B1", 1, "H001" => E::Coupon, K::UnitsRollForwardMismatch, 100.0, 99.0, "H001: expected 100.000000, got 99.000000";
        1, "B1", 2, "H001" => E::OpeningContinuity, K::HoldingOpeningContinuityMismatch, 99.0, 100.0, "H001: expected 99.000000, got 100.000000";
    ];
    exp.insert(
        7,
        Exc {
            scenario_id: 0,
            block_id: "__cohort__".into(),
            month: 0,
            holding_id: "__cohort__".into(),
            event_kind: E::PortfolioTieOut,
            kind: K::CohortMaterialityBreached,
            expected: None,
            actual: None,
            abs_diff: None,
            reason: "cohort 'asset_reconciliation_bridges' |signed_aggregate_diff| (1.000000e0) exceeds limit 1.000000e-3; cohort 'asset_reconciliation_bridges' signed_aggregate_rel (5.319149e-4) exceeds limit 1.000000e-8; cohort 'asset_reconciliation_bridges' |mean_signed_bias| (4.166667e-2) exceeds limit 1.000000e-6; worst=0:B0:1:__block_book__:block_book".into(),
        },
    );
    let c = cnt![K::UnitsRollForwardMismatch => 1; K::MarketValuationMismatch => 1; K::AccruedInterestMismatch => 1; K::BlockBookTieOutMismatch => 1; K::BlockMarketTieOutMismatch => 1; K::HoldingOpeningContinuityMismatch => 3; K::PortfolioTieOutMismatch => 1; K::CohortMaterialityBreached => 1];
    chk(&got, (false, true, false), 10, false, &c, &exp);
    pin_digest(&got)
}

fn overflow_256() -> String {
    let h: Vec<_> = (0..300)
        .rev()
        .map(|i| {
            let mut x = hld(0, "B0", 1, &format!("H{i:03}"));
            (x.closing_units, x.coupon_accrued, x.coupon_paid) = (99.0, 0.0, 0.0);
            x
        })
        .collect();
    let mut c = cash(0, "B0", 1, 10.0, 10.0, 30010.0, 30010.0);
    c.coupons_paid = 0.0;
    let got = reconcile_assets(&h, &[c], &[pt(0, 1, 11.0, 30010.0, 30010.0)], &policy()).unwrap();
    // "H000".."H299" < "__portfolio__" in ASCII, so post-sort cap retains H000..=H255.
    let exp: Vec<_> = (0..256)
        .flat_map(|i| {
            let hid = format!("H{i:03}");
            let m = format!("{hid}: expected 100.000000, got 99.000000");
            ex![0, "B0", 1, hid.as_str() => E::Coupon, K::UnitsRollForwardMismatch, 100.0, 99.0, m]
        })
        .collect();
    let c = cnt![K::UnitsRollForwardMismatch => 300; K::PortfolioTieOutMismatch => 1];
    chk(&got, (false, true, false), 301, true, &c, &exp);
    pin_digest(&got)
}
