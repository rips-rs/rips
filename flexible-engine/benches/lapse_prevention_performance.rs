//! Per-cycle cost of the no-lapse / lapse-prevention premium-adjustment gap
//! solves.
//!
//! The lapse-prevention hook (`compute_lapse_prevention_top_up`) fires once per
//! policy-month in all four UL projection loops — ~6M times for a 10K-policy ×
//! 600-month run. When the feature is enabled it dispatches (`select_gap`) to
//! one of four closed-form backward-walk solves. This bench measures the two
//! most common per-cycle paths in isolation so their cost can be weighed against
//! the ~6M-cycle budget:
//!
//!   - `plain_cv_gap` — CV-floor solve, including the ≤3-iteration expense-regime
//!     re-solve loop. Benched in both the no-top-up-needed branch (gap == 0) and
//!     the worst case where the solved premium crosses the expense-regime
//!     boundary and forces the full re-solve.
//!   - `premium_funding_nlg_gap` — the NLG premium-funding shortfall solve.
//!
//! These are pure scalar functions (inputs come pre-resolved from CycleContext);
//! there are no allocations, clones, or sub-projections to amortise, so a single
//! call cost × 6M cycles is the whole story.

use criterion::{Criterion, criterion_group, criterion_main};
use flexible_engine::lapse_prevention::{plain_cv_gap, premium_funding_nlg_gap};
use std::hint::black_box;

/// A CV-floor solve where the stated premium already keeps the policy in force:
/// the first regime solve yields `gap <= 0`, so no top-up and no re-solve.
fn plain_cv_args_no_gap() -> [f64; 11] {
    // av_bom, death_benefit, stated_premium, i_monthly, coi_rate_per_1000,
    // expense_pct_to_target, expense_pct_over_target, target_premium,
    // flat_charges, surrender_charge, loan_balance
    [
        50_000.0, 250_000.0, 400.0, 0.0032, 1.10, 0.06, 0.04, 1_200.0, 10.0, 0.0, 0.0,
    ]
}

/// A CV-floor solve where the stated premium is too low and the solved premium
/// crosses the expense-regime boundary (`to_target` 6% vs `over_target` 4%),
/// forcing the regime re-solve loop — the worst-case per-cycle path.
fn plain_cv_args_regime_crossing() -> [f64; 11] {
    [
        50.0,      // av_bom — nearly depleted, large gap needed
        250_000.0, // death_benefit
        100.0,     // stated_premium — well below target
        0.0032,    // i_monthly
        1.10,      // coi_rate_per_1000
        0.06,      // expense_pct_to_target
        0.04,      // expense_pct_over_target (differs → regime re-solve)
        500.0,     // target_premium — solved premium will exceed this
        10.0,      // flat_charges
        2_000.0,   // surrender_charge — raises target_eom
        0.0,       // loan_balance
    ]
}

fn call_plain_cv(a: &[f64; 11]) -> f64 {
    plain_cv_gap(
        a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10],
    )
}

fn bench_gap_solves(c: &mut Criterion) {
    let no_gap = plain_cv_args_no_gap();
    let regime = plain_cv_args_regime_crossing();

    // Sanity: the two scenarios actually exercise the branches we claim.
    assert!(
        call_plain_cv(&no_gap) <= 0.0,
        "no_gap scenario should yield no top-up"
    );
    assert!(
        call_plain_cv(&regime) > 0.0,
        "regime-crossing scenario should yield a positive gap"
    );

    let mut group = c.benchmark_group("lapse_prevention_gap_solve");

    group.bench_function("plain_cv_gap/no_top_up", |b| {
        b.iter(|| black_box(call_plain_cv(black_box(&no_gap))))
    });

    group.bench_function("plain_cv_gap/regime_crossing", |b| {
        b.iter(|| black_box(call_plain_cv(black_box(&regime))))
    });

    group.bench_function("premium_funding_nlg_gap", |b| {
        b.iter(|| {
            black_box(premium_funding_nlg_gap(
                black_box(8_000.0), // nlg_accumulated_value
                black_box(9_500.0), // threshold (shortfall present)
                black_box(1_000.0), // stated_premium
                black_box(true),    // accumulate_with_interest
                black_box(0.0030),  // accumulation_rate_monthly
                black_box(true),    // is_payment_month
                black_box(true),    // test_frequency_is_premium_date
            ))
        })
    });

    group.finish();
}

criterion_group!(benches, bench_gap_solves);
criterion_main!(benches);
