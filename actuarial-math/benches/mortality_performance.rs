//! Mortality Calculation Performance Benchmarks
//!
//! Benchmarks for mortality table operations including:
//! - Base rate lookups
//! - Precomputed table creation with adjustments
//! - Underwriting adjustment application
//! - Batch lookups

use actuarial_math::mortality::{
    AdjustmentType, AgeRange, FlatExtra, MortalityAdjustment, MortalityAssumptionSet,
    MortalityLookupParams, MortalityTable, PrecomputedMortalityTable, UnderwritingAdjustments,
};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;

/// Create a realistic mortality table for benchmarking
fn create_benchmark_table() -> MortalityTable {
    // Create a table spanning ages 20-85 with 40 policy years
    // This gives 66 ages * 40 years = 2,640 rates
    let min_age = 20;
    let max_age = 85;
    let max_policy_year = 40;
    let select_period = 15;

    let num_ages = (max_age - min_age + 1) as usize;
    let num_rates = num_ages * max_policy_year as usize;

    // Generate realistic mortality rates (Gompertz-like curve)
    let mut rates = Vec::with_capacity(num_rates);
    for age in min_age..=max_age {
        for year in 1..=max_policy_year {
            let attained_age = age + year - 1;
            // Gompertz approximation: q_x ≈ 0.00003 * exp(0.09 * x)
            let base_rate = 0.00003 * (0.09 * attained_age as f64).exp();
            // Apply select factor for early policy years
            let select_factor = if year <= select_period {
                0.7 + 0.3 * (year as f64 / select_period as f64)
            } else {
                1.0
            };
            rates.push((base_rate * select_factor).min(1.0));
        }
    }

    MortalityTable::new(rates, min_age, max_age, max_policy_year, select_period)
}

/// Benchmark basic mortality table lookups
fn bench_base_rate_lookup(c: &mut Criterion) {
    let table = create_benchmark_table();
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);

    let mut group = c.benchmark_group("mortality_lookup");

    // Single lookup
    group.bench_function("single_lookup", |b| {
        b.iter(|| {
            let params = MortalityLookupParams::new(black_box(45), black_box(10));
            black_box(precomputed.base_rate(&params))
        })
    });

    // Batch lookups of various sizes
    for size in [100, 1_000, 10_000, 100_000].iter() {
        group.throughput(Throughput::Elements(*size as u64));
        group.bench_with_input(BenchmarkId::new("batch_lookup", size), size, |b, &size| {
            let params: Vec<MortalityLookupParams> = (0..size)
                .map(|i| {
                    let age = 20 + (i % 66) as u32;
                    let year = 1 + (i % 40) as u32;
                    MortalityLookupParams::new(age, year)
                })
                .collect();

            b.iter(|| {
                let results: Vec<Option<f64>> =
                    params.iter().map(|p| precomputed.base_rate(p)).collect();
                black_box(results)
            })
        });
    }

    group.finish();
}

/// Benchmark precomputed table creation with adjustments
fn bench_precomputed_creation(c: &mut Criterion) {
    let table = create_benchmark_table();

    let mut group = c.benchmark_group("precomputed_creation");

    // No adjustments
    group.bench_function("no_adjustments", |b| {
        b.iter(|| {
            black_box(PrecomputedMortalityTable::from_base_and_adjustments(
                &table,
                &[],
            ))
        })
    });

    // Single multiplicative adjustment
    let single_adj = vec![MortalityAdjustment::new(
        "Experience".to_string(),
        AdjustmentType::OverallFactor(0.95),
    )];
    group.bench_function("single_multiplicative", |b| {
        b.iter(|| {
            black_box(PrecomputedMortalityTable::from_base_and_adjustments(
                &table,
                &single_adj,
            ))
        })
    });

    // Multiple adjustments (realistic scenario)
    let multi_adj = vec![
        MortalityAdjustment::new(
            "Experience".to_string(),
            AdjustmentType::OverallFactor(0.92),
        ),
        MortalityAdjustment::new("Margin".to_string(), AdjustmentType::OverallFactor(1.05)),
        MortalityAdjustment::new(
            "Trend".to_string(),
            AdjustmentType::AdditiveConstant(-0.0001),
        ),
    ];
    group.bench_function("multiple_adjustments", |b| {
        b.iter(|| {
            black_box(PrecomputedMortalityTable::from_base_and_adjustments(
                &table, &multi_adj,
            ))
        })
    });

    // Age-specific adjustments
    let age_adj = vec![MortalityAdjustment::new(
        "AgeGroup".to_string(),
        AdjustmentType::AdditiveByAgeGroup(vec![
            (AgeRange::new(20, 40), 0.0001),
            (AgeRange::new(41, 60), 0.0002),
            (AgeRange::new(61, 85), 0.0003),
        ]),
    )];
    group.bench_function("age_group_adjustments", |b| {
        b.iter(|| {
            black_box(PrecomputedMortalityTable::from_base_and_adjustments(
                &table, &age_adj,
            ))
        })
    });

    group.finish();
}

/// Benchmark underwriting adjustment application
fn bench_underwriting_adjustments(c: &mut Criterion) {
    let table = create_benchmark_table();
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    let assumptions = MortalityAssumptionSet::new(precomputed);

    let mut group = c.benchmark_group("underwriting");

    // Standard underwriting (no adjustments)
    let standard_uw = UnderwritingAdjustments::new(1.0, vec![]);
    group.bench_function("standard", |b| {
        b.iter(|| {
            black_box(actuarial_math::mortality::get_effective_mortality_rate(
                &assumptions,
                Some(&standard_uw),
                black_box(45),
                black_box(10),
                None,
            ))
        })
    });

    // Substandard rating only
    let substandard_uw = UnderwritingAdjustments::new(1.50, vec![]);
    group.bench_function("substandard_150", |b| {
        b.iter(|| {
            black_box(actuarial_math::mortality::get_effective_mortality_rate(
                &assumptions,
                Some(&substandard_uw),
                black_box(45),
                black_box(10),
                None,
            ))
        })
    });

    // Complex underwriting with flat extras
    let complex_uw = UnderwritingAdjustments::new(
        1.25,
        vec![
            FlatExtra::new(2.50, 10),
            FlatExtra::new(1.00, 5),
            FlatExtra::new(0.50, 3),
        ],
    );
    group.bench_function("complex_with_flat_extras", |b| {
        b.iter(|| {
            black_box(actuarial_math::mortality::get_effective_mortality_rate(
                &assumptions,
                Some(&complex_uw),
                black_box(45),
                black_box(5),
                None,
            ))
        })
    });

    // Batch underwriting application
    for size in [1_000, 10_000, 100_000].iter() {
        group.throughput(Throughput::Elements(*size as u64));
        group.bench_with_input(BenchmarkId::new("batch_complex", size), size, |b, &size| {
            let policies: Vec<(u32, u32)> = (0..size)
                .map(|i| {
                    let age = 25 + (i % 50) as u32;
                    let year = 1 + (i % 30) as u32;
                    (age, year)
                })
                .collect();

            b.iter(|| {
                let results: Vec<Option<f64>> = policies
                    .iter()
                    .map(|(age, year)| {
                        actuarial_math::mortality::get_effective_mortality_rate(
                            &assumptions,
                            Some(&complex_uw),
                            *age,
                            *year,
                            None,
                        )
                    })
                    .collect();
                black_box(results)
            })
        });
    }

    group.finish();
}

/// Benchmark full mortality rate calculation pipeline
fn bench_full_mortality_pipeline(c: &mut Criterion) {
    let mut group = c.benchmark_group("mortality_pipeline");

    // Measure end-to-end performance: table creation + lookups
    for policy_count in [1_000, 10_000, 100_000].iter() {
        group.throughput(Throughput::Elements(*policy_count as u64));
        group.bench_with_input(
            BenchmarkId::new("end_to_end", policy_count),
            policy_count,
            |b, &count| {
                // Setup: create table and assumptions
                let table = create_benchmark_table();
                let adjustments = vec![
                    MortalityAdjustment::new(
                        "Experience".to_string(),
                        AdjustmentType::OverallFactor(0.95),
                    ),
                    MortalityAdjustment::new(
                        "Margin".to_string(),
                        AdjustmentType::OverallFactor(1.03),
                    ),
                ];
                let precomputed =
                    PrecomputedMortalityTable::from_base_and_adjustments(&table, &adjustments);
                let assumptions = MortalityAssumptionSet::new(precomputed);

                let underwriting =
                    UnderwritingAdjustments::new(1.15, vec![FlatExtra::new(1.50, 5)]);

                let policies: Vec<(u32, u32)> = (0..count)
                    .map(|i| {
                        let age = 25 + (i % 50) as u32;
                        let year = 1 + (i % 30) as u32;
                        (age, year)
                    })
                    .collect();

                b.iter(|| {
                    let results: Vec<Option<f64>> = policies
                        .iter()
                        .map(|(age, year)| {
                            actuarial_math::mortality::get_effective_mortality_rate(
                                &assumptions,
                                Some(&underwriting),
                                *age,
                                *year,
                                None,
                            )
                        })
                        .collect();
                    black_box(results)
                })
            },
        );
    }

    group.finish();
}

criterion_group!(
    benches,
    bench_base_rate_lookup,
    bench_precomputed_creation,
    bench_underwriting_adjustments,
    bench_full_mortality_pipeline,
);

criterion_main!(benches);
