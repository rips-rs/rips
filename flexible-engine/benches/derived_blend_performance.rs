//! Derived-assumptions (`GoesBlend`) hot-path benchmarks.
//!
//! `GoesBlend::eval` runs once per procured-GOES row at scenario-load time
//! (`goes_row_to_month` in the engine). A typical run materialises ~12M rows
//! (1,201 months x ~10,000 scenarios), so per-eval cost is multiplied by 12M.
//!
//! `eval` assembles each column name in a stack buffer (no heap allocation) and
//! resolves it through a `&str` accessor that does a linear match over 28 arms
//! (`goes_column_value`). This bench brackets the production method between two
//! baselines: `legacy_format_alloc` (the pre-fix `format!`-allocating body —
//! the gap to `production_eval` is the ~86% allocation cost removed) and
//! `index_resolved_no_alloc` (the no-match ceiling — the ~13% deliberately not
//! chased). All three MUST produce identical values (asserted at setup).

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use flexible_engine::derived::{BlendMeasure, BlendTerm, GoesBlend};
use std::hint::black_box;

/// A faithful stand-in for the engine's `GoesScenarioRow` asset-class columns
/// (14 classes x {price, income} = 28 fields). Only the fields a realistic
/// blend touches carry non-trivial values; the rest are present so the
/// `&str` match below has the same arm count as production.
#[derive(Default, Clone, Copy)]
struct Row {
    short_inv_corp_bonds_price: f64,
    short_inv_corp_bonds_income: f64,
    int_inv_corp_bonds_price: f64,
    int_inv_corp_bonds_income: f64,
    high_yield_corp_bonds_price: f64,
    high_yield_corp_bonds_income: f64,
    short_govt_bonds_income: f64,
}

/// Replicates `scenario_clickhouse::goes_column_value`: a linear `&str` match
/// over all 28 GOES asset columns. This is exactly what the production `eval`
/// closure dispatches through, so the string-match cost is represented.
#[inline(never)]
fn goes_column_value(row: &Row, col: &str) -> Option<f64> {
    let v = match col {
        "short_inv_corp_bonds_price" => row.short_inv_corp_bonds_price,
        "short_inv_corp_bonds_income" => row.short_inv_corp_bonds_income,
        "int_inv_corp_bonds_price" => row.int_inv_corp_bonds_price,
        "int_inv_corp_bonds_income" => row.int_inv_corp_bonds_income,
        "high_yield_corp_bonds_price" => row.high_yield_corp_bonds_price,
        "high_yield_corp_bonds_income" => row.high_yield_corp_bonds_income,
        "short_govt_bonds_income" => row.short_govt_bonds_income,
        // The remaining 21 GOES columns: present so the match arm count and
        // the early-vs-late dispatch profile mirror production. Values unused.
        "int_govt_bonds_price"
        | "int_govt_bonds_income"
        | "long_inv_corp_bonds_price"
        | "long_inv_corp_bonds_income"
        | "money_market_price"
        | "money_market_income"
        | "short_govt_bonds_price"
        | "long_govt_bonds_price"
        | "long_govt_bonds_income"
        | "large_cap_price"
        | "large_cap_income"
        | "small_cap_price"
        | "small_cap_income"
        | "aggressive_us_equity_price"
        | "aggressive_us_equity_income"
        | "mid_cap_price"
        | "mid_cap_income"
        | "aggressive_foreign_equity_price"
        | "aggressive_foreign_equity_income"
        | "international_diversified_equity_price"
        | "international_diversified_equity_income" => 0.0,
        _ => return None,
    };
    Some(v)
}

/// Non-allocating reference implementation: resolve each term to a pair of
/// closures reading the row field directly, ONCE, before the row loop. This is
/// the shape an index-resolved `eval` would take. Used only to bound the
/// achievable speedup — it is not production code.
struct ResolvedTerm {
    price: fn(&Row) -> f64,
    income: fn(&Row) -> f64,
    weight: f64,
}

fn eval_resolved(terms: &[ResolvedTerm], row: &Row) -> f64 {
    terms
        .iter()
        .map(|t| t.weight * ((t.price)(row) + (t.income)(row)))
        .sum()
}

/// The PRE-FIX `eval` body: builds each column name with `format!` (a heap
/// `String`) before dispatching through the `&str` match. Retained as the lower
/// baseline — it documents the allocation that the production `eval` removed and
/// guards against silently reintroducing it (a regression would close the gap
/// between `production_eval` and this). Mirrors the old `price_col`/`income_col`.
fn eval_legacy_alloc(blend: &GoesBlend, row: &Row) -> f64 {
    let k = if blend.annualize { 12.0 } else { 1.0 };
    let get = |c: &str| goes_column_value(row, c).unwrap_or(0.0);
    let sum: f64 = blend
        .terms
        .iter()
        .map(|t| {
            t.weight * (get(&format!("{}_price", t.class)) + get(&format!("{}_income", t.class)))
        })
        .sum();
    k * sum
}

fn earned_rate_blend() -> GoesBlend {
    // The 40/40/20 IG/IG/HY earned-rate blend from the design doc.
    GoesBlend {
        measure: BlendMeasure::TotalReturn,
        terms: vec![
            BlendTerm {
                class: "short_inv_corp_bonds".to_string(),
                govt: None,
                weight: 0.40,
            },
            BlendTerm {
                class: "int_inv_corp_bonds".to_string(),
                govt: None,
                weight: 0.40,
            },
            BlendTerm {
                class: "high_yield_corp_bonds".to_string(),
                govt: None,
                weight: 0.20,
            },
        ],
        annualize: false,
    }
}

fn sample_row() -> Row {
    Row {
        short_inv_corp_bonds_price: 0.0021,
        short_inv_corp_bonds_income: 0.0031,
        int_inv_corp_bonds_price: 0.0018,
        int_inv_corp_bonds_income: 0.0035,
        high_yield_corp_bonds_price: -0.0005,
        high_yield_corp_bonds_income: 0.0052,
        short_govt_bonds_income: 0.0019,
    }
}

fn resolved_terms() -> Vec<ResolvedTerm> {
    vec![
        ResolvedTerm {
            price: |r| r.short_inv_corp_bonds_price,
            income: |r| r.short_inv_corp_bonds_income,
            weight: 0.40,
        },
        ResolvedTerm {
            price: |r| r.int_inv_corp_bonds_price,
            income: |r| r.int_inv_corp_bonds_income,
            weight: 0.40,
        },
        ResolvedTerm {
            price: |r| r.high_yield_corp_bonds_price,
            income: |r| r.high_yield_corp_bonds_income,
            weight: 0.20,
        },
    ]
}

fn bench_single_eval(c: &mut Criterion) {
    let blend = earned_rate_blend();
    let resolved = resolved_terms();
    let row = sample_row();

    // Correctness guard: all three paths must agree before we time them.
    let a = blend.eval(|col| goes_column_value(&row, col));
    let b = eval_resolved(&resolved, &row);
    let d = eval_legacy_alloc(&blend, &row);
    assert!(
        (a - b).abs() < 1e-12,
        "index-resolved path disagrees: {a} vs {b}"
    );
    assert!(
        (a - d).abs() < 1e-12,
        "legacy-alloc path disagrees: {a} vs {d}"
    );

    let mut group = c.benchmark_group("derived_blend_single_eval");

    // The real production method (zero-alloc since the derived-blend perf fix).
    group.bench_function("production_eval", |bch| {
        bch.iter(|| black_box(blend.eval(|col| goes_column_value(black_box(&row), col))))
    });

    // Lower baseline: the pre-fix `format!`-allocating body. Gap to
    // `production_eval` is the allocation we removed (~86% of eval cost).
    group.bench_function("legacy_format_alloc", |bch| {
        bch.iter(|| black_box(eval_legacy_alloc(black_box(&blend), black_box(&row))))
    });

    // Upper ceiling: index-resolved, no string match. Documents the remaining
    // ~13% we deliberately did NOT chase (would couple the pure layer to the
    // GOES column catalog for a one-time load cost).
    group.bench_function("index_resolved_no_alloc", |bch| {
        bch.iter(|| black_box(eval_resolved(black_box(&resolved), black_box(&row))))
    });

    group.finish();
}

fn bench_load_path(c: &mut Criterion) {
    let blend = earned_rate_blend();
    let resolved = resolved_terms();
    let row = sample_row();

    let mut group = c.benchmark_group("derived_blend_load_path");
    // Simulate the per-row evaluation across realistic row counts. 12M is the
    // full-run figure; the smaller sizes show the linear scaling.
    for rows in [100_000u64, 1_000_000, 12_000_000] {
        group.throughput(Throughput::Elements(rows));

        group.bench_with_input(
            BenchmarkId::new("production_eval", rows),
            &rows,
            |bch, &n| {
                bch.iter(|| {
                    let mut acc = 0.0;
                    for _ in 0..n {
                        acc += blend.eval(|col| goes_column_value(black_box(&row), col));
                    }
                    black_box(acc)
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("legacy_format_alloc", rows),
            &rows,
            |bch, &n| {
                bch.iter(|| {
                    let mut acc = 0.0;
                    for _ in 0..n {
                        acc += eval_legacy_alloc(black_box(&blend), black_box(&row));
                    }
                    black_box(acc)
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("index_resolved_no_alloc", rows),
            &rows,
            |bch, &n| {
                bch.iter(|| {
                    let mut acc = 0.0;
                    for _ in 0..n {
                        acc += eval_resolved(black_box(&resolved), black_box(&row));
                    }
                    black_box(acc)
                })
            },
        );
    }
    group.finish();
}

criterion_group!(benches, bench_single_eval, bench_load_path);
criterion_main!(benches);
