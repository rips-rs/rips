//! The policy loan on the policy-month driver (`spec/policy-loans` T-109,
//! NFR-002). Its own bench target, so the existing `projection_performance`
//! binary, which holds the `policy_month_*` benches it is compared against,
//! compiles exactly as before: adding a function to that file alone moved the
//! ISWL bench by about half a percent through its codegen.

use actuarial_math::fixed::{FixedProductSpec, ProjectionAssumptions, WholeLifeProduct};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::{PolicyMonthState, PremiumTerms, step_month};
use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;

/// The same policy as `policy_month_whole_life`, with a GCV schedule and a
/// policy loan held at 10% of it at 3% (`spec/policy-loans` T-109, NFR-002):
/// the `Loaned` adaptor over the bare family, so the difference from
/// `policy_month_whole_life` is the loan's month. At 3% the loan reaches
/// maturity without an overloan, so both march the same 1,020 months (at 5%
/// capitalised interest outruns the GCV and it overloans at month 739).
fn bench_policy_month_loaned_wl(c: &mut Criterion) {
    use actuarial_math::policy_month::loan::{Loan, LoanTerms, Loaned, LoanedInputs, LoanedState};
    let mut group = c.benchmark_group("policy_month_loaned_wl");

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
    let spec = FixedProductSpec::WholeLife(
        WholeLifeProduct::new("WL_LOAN_BENCH", issue_age, 250_000.0, annual, 20)
            .with_cash_values((0..85).map(|y| (0.03 * y as f64).min(0.95)).collect()),
    );
    let terms = LoanTerms::new(0.03).unwrap();
    let loaned = Loaned {
        family: &spec,
        terms: &terms,
    };
    let inputs = LoanedInputs {
        contract: (),
        utilization: 0.1,
    };

    group.bench_function("driver", |b| {
        b.iter(|| {
            let mut state = PolicyMonthState {
                inforce: 1.0,
                clock: actuarial_math::policy_month::PolicyClock::at_issue(issue_age, None),
                rates: Default::default(),
                contract: LoanedState {
                    contract: (),
                    loan: Loan::default(),
                },
            };
            let premium = PremiumTerms { annual, mode: 12 };
            let mut claims = 0.0;
            let mut months = 0u32;
            while let Some(step) = step_month(
                black_box(&loaned),
                &mut state,
                &assumptions,
                premium,
                &inputs,
            )
            .unwrap()
            {
                claims += step.death_claims + step.contract.1.interest;
                months += 1;
            }
            debug_assert_eq!(months, 1_020);
            black_box(claims)
        })
    });

    group.finish();
}

criterion_group!(benches, bench_policy_month_loaned_wl);
criterion_main!(benches);
