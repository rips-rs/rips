//! Integration tests for `#647` production metamorphic validation runner (`META-01..03`).

use actuarial_math::common::metamorphic::{
    MetamorphicApplicability, MetamorphicExclusionReason, MetamorphicRelationId,
};
use actuarial_math::common::numerical::NumericalPolicy;
use actuarial_math::common::{CURRENT_CONTROL_CATALOG_VERSION, ControlCatalog};
use insurance_core::metamorphic_runner::{
    MetamorphicFaultInjection, MetamorphicRunConfig, run_metamorphic_validation_suite,
};

#[test]
fn clean_metamorphic_suite_passes_all_10_relations_and_records_exclusions() {
    assert_eq!(CURRENT_CONTROL_CATALOG_VERSION, "2026.12.19");
    assert_eq!(ControlCatalog::current().controls.len(), 61);

    let policy = NumericalPolicy::default_policy();
    let cfg = MetamorphicRunConfig {
        seed: 20_261_215,
        fault_injection: MetamorphicFaultInjection::None,
    };
    let report = run_metamorphic_validation_suite(&cfg, &policy).expect("clean metamorphic suite");
    assert!(
        report.all_passed(),
        "expected clean metamorphic suite to pass: {report:#?}"
    );
    assert_eq!(report.applicable_count, 10);
    assert_eq!(report.excluded_count, 2);
    assert_eq!(report.passed_count, 10);
    assert_eq!(report.failed_count, 0);
    assert!(report.first_divergence.is_none());

    // PortfolioCap (10 -> 4 + 6 under cap) and NonlinearTreatyLimit explicitly excluded.
    assert!(report.case_results.iter().any(|c| {
        matches!(
            &c.applicability,
            MetamorphicApplicability::Excluded {
                reason: MetamorphicExclusionReason::PortfolioCap,
                ..
            }
        )
    }));
    assert!(report.case_results.iter().any(|c| {
        matches!(
            &c.applicability,
            MetamorphicApplicability::Excluded {
                reason: MetamorphicExclusionReason::NonlinearTreatyLimit,
                ..
            }
        )
    }));

    // Zero voluntary lapse preserved contractual maturity at month 12.
    let r8 = report
        .case_results
        .iter()
        .find(|c| c.relation_id == MetamorphicRelationId::MetaR8ZeroVoluntaryLapse)
        .expect("META-R8 case");
    assert!(r8.passed);
    assert!(r8.observed_secondary_events >= 1);

    // Deterministic reproducibility across identical seed + config.
    let replay = run_metamorphic_validation_suite(&cfg, &policy).expect("replay");
    assert_eq!(report, replay);
}

#[test]
fn injected_split_and_lapse_faults_fail_with_first_divergence() {
    let policy = NumericalPolicy::default_policy();

    let split_rep = run_metamorphic_validation_suite(
        &MetamorphicRunConfig {
            seed: 99,
            fault_injection: MetamorphicFaultInjection::BrokenExposureSplit,
        },
        &policy,
    )
    .expect("broken split suite");
    assert!(!split_rep.all_passed());
    assert!(!split_rep.meta01_passed && !split_rep.meta03_passed);
    let split_div = split_rep.first_divergence.expect("split divergence");
    assert_eq!(
        split_div.relation_id,
        MetamorphicRelationId::MetaR2ExposureSplit
    );
    assert_eq!(split_div.period_or_index, 3);

    let lapse_rep = run_metamorphic_validation_suite(
        &MetamorphicRunConfig {
            seed: 99,
            fault_injection: MetamorphicFaultInjection::BrokenZeroLapse,
        },
        &policy,
    )
    .expect("broken lapse suite");
    assert!(!lapse_rep.all_passed());
    assert!(!lapse_rep.meta02_passed && !lapse_rep.meta03_passed);
    let lapse_div = lapse_rep.first_divergence.expect("lapse divergence");
    assert_eq!(
        lapse_div.relation_id,
        MetamorphicRelationId::MetaR8ZeroVoluntaryLapse
    );
    assert_eq!(lapse_div.period_or_index, 6);
}

#[test]
fn all_excluded_vacuous_suite_blocks_meta03() {
    let policy = NumericalPolicy::default_policy();
    let vac = run_metamorphic_validation_suite(
        &MetamorphicRunConfig {
            seed: 1,
            fault_injection: MetamorphicFaultInjection::AllExcludedVacuous,
        },
        &policy,
    )
    .expect("vacuous suite");
    assert!(vac.vacuous);
    assert!(vac.meta03_not_evaluated);
    assert_eq!(vac.applicable_count, 0);
    assert_eq!(vac.excluded_count, 2);
    assert!(!vac.meta03_passed);
    assert!(!vac.all_passed());
}
