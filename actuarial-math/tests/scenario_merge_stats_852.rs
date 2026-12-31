//! Cross-family `#852` multi-scenario merge tests: opposing signs (`+5`/`-5`),
//! permutation invariance, and mixed `numerical_policy_hash` rejection.

use actuarial_math::common::accounting_reconciliation::{
    ACCOUNTING_ROUNDING_COHORT_ID, AccountingVerificationReport, ExternalBridgeState,
    aggregate_multi_scenario_accounting_verification as merge_acc,
};
use actuarial_math::common::{self as c, CohortBiasSummary, NumericalPolicy, evaluate_cohort_bias};
use std::collections::BTreeMap;

fn assert_opposing_and_permuted(fwd: &CohortBiasSummary, rev: &CohortBiasSummary, want_id: &str) {
    assert_eq!(fwd, rev, "{want_id}: merge must be permutation-invariant");
    assert!(fwd.cohort_id == want_id && fwd.percentiles_omitted);
    assert_eq!(
        [
            fwd.signed_aggregate_diff,
            fwd.abs_aggregate_diff,
            fwd.mean_signed_bias,
            fwd.signed_aggregate_rel,
            fwd.p50_abs_error,
            fwd.p95_abs_error,
            fwd.p99_abs_error,
        ],
        [0.0; 7]
    );
    let ws = fwd.worst_scenario.as_ref().expect("worst_scenario");
    assert!(!ws.percentiles_omitted);
    assert_eq!(
        [
            ws.max_abs_error,
            ws.max_abs_aggregate_diff,
            ws.sum_scenario_abs_aggregate_diff
        ],
        [5.0, 5.0, 10.0]
    );
    assert_eq!(
        [ws.p50_abs_error, ws.p95_abs_error, ws.p99_abs_error],
        [Some(5.0); 3]
    );
}

#[test]
fn all_six_family_merges_separate_pooled_and_worst_scenario_and_reject_mixed_hashes() {
    let policy = NumericalPolicy::default_policy();
    let bad_hash = "0".repeat(64);
    let cp = evaluate_cohort_bias("p", &[("p".into(), 100.0, 105.0, false)], None);
    let cn = evaluate_cohort_bias("n", &[("n".into(), 100.0, 95.0, false)], None);

    macro_rules! check_family {
        ($base:expr, $id:expr, $merge:expr) => {{
            let (mut s0, mut s1) = ($base, $base);
            s0.cohort_bias = cp.clone();
            s1.cohort_bias = cn.clone();
            let fwd = $merge(&[&s0, &s1]).unwrap();
            let rev = $merge(&[&s1, &s0]).unwrap();
            assert_opposing_and_permuted(&fwd.cohort_bias, &rev.cohort_bias, $id);
            let mut bad = s1.clone();
            bad.numerical_policy_hash = bad_hash.clone();
            assert!($merge(&[&s0, &bad]).is_err());
            assert!($merge(&[&bad]).is_err());
            (s0, bad)
        }};
    }

    let p = &policy;
    check_family!(
        c::reconcile_population(&[], &[], p).unwrap(),
        c::POPULATION_COHORT_ID,
        |rs| c::merge_scenario_population_reports(rs, p)
    );
    check_family!(
        c::reconcile_contract_values(&[], &[], p).unwrap(),
        c::CONTRACT_VALUE_COHORT_ID,
        |rs| c::merge_scenario_contract_value_reports(rs, p)
    );
    let (r0, r_bad) = check_family!(
        c::reconcile_reinsurance(&[], &[], &[], p).unwrap(),
        c::REINSURANCE_COHORT_ID,
        |rs| c::merge_scenario_reinsurance_reports(rs, None, p)
    );
    assert!(c::merge_scenario_reinsurance_reports(&[&r0], Some(&r_bad), p).is_err());
    check_family!(
        c::reconcile_reserve_coverage(&[], &[], &[], &[], p).unwrap(),
        c::RESERVE_COVERAGE_COHORT_ID,
        |rs| c::merge_scenario_reserve_coverage_reports(rs, p)
    );
    check_family!(
        c::reconcile_assets(&[], &[], &[], p).unwrap(),
        c::ASSET_RECONCILIATION_COHORT_ID,
        |rs| c::merge_scenario_asset_reports(rs, p)
    );

    let mk_acc = |cb: CohortBiasSummary| AccountingVerificationReport {
        acc01_passed: true,
        acc02_passed: true,
        acc03_passed: true,
        minor_unit_scale: 2,
        expected_postable_events: 1,
        expected_non_posting_events: 0,
        matched_journal_groups: 1,
        unbalanced_journals: 0,
        rollforwards_checked: 1,
        working_store_state: ExternalBridgeState::Verified,
        working_store_reason: None,
        permanent_rollup_state: ExternalBridgeState::Verified,
        permanent_rollup_reason: None,
        eliminations_disclosed: 0,
        basis_checks: Vec::new(),
        cohort_bias: Some(cb),
        first_differing_event: None,
        total_exception_count: 0,
        exceptions_truncated: false,
        exception_counts_by_kind: BTreeMap::new(),
        exceptions: Vec::new(),
    };
    let (acc0, acc1) = (mk_acc(cp), mk_acc(cn));
    let (f, r) = (merge_acc(&[&acc0, &acc1]), merge_acc(&[&acc1, &acc0]));
    assert_opposing_and_permuted(
        f.cohort_bias.as_ref().unwrap(),
        r.cohort_bias.as_ref().unwrap(),
        ACCOUNTING_ROUNDING_COHORT_ID,
    );

    let e0 = c::ContractValueInlineAccumulator::new().finish(p).unwrap();
    let em = c::merge_scenario_contract_value_reports(&[&e0, &e0], p)
        .unwrap()
        .cohort_bias;
    let w = em.worst_scenario.unwrap();
    assert!(em.sample_size == 0 && em.percentiles_omitted && w.percentiles_omitted);
    assert!(w.p50_abs_error.is_none() && w.p95_abs_error.is_none() && w.p99_abs_error.is_none());
}
