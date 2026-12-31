//! Integration tests for `#645` production property-based verification runner (`PROP-01..03`).

use std::path::PathBuf;

use actuarial_math::common::numerical::NumericalPolicy;
use actuarial_math::common::property_invariants::{
    PROPERTY_GENERATOR_VERSION, PropertyFamily, PropertyGeneratedInput, PropertyRuleId,
    promote_failure_to_regression_case,
};
use actuarial_math::common::{CURRENT_CONTROL_CATALOG_VERSION, ControlCatalog};
use insurance_core::property_runner::{
    PropertyFaultInjection, PropertyRunConfig, load_regression_corpus, replay_property_input,
    run_property_verification_suite, save_promoted_regression_case,
};

fn regressions_v1_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../data/property/regressions/v1")
}

#[test]
fn clean_property_suite_passes_all_families_and_regressions() {
    assert_eq!(CURRENT_CONTROL_CATALOG_VERSION, "2026.12.19");
    assert_eq!(ControlCatalog::current().controls.len(), 61);

    let dir = regressions_v1_dir();
    let (manifest, cases) = load_regression_corpus(&dir).expect("load v1 regression corpus");
    assert_eq!(manifest.version, "v1");
    assert_eq!(cases.len(), 4);

    let cfg = PropertyRunConfig {
        seed: 20_261_215,
        cases_per_family: 6,
        regressions_dir: Some(dir),
        fault_injection: PropertyFaultInjection::None,
    };
    let report = run_property_verification_suite(&cfg, &NumericalPolicy::default_policy())
        .expect("clean suite");
    assert!(report.all_passed(), "failures: {:?}", report.failures);
    assert!(report.prop01_passed && report.prop02_passed && report.prop03_passed);
    assert!(!report.any_vacuous && !report.prop03_not_evaluated);
    assert_eq!(report.total_cases_attempted, 30);
    assert_eq!(report.total_cases_executed, 30);
    assert_eq!(report.total_regressions_executed, 4);
    assert_eq!(report.total_failures, 0);
    for st in &report.family_stats {
        assert_eq!(st.executed_cases, 6);
        assert!(!st.vacuous);
        assert_eq!(st.invalid_inputs_rejected, st.invalid_inputs_tested);
        assert_eq!(st.regressions_passed, st.regressions_executed);
    }
}

#[test]
fn injected_second_decrement_and_excess_loan_shrink_and_reproduce() {
    let policy = NumericalPolicy::default_policy();

    // 1. Injected second decrement -> PROP-R3 failure, shrunk and replayed.
    let r3_rep = run_property_verification_suite(
        &PropertyRunConfig {
            seed: 99,
            cases_per_family: 4,
            regressions_dir: None,
            fault_injection: PropertyFaultInjection::SecondDecrement,
        },
        &policy,
    )
    .expect("second decrement suite");
    assert!(!r3_rep.all_passed() && !r3_rep.prop02_passed);
    let r3_fail = r3_rep
        .failures
        .iter()
        .find(|f| f.rule_id == PropertyRuleId::PropR3ExclusiveExits)
        .expect("PROP-R3 failure recorded");
    assert_eq!(r3_fail.seed, 99);
    assert_eq!(r3_fail.generator_version, PROPERTY_GENERATOR_VERSION);
    let shrunk_r3: PropertyGeneratedInput =
        serde_json::from_str(&r3_fail.shrunk_input_json).expect("valid shrunk JSON");
    let replay_r3 =
        replay_property_input(&shrunk_r3, PropertyFaultInjection::SecondDecrement, &policy)
            .expect("replay shrunk r3");
    assert!(
        replay_r3
            .violations
            .iter()
            .any(|v| v.rule_id == PropertyRuleId::PropR3ExclusiveExits)
    );

    // 2. Injected excess loan -> PROP-R4 failure, shrunk, replayed, and promoted to TOML corpus.
    let r4_rep = run_property_verification_suite(
        &PropertyRunConfig {
            seed: 77,
            cases_per_family: 4,
            regressions_dir: None,
            fault_injection: PropertyFaultInjection::ExcessLoan,
        },
        &policy,
    )
    .expect("excess loan suite");
    assert!(!r4_rep.all_passed() && !r4_rep.prop02_passed);
    let r4_fail = r4_rep
        .failures
        .iter()
        .find(|f| f.rule_id == PropertyRuleId::PropR4LoanConstraints)
        .expect("PROP-R4 failure recorded");
    assert!(r4_fail.shrink_steps > 0);
    let shrunk_r4: PropertyGeneratedInput =
        serde_json::from_str(&r4_fail.shrunk_input_json).expect("valid shrunk r4 JSON");
    let replay_r4 = replay_property_input(&shrunk_r4, PropertyFaultInjection::ExcessLoan, &policy)
        .expect("replay shrunk r4");
    assert!(
        replay_r4
            .violations
            .iter()
            .any(|v| v.rule_id == PropertyRuleId::PropR4LoanConstraints)
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let promoted = promote_failure_to_regression_case(
        "promoted_excess_loan",
        r4_fail.seed,
        &shrunk_r4,
        PropertyRuleId::PropR4LoanConstraints,
        true,
        "promoted from injected excess loan",
    );
    let written =
        save_promoted_regression_case(tmp.path(), &promoted).expect("write promoted case");
    assert!(written.exists());
}

#[test]
fn vacuous_family_generator_reports_prop03_not_evaluated() {
    let report = run_property_verification_suite(
        &PropertyRunConfig {
            seed: 123,
            cases_per_family: 6,
            regressions_dir: None,
            fault_injection: PropertyFaultInjection::VacuousFamily(PropertyFamily::TermLife),
        },
        &NumericalPolicy::default_policy(),
    )
    .expect("vacuous suite");

    assert!(report.any_vacuous);
    assert!(report.prop03_not_evaluated);
    assert!(!report.prop03_passed);
    assert!(!report.all_passed());

    let tl = report
        .family_stats
        .iter()
        .find(|s| s.family == PropertyFamily::TermLife)
        .expect("term life stats");
    assert_eq!(tl.attempted_cases, 6);
    assert_eq!(tl.executed_cases, 0);
    assert_eq!(tl.discarded_cases, 6);
    assert!(tl.vacuous);
}
