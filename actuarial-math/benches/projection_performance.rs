//! Projection Engine Performance Benchmarks
//!
//! Benchmarks for insurance product projection engines including:
//! - Term life projections
//! - Whole life projections
//! - Batch processing performance
//!
//! Mortality assumptions can be loaded from:
//! - Local files: `benches/data/synthetic_mortality.csv`, `benches/data/select_factors.csv`

use actuarial_math::fixed::FixedProductSpec;
use actuarial_math::fixed::{
    DiscountFactorCache, ProjectionAssumptions, TermLifeProduct, WholeLifeProduct,
    project_term_life, project_whole_life,
};
use actuarial_math::mortality::{
    AdjustmentType, FlatExtra, MortalityAdjustment, MortalityAssumptionSet, MortalityTable,
    PrecomputedMortalityTable, UnderwritingAdjustments,
};
use actuarial_math::policy_month::fund::{CoiMode, Fund, FundTerms, Loads};
use actuarial_math::policy_month::iswl::{CoiRateBasis, CoiRating, IswlSpec, monthly_coi_rates};
use actuarial_math::policy_month::{PolicyMonthState, PremiumTerms, step_month};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::hint::black_box;
use std::path::Path;

/// Load mortality rates from CSV file
/// Returns a HashMap of age -> qx (as decimal, not per 1000)
fn load_mortality_table(path: &Path) -> HashMap<u32, f64> {
    let content = fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("Failed to read mortality table from {:?}: {}", path, e));

    let mut rates = HashMap::new();
    for line in content.lines() {
        let line = line.trim();
        // Skip comments and header
        if line.is_empty() || line.starts_with('#') || line.starts_with("age") {
            continue;
        }
        let parts: Vec<&str> = line.split(',').collect();
        if parts.len() >= 2 {
            let age: u32 = parts[0]
                .trim()
                .parse()
                .expect("Invalid age in mortality file");
            let qx_per_1000: f64 = parts[1]
                .trim()
                .parse()
                .expect("Invalid qx in mortality file");
            rates.insert(age, qx_per_1000 / 1000.0); // Convert to decimal
        }
    }
    rates
}

/// Load select factors from CSV file
/// Returns a HashMap of policy_year -> factor
fn load_select_factors(path: &Path) -> HashMap<u32, f64> {
    let content = fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("Failed to read select factors from {:?}: {}", path, e));

    let mut factors = HashMap::new();
    for line in content.lines() {
        let line = line.trim();
        // Skip comments and header
        if line.is_empty() || line.starts_with('#') || line.starts_with("policy_year") {
            continue;
        }
        let parts: Vec<&str> = line.split(',').collect();
        if parts.len() >= 2 {
            let year: u32 = parts[0]
                .trim()
                .parse()
                .expect("Invalid year in select factors file");
            let factor: f64 = parts[1]
                .trim()
                .parse()
                .expect("Invalid factor in select factors file");
            factors.insert(year, factor);
        }
    }
    factors
}

/// Get the select factor for a given policy year
/// Returns 1.0 (ultimate) for years beyond the select period
fn get_select_factor(factors: &HashMap<u32, f64>, policy_year: u32) -> f64 {
    *factors.get(&policy_year).unwrap_or(&1.0)
}

/// Create mortality table from external data files
///
/// Reads:
/// - Base mortality rates from synthetic_mortality.csv
/// - Select period factors from select_factors.csv
fn create_benchmark_mortality_table() -> MortalityTable {
    // Determine the data directory path (relative to workspace root)
    let data_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("benches/data");

    let mortality_path = data_dir.join("synthetic_mortality.csv");
    let select_path = data_dir.join("select_factors.csv");

    let base_rates = load_mortality_table(&mortality_path);
    let select_factors = load_select_factors(&select_path);

    // Determine select period from loaded factors
    let select_period = *select_factors.keys().max().unwrap_or(&10);

    let min_age = 20;
    let max_age = 85;
    let max_policy_year = 40;

    let mut rates = Vec::with_capacity((max_age - min_age + 1) as usize * max_policy_year as usize);

    for age in min_age..=max_age {
        for year in 1..=max_policy_year {
            let attained_age = age + year - 1;

            // Get base rate from loaded table
            let base_qx = *base_rates.get(&attained_age).unwrap_or(&1.0);

            // Apply select factor
            let select_factor = get_select_factor(&select_factors, year);

            rates.push((base_qx * select_factor).min(1.0));
        }
    }

    MortalityTable::new(rates, min_age, max_age, max_policy_year, select_period)
}

/// Create mortality assumptions with company adjustments
fn create_mortality_assumptions() -> MortalityAssumptionSet {
    let table = create_benchmark_mortality_table();
    let adjustments = vec![
        MortalityAdjustment::new(
            "Experience".to_string(),
            AdjustmentType::OverallFactor(0.95),
        ),
        MortalityAdjustment::new("Margin".to_string(), AdjustmentType::OverallFactor(1.03)),
    ];
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &adjustments);
    MortalityAssumptionSet::new(precomputed)
}

/// Generate a batch of term life products for testing
fn generate_term_life_products(count: usize) -> Vec<TermLifeProduct> {
    (0..count)
        .map(|i| {
            let issue_age = 25 + (i % 40) as u32; // Ages 25-64
            let term = 10 + (i % 3) as u32 * 10; // 10, 20, or 30 year terms
            let face_amount = 100_000.0 + (i % 10) as f64 * 100_000.0; // 100K - 1M
            let premium = face_amount * 0.005 * (1.0 + (issue_age as f64 - 25.0) * 0.01);

            TermLifeProduct::new(
                format!("TERM_{:06}", i),
                issue_age,
                term,
                face_amount,
                premium,
            )
        })
        .collect()
}

/// Generate a batch of whole life products for testing
#[expect(dead_code)] // retained benchmark fixture, not wired into a current bench group
fn generate_whole_life_products(count: usize) -> Vec<WholeLifeProduct> {
    (0..count)
        .map(|i| {
            let issue_age = 25 + (i % 40) as u32;
            let face_amount = 50_000.0 + (i % 20) as f64 * 25_000.0; // 50K - 500K
            let premium = face_amount * 0.015 * (1.0 + (issue_age as f64 - 25.0) * 0.02);
            let premium_years = 20;

            WholeLifeProduct::new(
                format!("WL_{:06}", i),
                issue_age,
                face_amount,
                premium,
                premium_years,
            )
        })
        .collect()
}

/// Benchmark discount factor cache creation
fn bench_discount_cache(c: &mut Criterion) {
    let mut group = c.benchmark_group("discount_cache");

    for years in [20, 30, 50, 100].iter() {
        group.bench_with_input(BenchmarkId::new("create", years), years, |b, &years| {
            b.iter(|| black_box(DiscountFactorCache::new_annual(black_box(0.05), years)))
        });
    }

    // Benchmark lookups
    let cache = DiscountFactorCache::new_annual(0.05, 100).unwrap();
    group.bench_function("lookup_single", |b| {
        b.iter(|| black_box(cache.get_annual(black_box(25))))
    });

    group.throughput(Throughput::Elements(100));
    group.bench_function("lookup_100", |b| {
        b.iter(|| {
            let results: Vec<Option<f64>> = (0..100).map(|y| cache.get_annual(y)).collect();
            black_box(results)
        })
    });

    group.finish();
}

/// Benchmark term life projections
fn bench_term_life_projection(c: &mut Criterion) {
    let mut group = c.benchmark_group("term_life_projection");

    let mortality = create_mortality_assumptions();

    // Single projection benchmarks
    for term in [10, 20, 30].iter() {
        let product = TermLifeProduct::new("TERM_BENCH", 35, *term, 500_000.0, 750.0);
        let assumptions = ProjectionAssumptions::new(&mortality, 0.05);

        group.bench_with_input(
            BenchmarkId::new("single", term),
            &(&product, &assumptions),
            |b, (product, assumptions)| {
                b.iter(|| black_box(project_term_life(product, assumptions)))
            },
        );
    }

    // With underwriting
    let underwriting = UnderwritingAdjustments::new(1.25, vec![FlatExtra::new(2.50, 5)]);
    let product = TermLifeProduct::new("TERM_BENCH_UW", 35, 20, 500_000.0, 750.0);
    let assumptions = ProjectionAssumptions::new(&mortality, 0.05).with_underwriting(&underwriting);

    group.bench_function("single_with_underwriting", |b| {
        b.iter(|| black_box(project_term_life(&product, &assumptions)))
    });

    group.finish();
}

/// Benchmark whole life projections
fn bench_whole_life_projection(c: &mut Criterion) {
    let mut group = c.benchmark_group("whole_life_projection");

    let mortality = create_mortality_assumptions();

    // Maturity age from mortality table (last data point is age 99)
    const MATURITY_AGE: u32 = 99;

    // Single projection at different ages - project to maturity
    for age in [25, 35, 45, 55].iter() {
        let product = WholeLifeProduct::new("WL_BENCH", *age, 250_000.0, 3000.0, 20);
        let years_to_maturity = MATURITY_AGE - *age;
        let assumptions =
            ProjectionAssumptions::new(&mortality, 0.05).with_max_years(years_to_maturity);

        group.bench_with_input(
            BenchmarkId::new("single_age", age),
            &(&product, &assumptions),
            |b, (product, assumptions)| {
                b.iter(|| black_box(project_whole_life(product, assumptions)))
            },
        );
    }

    group.finish();
}

/// Benchmark batch term life projections
fn bench_batch_term_life(c: &mut Criterion) {
    let mut group = c.benchmark_group("batch_term_life");

    let mortality = create_mortality_assumptions();

    for batch_size in [10, 100, 1_000, 10_000].iter() {
        let products = generate_term_life_products(*batch_size);

        group.throughput(Throughput::Elements(*batch_size as u64));

        group.bench_with_input(
            BenchmarkId::new("sequential", batch_size),
            &products,
            |b, products| {
                b.iter(|| {
                    let assumptions = ProjectionAssumptions::new(&mortality, 0.05);
                    let res: Vec<_> = products
                        .iter()
                        .map(|p| project_term_life(p, &assumptions))
                        .collect();
                    black_box(res)
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("parallel", batch_size),
            &products,
            |b, products| {
                b.iter(|| {
                    let assumptions = ProjectionAssumptions::new(&mortality, 0.05);
                    let res: Vec<_> = products
                        .par_iter()
                        .map(|p| project_term_life(p, &assumptions))
                        .collect();
                    black_box(res)
                })
            },
        );
    }

    group.finish();
}

/// Benchmark end-to-end projection pipeline
fn bench_full_pipeline(c: &mut Criterion) {
    let mut group = c.benchmark_group("full_pipeline");

    // Measure complete pipeline: table creation + batch projection
    for batch_size in [100, 1_000, 10_000].iter() {
        group.throughput(Throughput::Elements(*batch_size as u64));

        group.bench_with_input(
            BenchmarkId::new("term_life_e2e", batch_size),
            batch_size,
            |b, &size| {
                b.iter(|| {
                    let mortality = create_mortality_assumptions();
                    let products = generate_term_life_products(size);
                    let assumptions = ProjectionAssumptions::new(&mortality, 0.05);
                    let res: Vec<_> = products
                        .par_iter()
                        .map(|p| project_term_life(p, &assumptions))
                        .collect();
                    black_box(res)
                })
            },
        );
    }

    group.finish();
}

// ============================================================================
// Reserve Calculation Benchmarks
// ============================================================================

/// NFR-002 of `spec/policy-month-driver`: one whole-life policy, issue age
/// 35, marched month by month to maturity at 120 on the policy-month driver.
fn bench_policy_month_whole_life(c: &mut Criterion) {
    let mut group = c.benchmark_group("policy_month_whole_life");

    // The benchmark table stops at policy year 40; a march to 120 needs 85.
    let issue_age = 35;
    let rates: Vec<f64> = (1..=85)
        .map(|year| (0.001 * 1.05_f64.powi((issue_age + year) as i32 - 30)).min(1.0))
        .collect();
    let table = MortalityTable::new(rates, issue_age, issue_age, 85, 0);
    let mortality = MortalityAssumptionSet::new(
        PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
    );
    let assumptions = ProjectionAssumptions::new(&mortality, 0.05);
    let annual = 3_000.0;
    let spec = FixedProductSpec::WholeLife(WholeLifeProduct::new(
        "WL_BENCH", issue_age, 250_000.0, annual, 20,
    ));

    group.bench_function("driver", |b| {
        b.iter(|| {
            let mut state = PolicyMonthState::<()>::at_issue(issue_age);
            let premium = PremiumTerms { annual, mode: 12 };
            let mut claims = 0.0;
            while let Some(step) =
                step_month(black_box(&spec), &mut state, &assumptions, premium, &()).unwrap()
            {
                claims += step.death_claims;
            }
            black_box(claims)
        })
    });

    group.finish();
}

/// The same policy as `policy_month_whole_life`, as ISWL: the fund rolls each
/// month beside the GCV (spec/iswl T-108, NFR-002).
fn bench_policy_month_iswl(c: &mut Criterion) {
    let mut group = c.benchmark_group("policy_month_iswl");

    let issue_age = 35;
    let rates: Vec<f64> = (1..=85)
        .map(|year| (0.001 * 1.05_f64.powi((issue_age + year) as i32 - 30)).min(1.0))
        .collect();
    let table = MortalityTable::new(rates.clone(), issue_age, issue_age, 85, 0);
    let mortality = MortalityAssumptionSet::new(
        PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
    );
    let assumptions = ProjectionAssumptions::new(&mortality, 0.05);
    let annual = 3_000.0;
    let face = 250_000.0;
    let coi: Vec<f64> = rates.iter().map(|q| q * 1000.0).collect();
    let spec = IswlSpec {
        product_id: "ISWL_BENCH".into(),
        issue_age,
        issue_year: None,
        face_amount: face,
        premium_years: 20,
        cash_value_factors: (0..85).map(|y| (0.03 * y as f64).min(0.95)).collect(),
        fund: FundTerms {
            face_amount: face,
            units: face / 1000.0,
            guaranteed_rate_monthly: 1.03_f64.powf(1.0 / 12.0) - 1.0,
            coi_rates_monthly_per_1000: monthly_coi_rates(
                "ISWL_BENCH",
                issue_age,
                &coi,
                CoiRateBasis::Annual,
                CoiRating::Unrated,
                None,
            )
            .unwrap(),
            coi_mode: CoiMode::Monthly,
            loads: Loads::NetPremium {
                net_premium_annual: 2_400.0,
            },
            offset_elected: true,
        },
    };
    let current = 1.045_f64.powf(1.0 / 12.0) - 1.0;

    group.bench_function("driver", |b| {
        b.iter(|| {
            let mut state = PolicyMonthState::<Fund>::at_issue(issue_age);
            let premium = PremiumTerms { annual, mode: 12 };
            let mut claims = 0.0;
            while let Some(step) = step_month(
                black_box(&spec),
                &mut state,
                &assumptions,
                premium,
                &current,
            )
            .unwrap()
            {
                claims += step.death_claims + step.contract.fund.eom;
            }
            black_box(claims)
        })
    });

    group.finish();
}

/// The same policy as `policy_month_whole_life`, as par WL: a dividend each
/// year, split half to PUA and a quarter each to the two deposits, so every
/// layer runs (spec/par-wl T-110, NFR-002).
fn bench_policy_month_par_wl(c: &mut Criterion) {
    use actuarial_math::fixed::{crvm_whole_life_reserves, whole_life_values};
    use actuarial_math::policy_month::dividend::DividendScale;
    use actuarial_math::policy_month::par_wl::{
        Election, ParWlCell, ParWlInputs, ParWlSpec, ParWlState,
    };
    use std::sync::Arc;

    let mut group = c.benchmark_group("policy_month_par_wl");

    let issue_age = 35;
    let rates: Vec<f64> = (1..=85)
        .map(|year| (0.001 * 1.05_f64.powi((issue_age + year) as i32 - 30)).min(1.0))
        .collect();
    let table = MortalityTable::new(rates.clone(), issue_age, issue_age, 85, 0);
    let mortality = MortalityAssumptionSet::new(
        PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
    );
    let expected =
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &MortalityTable::new(
                rates.iter().map(|q| (q * 1.1).min(1.0)).collect(),
                issue_age,
                issue_age,
                85,
                0,
            ),
            &[],
        ));
    let assumptions = ProjectionAssumptions::new(&mortality, 0.05);
    let annual = 3_000.0;
    let cash_value_factors: Vec<f64> = (0..85).map(|y| (0.03 * y as f64).min(0.95)).collect();
    let crvm = crvm_whole_life_reserves(issue_age, None, 20, &mortality, 0.04).unwrap();
    let spec = ParWlSpec {
        product_id: "PAR_WL_BENCH".into(),
        issue_age,
        issue_year: None,
        face_amount: 250_000.0,
        premium_years: 20,
        cash_value_factors: cash_value_factors.clone(),
        election: Election {
            pua: 0.5,
            accumulate: 0.25,
            premium_reduction: 0.25,
            ..Election::default()
        },
        minimum_accumulation_rate: 0.03,
        underwriting: None,
        cell: Arc::new(ParWlCell {
            base_reserve: ParWlCell::base_reserve_by_year(&crvm.terminal, &cash_value_factors),
            dividend_bundle: "bench".into(),
            expected_interest: 0.04,
            expected_mortality: Arc::new(expected),
            guaranteed: whole_life_values(issue_age, None, &mortality, 0.03).unwrap(),
            valuation: whole_life_values(issue_age, None, &mortality, 0.04).unwrap(),
        }),
    };
    let inputs = ParWlInputs {
        latest_scale: DividendScale {
            interest_rate: 0.05,
            expense_per_unit: 0.0004,
        },
        deposit_rate_annual: 0.045,
    };

    group.bench_function("driver", |b| {
        b.iter(|| {
            let mut state = PolicyMonthState::<ParWlState>::at_issue(issue_age);
            let premium = PremiumTerms { annual, mode: 12 };
            let mut claims = 0.0;
            while let Some(step) =
                step_month(black_box(&spec), &mut state, &assumptions, premium, &inputs).unwrap()
            {
                claims += step.death_claims + step.contract.dividend_paid;
            }
            black_box(claims)
        })
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_discount_cache,
    bench_term_life_projection,
    bench_whole_life_projection,
    bench_batch_term_life,
    bench_full_pipeline,
    bench_policy_month_whole_life,
    bench_policy_month_iswl,
    bench_policy_month_par_wl,
);

criterion_main!(benches);
