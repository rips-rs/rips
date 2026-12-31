//! Per-row cost of materialising a `GeneratedMonth.yield_curve`.
//!
//! The GOES loader (`scenario_clickhouse::goes_row_to_month`) builds a
//! `Vec<(u32, f64)>` of 33 `(tenor, rate)` pairs per row — ~12M rows for a
//! full GOES set. This bench measures that construction against two
//! alternatives to quantify (a) whether the current `.collect()` is already
//! optimal, and (b) the achievable win if the constant tenor keys were dropped
//! and only the 33 `f64` rates stored per month.
//!
//! Faithfully mirrors the production shape: 33 fixed tenor keys, an accessor
//! per tenor reading from a row-like source, `as f64` widening.

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;

/// Stand-in for the 33 GOES spot tenors in months (1m .. 360m), matching
/// `GOES_SPOT_TENORS`'s length and key spacing closely enough for cost.
const TENORS: [u32; 33] = [
    1, 3, 6, 12, 24, 36, 48, 60, 72, 84, 96, 108, 120, 132, 144, 156, 168, 180, 192, 204, 216, 228,
    240, 252, 264, 276, 288, 300, 312, 324, 336, 348, 360,
];

/// A row-like source of 33 f32 spot rates (GOES rows store f32, widened to f64).
#[derive(Clone, Copy)]
struct Row {
    spots: [f32; 33],
}

fn sample_row() -> Row {
    let mut spots = [0.0f32; 33];
    for (i, s) in spots.iter_mut().enumerate() {
        *s = 0.02 + (i as f32) * 0.0005;
    }
    Row { spots }
}

/// Current production shape: collect 33 `(tenor, rate)` pairs into a heap `Vec`.
fn build_vec_pairs(row: &Row) -> Vec<(u32, f64)> {
    TENORS
        .iter()
        .enumerate()
        .map(|(i, t)| (*t, row.spots[i] as f64))
        .collect()
}

/// Same data, but `Vec::with_capacity` + push — to confirm `.collect()` over a
/// fixed-size iterator already pre-allocates exact capacity (no win expected).
fn build_vec_with_capacity(row: &Row) -> Vec<(u32, f64)> {
    let mut v = Vec::with_capacity(33);
    for (i, t) in TENORS.iter().enumerate() {
        v.push((*t, row.spots[i] as f64));
    }
    v
}

/// Keys-dropped alternative: store only the 33 `f64` rates inline (no heap
/// allocation, no redundant per-row tenor keys). The tenor keys would live once
/// globally (TENORS). This is the shape an architectural fix would take.
fn build_array_values(row: &Row) -> [f64; 33] {
    let mut a = [0.0f64; 33];
    for (i, slot) in a.iter_mut().enumerate() {
        *slot = row.spots[i] as f64;
    }
    a
}

fn bench_build(c: &mut Criterion) {
    let row = sample_row();

    // Correctness: the value legs must agree across shapes.
    let v = build_vec_pairs(&row);
    let a = build_array_values(&row);
    assert_eq!(v.len(), 33);
    for i in 0..33 {
        assert!((v[i].1 - a[i]).abs() < 1e-12);
    }

    let mut g = c.benchmark_group("yield_curve_build_single");
    g.bench_function("vec_pairs_collect", |b| {
        b.iter(|| black_box(build_vec_pairs(black_box(&row))))
    });
    g.bench_function("vec_pairs_with_capacity", |b| {
        b.iter(|| black_box(build_vec_with_capacity(black_box(&row))))
    });
    g.bench_function("array_values_no_alloc", |b| {
        b.iter(|| black_box(build_array_values(black_box(&row))))
    });
    g.finish();

    // Load-path scale: per-row build across realistic row counts.
    let mut gl = c.benchmark_group("yield_curve_build_load");
    for rows in [1_000_000u64, 12_000_000] {
        gl.throughput(Throughput::Elements(rows));
        gl.bench_with_input(
            criterion::BenchmarkId::new("vec_pairs_collect", rows),
            &rows,
            |b, &n| {
                b.iter(|| {
                    let mut acc = 0.0;
                    for _ in 0..n {
                        let v = build_vec_pairs(black_box(&row));
                        acc += v[16].1;
                    }
                    black_box(acc)
                })
            },
        );
        gl.bench_with_input(
            criterion::BenchmarkId::new("array_values_no_alloc", rows),
            &rows,
            |b, &n| {
                b.iter(|| {
                    let mut acc = 0.0;
                    for _ in 0..n {
                        let a = build_array_values(black_box(&row));
                        acc += a[16];
                    }
                    black_box(acc)
                })
            },
        );
    }
    gl.finish();
}

criterion_group!(benches, bench_build);
criterion_main!(benches);
