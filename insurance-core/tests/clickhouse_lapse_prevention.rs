//! T-4.3: end-to-end lapse-prevention top-up → ClickHouse integration test.
//!
//! Closes the programmatic portion of QG-003 (spec/premium-solve) and exercises
//! REQ-035 through REQ-038: an enabled projection run produces non-zero
//! `lapse_prevention_top_up` values on a lapse-prone policy, those values survive
//! the `MonthlyPeriod` → `ClickhouseMonthlyPeriod` → `policy_monthly_period`
//! round-trip, and a healthy policy yields all-zero top-ups.
//!
//! Runs inside a disposable ClickHouse database (`CREATE DATABASE test_<uuid>`,
//! seeded with `migrations/clickhouse/*.sql`, and dropped via explicit async
//! `DROP DATABASE IF EXISTS test_<uuid>` on completion or panic).
//!
//! # Prerequisites
//!
//! A reachable ClickHouse (`TEST_CLICKHOUSE_URL`, falling back to
//! `CLICKHOUSE_URL` / `http://localhost:8123` in `--ignored` runs).
//!
//! # Running
//!
//! ```bash
//! cargo test -p insurance-core --test clickhouse_lapse_prevention -- --ignored --nocapture
//! ```

mod common;

use uuid::Uuid;

use insurance_core::{ClickhouseClient, ClickhouseMonthlyPeriod};

use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::{
    charges::ExpenseCharges, engine::FlexibleProductEngine,
    engine_assumptions::FlexibleAssumptions, lapse_prevention::LapsePreventionConfig,
    product::UniversalLifeProduct, types::DeathBenefitOption,
};

use common::{unique_code, with_isolated_ch_db};

// ============================================================================
// Fixtures (mirror actuarial-math/tests/lapse_prevention_integration.rs, whose
// helpers are test-private and not importable across the crate boundary)
// ============================================================================

/// Low base mortality so plain-CV dynamics — not mortality — drive the lapse.
fn low_mortality() -> MortalityAssumptionSet {
    let mut rates = Vec::new();
    for _issue_age in 20..=85 {
        for policy_year in 1..=60 {
            let base_rate = 0.0005 * (1.03_f64).powi(policy_year);
            rates.push(base_rate.min(1.0));
        }
    }
    let table = MortalityTable::new(rates, 20, 85, 60, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
    MortalityAssumptionSet::new(precomputed)
}

/// A UL product that depletes its initial AV (5000 / 200 per month ≈ month 25)
/// with no ongoing premium — so a top-up is required from ~month 25 onward.
fn near_lapse_product(code: &str) -> UniversalLifeProduct {
    UniversalLifeProduct::new(code, 45, 100_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(200.0))
}

/// A well-funded UL product: large initial AV, trivial flat charge, so the AV
/// never approaches the lapse floor and the hook returns 0 every month.
fn healthy_product(code: &str) -> UniversalLifeProduct {
    UniversalLifeProduct::new(code, 45, 100_000.0, 0.0)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_expense_charges(ExpenseCharges::new().with_per_policy(10.0))
}

// ============================================================================
// T-4.3
// ============================================================================

#[tokio::test]
#[ignore = "requires live ClickHouse (set TEST_CLICKHOUSE_URL or CLICKHOUSE_URL)"]
async fn enabled_run_writes_nonzero_top_up_to_clickhouse() {
    with_isolated_ch_db(|client| async move {
        let engine = FlexibleProductEngine::new();
        let mortality = low_mortality();
        let lp = LapsePreventionConfig {
            max_annual_top_up: None, // uncapped — apply the full gap each month
        };

        let lapse_policy_id = unique_code("LP_LAPSE");
        let healthy_policy_id = unique_code("LP_HEALTHY");
        let block_code = unique_code("BLK_LP");

        // ── Lapse-prone policy: must produce at least one non-zero top-up ──────
        let lapse_proj = engine
            .project_ul(
                &near_lapse_product(&lapse_policy_id),
                &FlexibleAssumptions::new(&mortality, 0.0)
                    .with_max_months(60)
                    .with_lapse_prevention(lp.clone()),
                5000.0,
            )
            .expect("lapse-prone projection should succeed");

        assert!(
            lapse_proj
                .periods
                .iter()
                .any(|p| p.lapse_prevention_top_up > 0.0),
            "sanity: engine should produce a non-zero top-up before the CH round-trip"
        );

        // ── Healthy policy: every month's top-up must be exactly zero ──────────
        let healthy_proj = engine
            .project_ul(
                &healthy_product(&healthy_policy_id),
                &FlexibleAssumptions::new(&mortality, 0.0)
                    .with_max_months(60)
                    .with_lapse_prevention(lp),
                100_000.0,
            )
            .expect("healthy projection should succeed");

        // ── Map both period streams to ClickHouse rows under one run_id ────────
        let run_id = Uuid::new_v4();
        let mut rows: Vec<ClickhouseMonthlyPeriod> = lapse_proj
            .periods
            .iter()
            .map(|mp| {
                ClickhouseMonthlyPeriod::from_monthly_period(
                    run_id,
                    &lapse_policy_id,
                    &block_code,
                    mp,
                )
            })
            .collect();
        rows.extend(healthy_proj.periods.iter().map(|mp| {
            ClickhouseMonthlyPeriod::from_monthly_period(
                run_id,
                &healthy_policy_id,
                &block_code,
                mp,
            )
        }));

        client
            .insert_monthly_periods(&rows)
            .await
            .expect("insert_monthly_periods should succeed");

        // MergeTree write visibility is eventual; give it a moment.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Assertion 1 (REQ-035–038): the lapse-prone policy has a positive top-up.
        let max_top_up: f64 = client
            .raw_client()
            .query(
                "SELECT max(lapse_prevention_top_up) FROM policy_monthly_period \
                 WHERE run_id = ? AND policy_id = ?",
            )
            .bind(run_id)
            .bind(&lapse_policy_id)
            .fetch_one::<f64>()
            .await
            .expect("max-top-up query should succeed");
        assert!(
            max_top_up > 0.0,
            "lapse-prone policy should have at least one row with lapse_prevention_top_up > 0; \
             got max = {max_top_up}"
        );

        // Assertion 2: the healthy policy landed rows, and every one is zero.
        let (healthy_rows, healthy_nonzero): (u64, u64) = client
            .raw_client()
            .query(
                "SELECT count(), countIf(lapse_prevention_top_up != 0) \
                 FROM policy_monthly_period WHERE run_id = ? AND policy_id = ?",
            )
            .bind(run_id)
            .bind(&healthy_policy_id)
            .fetch_one::<(u64, u64)>()
            .await
            .expect("healthy-policy query should succeed");
        assert!(
            healthy_rows > 0,
            "expected healthy-policy rows to have been written"
        );
        assert_eq!(
            healthy_nonzero, 0,
            "healthy policy should have zero rows with a non-zero top-up; got {healthy_nonzero}"
        );
    })
    .await;
}
