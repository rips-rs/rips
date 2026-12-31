//! Parallel Processing Scaling Benchmarks
//!
//! Benchmarks for parallel processing infrastructure including:
//! - Batch processing throughput
//! - Scaling efficiency with workload size
//! - Parallel vs sequential comparison
//! - Progress tracking overhead

use actuarial_math::parallel::{
    CacheAligned, ProgressTracker, process_in_batches, process_with_preallocated,
};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use rayon::prelude::*;
use std::hint::black_box;

/// A moderately expensive computation to benchmark (simulates actuarial calculation)
fn expensive_calculation(input: &i64) -> f64 {
    let x = *input as f64;
    // Simulate a non-trivial calculation
    let mut result = x;
    for _ in 0..10 {
        result = (result * 1.00005).sin() * 1000.0 + result.cos();
    }
    result
}

/// A lightweight computation
fn lightweight_calculation(input: &i64) -> f64 {
    (*input as f64) * 1.05
}

/// Benchmark process_in_batches function
fn bench_process_in_batches(c: &mut Criterion) {
    let mut group = c.benchmark_group("process_in_batches");

    for size in [100, 1_000, 10_000, 100_000, 1_000_000].iter() {
        let items: Vec<i64> = (0..*size).collect();

        group.throughput(Throughput::Elements(*size as u64));

        // Expensive calculation
        group.bench_with_input(BenchmarkId::new("expensive", size), &items, |b, items| {
            b.iter(|| {
                let results = process_in_batches(items, |batch| {
                    batch.iter().map(expensive_calculation).collect()
                });
                black_box(results)
            })
        });

        // Lightweight calculation
        group.bench_with_input(BenchmarkId::new("lightweight", size), &items, |b, items| {
            b.iter(|| {
                let results = process_in_batches(items, |batch| {
                    batch.iter().map(lightweight_calculation).collect()
                });
                black_box(results)
            })
        });
    }

    group.finish();
}

/// Benchmark process_with_preallocated function
fn bench_process_with_preallocated(c: &mut Criterion) {
    let mut group = c.benchmark_group("process_with_preallocated");

    for size in [1_000, 10_000, 100_000, 1_000_000].iter() {
        let items: Vec<i64> = (0..*size).collect();

        group.throughput(Throughput::Elements(*size as u64));

        group.bench_with_input(BenchmarkId::new("expensive", size), &items, |b, items| {
            b.iter(|| {
                let results = process_with_preallocated(items, Vec::new(), expensive_calculation);
                black_box(results)
            })
        });
    }

    group.finish();
}

/// Benchmark parallel vs sequential comparison
fn bench_parallel_vs_sequential(c: &mut Criterion) {
    let mut group = c.benchmark_group("parallel_vs_sequential");

    for size in [1_000, 10_000, 100_000].iter() {
        let items: Vec<i64> = (0..*size).collect();

        group.throughput(Throughput::Elements(*size as u64));

        // Sequential processing
        group.bench_with_input(BenchmarkId::new("sequential", size), &items, |b, items| {
            b.iter(|| {
                let results: Vec<f64> = items.iter().map(expensive_calculation).collect();
                black_box(results)
            })
        });

        // Parallel processing with rayon directly
        group.bench_with_input(
            BenchmarkId::new("parallel_rayon", size),
            &items,
            |b, items| {
                b.iter(|| {
                    let results: Vec<f64> = items.par_iter().map(expensive_calculation).collect();
                    black_box(results)
                })
            },
        );

        // Our parallel infrastructure
        group.bench_with_input(
            BenchmarkId::new("parallel_batches", size),
            &items,
            |b, items| {
                b.iter(|| {
                    let results = process_in_batches(items, |batch| {
                        batch.iter().map(expensive_calculation).collect()
                    });
                    black_box(results)
                })
            },
        );
    }

    group.finish();
}

/// Benchmark different thresholds
fn bench_threshold_impact(c: &mut Criterion) {
    let mut group = c.benchmark_group("threshold_impact");

    let items: Vec<i64> = (0..10_000).collect();
    group.throughput(Throughput::Elements(items.len() as u64));

    // Force sequential (threshold above item count)
    group.bench_function("forced_sequential", |b| {
        // Temporarily set high threshold
        // SAFETY: criterion runs benches on the main thread; no concurrent env access.
        unsafe { std::env::set_var("ACTUARIAL_PARALLEL_THRESHOLD", "100000") };
        b.iter(|| {
            let results = process_in_batches(&items, |batch| {
                batch.iter().map(expensive_calculation).collect()
            });
            black_box(results)
        });
        // SAFETY: criterion runs benches on the main thread; no concurrent env access.
        unsafe { std::env::remove_var("ACTUARIAL_PARALLEL_THRESHOLD") };
    });

    // Force parallel (threshold of 1)
    group.bench_function("forced_parallel", |b| {
        // SAFETY: criterion runs benches on the main thread; no concurrent env access.
        unsafe { std::env::set_var("ACTUARIAL_PARALLEL_THRESHOLD", "1") };
        b.iter(|| {
            let results = process_in_batches(&items, |batch| {
                batch.iter().map(expensive_calculation).collect()
            });
            black_box(results)
        });
        // SAFETY: criterion runs benches on the main thread; no concurrent env access.
        unsafe { std::env::remove_var("ACTUARIAL_PARALLEL_THRESHOLD") };
    });

    group.finish();
}

/// Benchmark progress tracking overhead
fn bench_progress_tracking(c: &mut Criterion) {
    let mut group = c.benchmark_group("progress_tracking");

    for size in [10_000, 100_000, 1_000_000].iter() {
        group.throughput(Throughput::Elements(*size as u64));

        // Without progress tracking
        group.bench_with_input(
            BenchmarkId::new("without_tracking", size),
            size,
            |b, &size| {
                let items: Vec<i64> = (0..size).collect();
                b.iter(|| {
                    let results: Vec<f64> = items.par_iter().map(lightweight_calculation).collect();
                    black_box(results)
                })
            },
        );

        // With progress tracking
        group.bench_with_input(BenchmarkId::new("with_tracking", size), size, |b, &size| {
            let items: Vec<i64> = (0..size).collect();
            b.iter(|| {
                let tracker = ProgressTracker::new(size as usize);
                let results: Vec<f64> = items
                    .par_iter()
                    .map(|x| {
                        let result = lightweight_calculation(x);
                        tracker.increment();
                        result
                    })
                    .collect();
                black_box(results)
            })
        });
    }

    group.finish();
}

/// Benchmark cache alignment impact
fn bench_cache_alignment(c: &mut Criterion) {
    let mut group = c.benchmark_group("cache_alignment");

    // Create items for parallel reduction
    let size = 1_000_000usize;

    group.throughput(Throughput::Elements(size as u64));

    // Standard parallel fold
    group.bench_function("standard_fold", |b| {
        let items: Vec<i64> = (0..size as i64).collect();
        b.iter(|| {
            let sum: f64 = items.par_iter().map(lightweight_calculation).sum();
            black_box(sum)
        })
    });

    // With cache-aligned intermediate storage pattern
    group.bench_function("cache_aligned_fold", |b| {
        let items: Vec<i64> = (0..size as i64).collect();
        b.iter(|| {
            let sum: f64 = items
                .par_chunks(10_000)
                .map(|chunk| {
                    let aligned =
                        CacheAligned::new(chunk.iter().map(lightweight_calculation).sum::<f64>());
                    *aligned.inner()
                })
                .sum();
            black_box(sum)
        })
    });

    group.finish();
}

/// Benchmark varying chunk sizes
fn bench_chunk_sizes(c: &mut Criterion) {
    let mut group = c.benchmark_group("chunk_sizes");

    let items: Vec<i64> = (0..100_000).collect();
    group.throughput(Throughput::Elements(items.len() as u64));

    for chunk_size in [100, 1_000, 10_000, 25_000, 50_000].iter() {
        group.bench_with_input(
            BenchmarkId::new("chunk", chunk_size),
            chunk_size,
            |b, &chunk_size| {
                b.iter(|| {
                    let results: Vec<f64> = items
                        .par_chunks(chunk_size)
                        .flat_map(|chunk| {
                            chunk.iter().map(expensive_calculation).collect::<Vec<_>>()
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
    bench_process_in_batches,
    bench_process_with_preallocated,
    bench_parallel_vs_sequential,
    bench_threshold_impact,
    bench_progress_tracking,
    bench_cache_alignment,
    bench_chunk_sizes,
);

criterion_main!(benches);
