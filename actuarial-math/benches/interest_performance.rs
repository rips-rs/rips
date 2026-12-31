//! Interest Rate Calculation Performance Benchmarks
//!
//! Benchmarks for interest rate operations including:
//! - Present value and accumulation factors
//! - Annuity calculations (immediate, due, deferred)
//! - Rate conversions (effective, nominal, force of interest)
//! - Day count conventions

use actuarial_math::interest::{
    DayCountConvention, accumulation_factor, annuity_due, annuity_immediate, continuous_annuity,
    decreasing_annuity, deferred_annuity, discount_from_accumulation, effective_from_nominal,
    force_of_interest, increasing_annuity, nominal_from_effective, perpetuity, perpetuity_due,
    present_value_factor,
};
use chrono::NaiveDate;
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;

/// Benchmark present value and accumulation factor calculations
fn bench_time_value_factors(c: &mut Criterion) {
    let mut group = c.benchmark_group("time_value_factors");

    // Single calculations
    group.bench_function("present_value_single", |b| {
        b.iter(|| black_box(present_value_factor(black_box(0.05), black_box(10.0))))
    });

    group.bench_function("accumulation_single", |b| {
        b.iter(|| black_box(accumulation_factor(black_box(0.05), black_box(10.0))))
    });

    group.bench_function("discount_from_accumulation", |b| {
        b.iter(|| black_box(discount_from_accumulation(black_box(0.05))))
    });

    // Batch calculations - simulating a projection over many periods
    for size in [100, 1_000, 10_000, 100_000].iter() {
        group.throughput(Throughput::Elements(*size as u64));

        group.bench_with_input(
            BenchmarkId::new("present_value_batch", size),
            size,
            |b, &size| {
                let periods: Vec<f64> = (1..=size).map(|i| i as f64).collect();
                let rate = 0.05;

                b.iter(|| {
                    let results: Vec<f64> = periods
                        .iter()
                        .filter_map(|&t| present_value_factor(rate, t).ok())
                        .collect();
                    black_box(results)
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("accumulation_batch", size),
            size,
            |b, &size| {
                let periods: Vec<f64> = (1..=size).map(|i| i as f64).collect();
                let rate = 0.05;

                b.iter(|| {
                    let results: Vec<f64> = periods
                        .iter()
                        .filter_map(|&t| accumulation_factor(rate, t).ok())
                        .collect();
                    black_box(results)
                })
            },
        );
    }

    group.finish();
}

/// Benchmark annuity calculations
fn bench_annuity_calculations(c: &mut Criterion) {
    let mut group = c.benchmark_group("annuity_calculations");

    let rate = 0.05;

    // Basic annuities
    group.bench_function("annuity_immediate", |b| {
        b.iter(|| black_box(annuity_immediate(black_box(rate), black_box(20))))
    });

    group.bench_function("annuity_due", |b| {
        b.iter(|| black_box(annuity_due(black_box(rate), black_box(20))))
    });

    group.bench_function("perpetuity", |b| {
        b.iter(|| black_box(perpetuity(black_box(rate))))
    });

    group.bench_function("perpetuity_due", |b| {
        b.iter(|| black_box(perpetuity_due(black_box(rate))))
    });

    // Special annuities
    group.bench_function("deferred_annuity", |b| {
        b.iter(|| {
            black_box(deferred_annuity(
                black_box(rate),
                black_box(5),
                black_box(20),
            ))
        })
    });

    group.bench_function("increasing_annuity", |b| {
        b.iter(|| black_box(increasing_annuity(black_box(rate), black_box(20))))
    });

    group.bench_function("decreasing_annuity", |b| {
        b.iter(|| black_box(decreasing_annuity(black_box(rate), black_box(20))))
    });

    group.bench_function("continuous_annuity", |b| {
        b.iter(|| black_box(continuous_annuity(black_box(rate), black_box(20.0))))
    });

    // Batch annuity calculations (varying terms)
    for size in [100, 1_000, 10_000].iter() {
        group.throughput(Throughput::Elements(*size as u64));

        group.bench_with_input(
            BenchmarkId::new("annuity_immediate_batch", size),
            size,
            |b, &size| {
                let terms: Vec<u32> = (1..=size as u32).collect();

                b.iter(|| {
                    let results: Vec<f64> = terms
                        .iter()
                        .filter_map(|&n| annuity_immediate(rate, n).ok())
                        .collect();
                    black_box(results)
                })
            },
        );

        // Varying rates scenario (yield curve)
        group.bench_with_input(
            BenchmarkId::new("annuity_varying_rates", size),
            size,
            |b, &size| {
                let scenarios: Vec<(f64, u32)> = (0..size)
                    .map(|i| {
                        let rate = 0.02 + (i as f64 / size as f64) * 0.06; // 2% to 8%
                        let term = 1 + (i % 30) as u32;
                        (rate, term)
                    })
                    .collect();

                b.iter(|| {
                    let results: Vec<f64> = scenarios
                        .iter()
                        .filter_map(|(r, n)| annuity_immediate(*r, *n).ok())
                        .collect();
                    black_box(results)
                })
            },
        );
    }

    group.finish();
}

/// Benchmark rate conversions
fn bench_rate_conversions(c: &mut Criterion) {
    let mut group = c.benchmark_group("rate_conversions");

    // Single conversions
    group.bench_function("effective_from_nominal", |b| {
        b.iter(|| black_box(effective_from_nominal(black_box(0.12), black_box(12))))
    });

    group.bench_function("nominal_from_effective", |b| {
        b.iter(|| black_box(nominal_from_effective(black_box(0.1268), black_box(12))))
    });

    group.bench_function("force_of_interest", |b| {
        b.iter(|| black_box(force_of_interest(black_box(0.05))))
    });

    // Batch conversions (common in yield curve construction)
    for size in [100, 1_000, 10_000].iter() {
        group.throughput(Throughput::Elements(*size as u64));

        group.bench_with_input(
            BenchmarkId::new("effective_from_nominal_batch", size),
            size,
            |b, &size| {
                let nominal_rates: Vec<f64> =
                    (0..size).map(|i| 0.01 + (i as f64 * 0.0001)).collect();

                b.iter(|| {
                    let results: Vec<f64> = nominal_rates
                        .iter()
                        .filter_map(|&r| effective_from_nominal(r, 12).ok())
                        .collect();
                    black_box(results)
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("force_of_interest_batch", size),
            size,
            |b, &size| {
                let rates: Vec<f64> = (0..size).map(|i| 0.01 + (i as f64 * 0.0001)).collect();

                b.iter(|| {
                    let results: Vec<f64> = rates
                        .iter()
                        .filter_map(|&r| force_of_interest(r).ok())
                        .collect();
                    black_box(results)
                })
            },
        );
    }

    group.finish();
}

/// Benchmark day count conventions
fn bench_day_count_conventions(c: &mut Criterion) {
    let mut group = c.benchmark_group("day_count_conventions");

    let start = NaiveDate::from_ymd_opt(2024, 1, 15).unwrap();
    let end = NaiveDate::from_ymd_opt(2024, 7, 15).unwrap();

    // Individual conventions
    group.bench_function("thirty_360", |b| {
        b.iter(|| black_box(DayCountConvention::Thirty360.year_fraction(start, end)))
    });

    group.bench_function("actual_360", |b| {
        b.iter(|| black_box(DayCountConvention::Actual360.year_fraction(start, end)))
    });

    group.bench_function("actual_365", |b| {
        b.iter(|| black_box(DayCountConvention::Actual365.year_fraction(start, end)))
    });

    group.bench_function("actual_actual", |b| {
        b.iter(|| black_box(DayCountConvention::ActualActual.year_fraction(start, end)))
    });

    group.bench_function("actual_365_25", |b| {
        b.iter(|| black_box(DayCountConvention::Actual36525.year_fraction(start, end)))
    });

    // Batch calculations (accrued interest calculations)
    for size in [100, 1_000, 10_000].iter() {
        group.throughput(Throughput::Elements(*size as u64));

        group.bench_with_input(
            BenchmarkId::new("actual_365_batch", size),
            size,
            |b, &size| {
                let date_pairs: Vec<(NaiveDate, NaiveDate)> = (0..size)
                    .map(|i| {
                        let start_day = 1 + (i % 28) as u32;
                        let end_day = 1 + ((i + 15) % 28) as u32;
                        let start_month = 1 + (i % 12) as u32;
                        let end_month = 1 + ((i + 6) % 12) as u32;
                        let start = NaiveDate::from_ymd_opt(2024, start_month, start_day).unwrap();
                        let end = NaiveDate::from_ymd_opt(2025, end_month, end_day).unwrap();
                        (start, end)
                    })
                    .collect();

                b.iter(|| {
                    let results: Vec<f64> = date_pairs
                        .iter()
                        .filter_map(|(s, e)| {
                            DayCountConvention::Actual365.year_fraction(*s, *e).ok()
                        })
                        .collect();
                    black_box(results)
                })
            },
        );
    }

    group.finish();
}

/// Benchmark combined interest calculations (NPV calculation scenario)
fn bench_npv_calculation(c: &mut Criterion) {
    let mut group = c.benchmark_group("npv_calculation");

    // NPV of a series of cash flows
    for size in [12, 120, 360, 1200].iter() {
        // Monthly payments for 1, 10, 30, 100 years
        group.throughput(Throughput::Elements(*size as u64));

        group.bench_with_input(BenchmarkId::new("monthly_npv", size), size, |b, &size| {
            let cash_flows: Vec<f64> = (0..size).map(|_| 1000.0).collect();
            let monthly_rate = 0.05 / 12.0;

            b.iter(|| {
                let npv: f64 = cash_flows
                    .iter()
                    .enumerate()
                    .map(|(i, &cf)| {
                        cf * present_value_factor(monthly_rate, (i + 1) as f64).unwrap_or(0.0)
                    })
                    .sum();
                black_box(npv)
            })
        });

        // NPV with varying discount rates (term structure)
        group.bench_with_input(
            BenchmarkId::new("term_structure_npv", size),
            size,
            |b, &size| {
                let cash_flows: Vec<f64> = (0..size).map(|_| 1000.0).collect();
                // Upward sloping yield curve
                let rates: Vec<f64> = (0..size)
                    .map(|i| 0.03 + (i as f64 / size as f64) * 0.03)
                    .collect();

                b.iter(|| {
                    let npv: f64 = cash_flows
                        .iter()
                        .zip(rates.iter())
                        .enumerate()
                        .map(|(i, (&cf, &rate))| {
                            cf * present_value_factor(rate / 12.0, (i + 1) as f64).unwrap_or(0.0)
                        })
                        .sum();
                    black_box(npv)
                })
            },
        );
    }

    group.finish();
}

criterion_group!(
    benches,
    bench_time_value_factors,
    bench_annuity_calculations,
    bench_rate_conversions,
    bench_day_count_conventions,
    bench_npv_calculation,
);

criterion_main!(benches);
