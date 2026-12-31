//! Common Utilities
//!
//! This module provides shared utilities used across the actuarial-math library,
//! including lineage tracking and metadata structures.
//!
//! # Lineage Tracking
//!
//! Table lineage tracking provides audit trails for regulatory compliance.
//! It tracks HOW tables were constructed (the path), not just the final rates.
//!
//! ```rust,ignore
//! use actuarial_math::common::lineage::{TableLineageBuilder, ComponentReference};
//!
//! let lineage = TableLineageBuilder::new("Statutory_2023Q4")
//!     .base(base_table_ref)
//!     .add_multiplicative(experience_adjustment)
//!     .build();
//!
//! let fingerprint = lineage.fingerprint();  // SHA-256 hash
//! ```

pub mod accounting_reconciliation;
pub mod asset_reconciliation;
pub mod assumptions;
pub mod assurance_report;
pub mod build_info;
pub mod comparison;
pub mod contract_value;
pub mod controls;
pub mod det_math;
pub mod execution_equivalence;
pub mod lineage;
pub mod manifest;
pub mod manifest_assurance;
pub mod metadata;
pub mod metamorphic;
pub mod numerical;
pub mod operations_governance;
pub mod population;
pub mod projection_basis;
pub mod property_invariants;
pub mod rate_table;
pub mod reconciliation_mode;
pub mod reference_portfolio;
pub mod reinsurance_reconciliation;
pub mod replay;
pub mod reserve_coverage;
pub mod reserve_movement;
pub mod serde_strict;
pub mod valuation;

pub use crate::policy_month::{
    DecrementMode, DecrementStream, DiscreteDecrementDraws, RealizedDecrement,
    decrement_stochastic, discrete_uniform,
};
pub use accounting_reconciliation::{
    ACCOUNTING_CASH_FLOW_METRIC_ID, ACCOUNTING_RECONCILIATION_EVIDENCE_KEY,
    ACCOUNTING_ROUNDING_COHORT_ID, AccountPeriodRollForward, AccountingBasis, AccountingException,
    AccountingExceptionKind, AccountingReconciliationInput, AccountingVerificationReport,
    BasisPresentationCheck, DEFAULT_MINOR_UNIT_SCALE, DEFAULT_SUSPENSE_ACCOUNT_CODE,
    EventPostingDisposition, ExpectedActuarialEvent, ExternalBridgeState, JournalGroupRecord,
    JournalLineRecord, MAX_STORED_ACCOUNTING_EXCEPTIONS, PresentationRuleSpec, PresentationTarget,
    RollupRowRecord, RollupSource, StatementLineRecord, accounting_control_definitions,
    aggregate_multi_scenario_accounting_verification, f64_to_minor_units_checked,
    reconcile_accounting,
};
pub use asset_reconciliation::{
    ASSET_CASH_FLOW_METRIC_ID, ASSET_RECONCILIATION_COHORT_ID, ASSET_RECONCILIATION_EVIDENCE_KEY,
    ASSET_VALUE_METRIC_ID, AssetBlockMonthScopeSummary, AssetEventKind,
    AssetReconciliationException, AssetReconciliationExceptionKind, AssetVerificationReport,
    BlockMonthCashObservation, HoldingMonthAssetObservation, MAX_STORED_ASSET_EXCEPTIONS,
    ReportedPortfolioAssetTotal, asset_reconciliation_control_definitions,
    merge_scenario_asset_reports, reconcile_assets,
};
pub use assumptions::{
    AssumptionBasisRole, AssumptionDisposition, AssumptionDispositionReport,
    AssumptionPrecedenceTier, AssumptionProductFamily, AssumptionScenarioScope, AssumptionValueRef,
    EffectiveAssumptionRecord, TableCoverageAudit, TableCoverageStatus,
    assumption_control_definitions,
};
pub use assurance_report::{
    ASSURANCE_EVIDENCE_KEY, ASSURANCE_FORMAT_VERSION, AssuranceEvidenceSummary,
    AssuranceExceptionRecord, AssuranceExceptionSeverity, AssuranceFilter, AssuranceSummaryInput,
    ControlFamily, ControlFamilySummary, CorrectiveRerunLink, EvidenceStoreKind,
    EvidenceStoreStatus, MAX_STORED_ASSURANCE_EXCEPTIONS, SamplingScope, StoreAvailability,
    assurance_control_definitions, evaluate_assurance_summary, filter_assurance_exceptions,
};
pub use build_info::BuildInfo;
pub use comparison::{
    AlignmentAxis, AlignmentDeclaration, AttributionClassification, BridgeDriverContribution,
    COMPARISON_EVIDENCE_KEY, COMPARISON_FORMAT_VERSION, ChangeDriverCategory, CohortRuleDelta,
    ComparisonScopeLevel, ComparisonScopeMetadata, EntityMatchStatus, MAX_STORED_COMPARISON_DELTAS,
    ManifestDiff, ManifestFieldChange, MetricDeltaRecord, ObservedMetricSeries, PctChange,
    RunComparisonInput, RunComparisonReport, ScopedObservationKey, StableIdDiffSummary,
    compare_run_manifests, comparison_control_definitions, compute_pct_change,
    evaluate_run_comparison,
};
pub use contract_value::{
    ACCOUNT_VALUE_METRIC_ID, AccountRollForwardObservation, BalanceKind, CONTRACT_VALUE_COHORT_ID,
    CONTRACT_VALUE_EVIDENCE_KEY, ContractValueChunkPartial, ContractValueCursor,
    ContractValueEventStep, ContractValueException, ContractValueExceptionKind,
    ContractValueExpectedPresence, ContractValueInlineAccumulator, ContractValueProductFamily,
    ContractValueScopeSummary, ContractValueVerificationReport, ExpectedGuaranteePresence,
    GuaranteeBaseKind, GuaranteeBaseObservation, InterFundTransferObservation,
    LapsePreventionObservation, MAX_STORED_CONTRACT_VALUE_EXCEPTIONS, PolicyLoanObservation,
    PolicyMonthContractValueObservation, ReportedBlockValueTotals, TransferLeg,
    contract_value_control_definitions, merge_scenario_contract_value_reports,
    reconcile_contract_values,
};
pub use controls::{
    BasisApplicability, CURRENT_CONTROL_CATALOG_VERSION, CategoryDiagnosticSummary, ControlCatalog,
    ControlCheckInput, ControlDefinition, ControlEvaluationRecord, ControlEvaluationReport,
    ControlFrequency, ControlOutcome, ControlScope, ControlSeverity, ControlSummaryMetrics,
    CoverageSummary, DiagnosticRollup, DistributionCompletenessDisclosure, EvidenceBag,
    IdCoverageLedger, PolicyCoverageSummary, ProductApplicability, PublicationStatus,
    ResearchExceptionConfig, ResultQuality, derive_publication_status,
};
pub use execution_equivalence::{
    EQUIVALENCE_COHORT_ID, EQUIVALENCE_EVIDENCE_KEY, EquivalenceComparisonMode,
    EquivalenceCoverageAudit, EquivalenceCoverageGap, EquivalenceObservation,
    EquivalenceObservationKey, EquivalencePathComparison, ExecutionEquivalenceReport,
    ExecutionPathKind, ExecutionRouteRecord, FirstDivergenceRecord, compare_execution_paths,
    equivalence_control_definitions, evaluate_execution_equivalence, verify_observation_bijection,
};
pub use lineage::{ComponentReference, Fingerprint, TableLineage, TableLineageBuilder};
pub use manifest::OuterLoopSource;
pub use manifest::{
    DynamicHedgeManifestProvenance, GpuBasisRouting, GpuDispatchProvenance, GpuRoutingBucket,
    GpuRoutingReport, HedgeSummaryOutcome, KrdOptimizationBlockSummary, ManifestInputs,
    ReinsuranceManifestProvenance, ReinsuranceSummaryOutcome, RunManifest,
    ScenarioMetricDistribution, ScenarioWeightingSummary, Sha256Hasher, UlGreeksManifestProvenance,
    VaGreeksManifestProvenance, YrtReserveCreditPolicy, hash_directory, sha256_hex, write_manifest,
    write_monthly_results,
};
pub use manifest_assurance::{ManifestAssuranceVerdict, verify_manifest_assurance};
pub use metadata::TableMetadata;
pub use metamorphic::{
    MAX_STORED_METAMORPHIC_CASES, METAMORPHIC_CASH_FLOW_METRIC_ID, METAMORPHIC_EXPOSURE_METRIC_ID,
    METAMORPHIC_SPEC_VERSION, METAMORPHIC_VALIDATION_EVIDENCE_KEY, METAMORPHIC_VALUE_METRIC_ID,
    MetamorphicApplicability, MetamorphicCaseResult, MetamorphicDivergence,
    MetamorphicExclusionReason, MetamorphicPairObservation, MetamorphicRelationId,
    MetamorphicRelationSpec, MetamorphicScalingKind, MetamorphicVerificationReport,
    evaluate_metamorphic_observations, metamorphic_control_definitions,
    metamorphic_relation_catalog, weighted_mean_and_cte,
};
pub use numerical::{
    CURRENT_NUMERICAL_POLICY_VERSION, CohortBiasAccumulator, CohortBiasSummary, DEFAULT_COHORT_ID,
    DeterministicPointOutcome, DeterministicRule, DeterministicSeriesReport,
    ExactComparisonOutcome, IndependentDrawRule, KernelClass, MaterialityRule,
    MetricComparisonPolicy, MetricKind, MetricOverrideSpec, MetricUnit, NumericalPolicy,
    NumericalPolicyOverrideFile, NumericalVerificationReport, PORTFOLIO_COHORT_ID, PrecisionClass,
    StatisticalEquivalenceOutcome, StatisticalEquivalenceReport, ToleranceScale, UncertaintyMethod,
    WorstScenarioBiasSummary, check_consistent_policy_hashes, compare_bit_identical_f64,
    compare_deterministic_series, compare_deterministic_value, compare_exact_count,
    compare_exact_date, compare_exact_id, compare_exact_minor_units, compare_independent_draws,
    ensure_integer_count, evaluate_cohort_bias, merge_cohort_bias_summaries,
    numerical_control_definitions,
};
pub use operations_governance::{
    BenchmarkProfileKind, ControlBenchmarkMeasurement, ControlTier, ControlTierDefinition,
    DeterministicSamplePlan, EvidenceGapKind, EvidenceGapRecord, EvidenceRetentionSummary,
    ModelReleaseReport, OPS_EVIDENCE_KEY, OPS_FORMAT_VERSION, OperationsGovernanceInput,
    OperationsGovernanceReport, PerformanceBudget, ReviewerDisposition, RiskStratumRule,
    RiskStratumSelectionSummary, SamplingCandidate, SamplingPopulationSpec, TierCadence,
    canonical_six_tier_schedule, evaluate_operations_governance, operations_control_definitions,
    select_deterministic_risk_sample,
};
pub use population::{
    DecrementTiming, INFORCE_EXPOSURE_METRIC_ID, MAX_STORED_POPULATION_EXCEPTIONS, OtherExitKind,
    POLICY_COUNT_METRIC_ID, POPULATION_COHORT_ID, POPULATION_EVIDENCE_KEY,
    PolicyMonthPopulationObservation, PopulationAdjustmentKind, PopulationChunkPartial,
    PopulationCursor, PopulationException, PopulationExceptionKind, PopulationInlineAccumulator,
    PopulationRecordView, PopulationScopeKind, PopulationScopeSummary, PopulationValidState,
    PopulationVerificationReport, PostExitCashFlowKind, ReportedBlockMonthTotals,
    merge_scenario_population_reports, population_control_definitions, reconcile_population,
};
pub use projection_basis::ProjectionBasis;
pub use property_invariants::{
    FamilyExecutionStats, InvalidInputCase, LifeContractPropertyInput,
    MAX_STORED_PROPERTY_FAILURES, PROPERTY_CASH_FLOW_METRIC_ID, PROPERTY_EXPOSURE_METRIC_ID,
    PROPERTY_GENERATOR_VERSION, PROPERTY_INVARIANTS_EVIDENCE_KEY, PROPERTY_VALUE_METRIC_ID,
    PropertyBoundaryTag, PropertyCaseEvaluation, PropertyCaseObservation, PropertyFailureRecord,
    PropertyFamily, PropertyGeneratedInput, PropertyMonthObservation, PropertyRegressionCase,
    PropertyRuleId, PropertyRuleSpec, PropertyRuleViolation, PropertyVerificationReport,
    ReinsurancePropertyInput, TreatyMonthObservation, TreatyVariantKind,
    ZeroCouponBondPropertyInput, ZeroCouponMonthObservation, build_property_verification_report,
    evaluate_property_case, generate_family_inputs, generate_invalid_inputs,
    promote_failure_to_regression_case, property_control_definitions, property_rule_catalog,
    shrink_failing_input,
};
pub use rate_table::{
    RateTable, RateTableBuilder, RateTableRegistry, RateTableSet, ReadRateTableFile,
    load_rate_table_from_csv,
};
pub use reconciliation_mode::{FamilyReconciliationMode, ReconciliationMode};
pub use reference_portfolio::{
    CaseManifestEntry, CheckpointComparisonResult, CoverageGap, ExpectedCheckpoint,
    ObservedCaseOutput, REFERENCE_COHORT_ID, REFERENCE_EVIDENCE_KEY, ReferenceCalculationClass,
    ReferenceCase, ReferenceCaseRegime, ReferenceCaseResult, ReferenceCoverageMatrix,
    ReferencePortfolioVerificationReport, ReferenceProvenanceKind, ReferenceRevisionRecord,
    ReferenceVersionManifest, RevisionCaseDelta, build_coverage_matrix,
    evaluate_reference_portfolio, load_and_validate_portfolio, reference_control_definitions,
    verify_version_revision,
};
pub use reinsurance_reconciliation::{
    GrossCededNetLine, MAX_STORED_REINSURANCE_EXCEPTIONS, MultiScenarioReinsuranceAuditInput,
    PolicyMonthReinsuranceObservation, REINSURANCE_CASH_FLOW_METRIC_ID, REINSURANCE_COHORT_ID,
    REINSURANCE_RECONCILIATION_EVIDENCE_KEY, REINSURANCE_RESERVE_METRIC_ID,
    ReinsuranceCoveredObservation, ReinsuranceException, ReinsuranceExceptionKind,
    ReinsuranceExpectedEvidence, ReinsuranceFlowKind, ReinsuranceInlineAccumulator,
    ReinsuranceScopeSummary, ReinsuranceVerificationReport, ReportedBlockReinsuranceTotals,
    ReportedReinsuranceLedgerTotals, ScenarioReinsuranceSnapshot, audit_multi_scenario_reinsurance,
    is_exact_settlement_policy_id, merge_scenario_reinsurance_reports, reconcile_reinsurance,
    reconcile_reinsurance_with_roster, reinsurance_control_definitions,
    settlement_observation_policy_id,
};
pub use replay::{
    ArtifactRole, CONTROL_EVIDENCE_DIGEST_UNAVAILABLE, DependencyAnomaly, DependencyAnomalyKind,
    DeviceChangeDisclosure, EXECUTION_SETTINGS_VERSION, ExecutionSettingsRecord,
    MAX_STORED_REPLAY_ANOMALIES, MAX_STORED_REPLAY_DIVERGENCES, NestedScenarioDependencies,
    OutputMetricSnapshot, OutputSummaryDigest, PinnedArtifactRecord, REPLAY_BUNDLE_EVIDENCE_KEY,
    REPLAY_BUNDLE_FORMAT_VERSION, REPLAY_VERIFICATION_EVIDENCE_KEY, RandomStreamSpec,
    ReplayBundleManifest, ReplayCheckMode, ReplayComparisonObservation, ReplayDivergence,
    ReplayOutcome, ReplayProvenance, ReplayVerificationReport, ReproducibilityClass, RetentionTier,
    evaluate_bundle_integrity, evaluate_replay_comparison,
    evaluate_replay_comparison_with_observation, replay_control_definitions,
};
pub use reserve_coverage::{
    AggregateOverlayItem, AggregateOverlayKind, ExpectedReserveKind, ExpectedReserveRef,
    ExpectedReserveUnit, MAX_STORED_RESERVE_COVERAGE_EXCEPTIONS, ProducedReserveKind,
    ProducedReserveObservation, ProducedReserveRef, RESERVE_COVERAGE_COHORT_ID,
    RESERVE_COVERAGE_EVIDENCE_KEY, RESERVE_COVERAGE_GAAP_METRIC_ID,
    RESERVE_COVERAGE_STAT_METRIC_ID, ReportedBlockReserveBridge, ReportedPortfolioReserveTotal,
    ReserveBasisRuleInput, ReserveContractInput, ReserveCoverageBasisTable,
    ReserveCoverageChunkPartial, ReserveCoverageException, ReserveCoverageExceptionKind,
    ReserveCoverageInlineAccumulator, ReserveCoveragePolicyScratch, ReserveCoverageScopeSummary,
    ReserveCoverageVerificationReport, ReserveScheduleRule, derive_expected_reserve_inventory,
    merge_scenario_reserve_coverage_reports, reconcile_reserve_coverage,
    reserve_coverage_control_definitions,
};
pub use reserve_movement::{
    BridgeAllocationMethod, CounterfactualStepSpec, DriverMeasurementStatus, ExperienceOrigin,
    InteractionConvention, MAX_STORED_MOVEMENT_SCOPES, MOVEMENT_BRIDGE_EVIDENCE_KEY,
    MOVEMENT_BRIDGE_FORMAT_VERSION, MovementDriverCategory, MovementDriverLeg, MovementScopeBridge,
    MovementScopeInput, MovementScopeKey, ReserveMovementBridgeInput, ReserveMovementBridgeReport,
    driver_leg_from_comparison_contribution, evaluate_reserve_movement_bridge,
    movement_control_definitions,
};
pub use serde_strict::deserialize_strict_tagged;
pub use valuation::{
    BusinessScope, CrossFormCheckRecord, InapplicableComparisonReason,
    InapplicableComparisonRecord, ResolvedValuationRule, TailConvention, TailConventionAudit,
    TailDirection, TransitionElectionMatch, UNVERSIONED_EDITION, ValuationApplicability,
    ValuationConstraintAudit, ValuationRuleDecl, ValuationVerificationReport,
    evaluate_tail_statistic, resolve_rule_for_contract, validate_elections_referenced,
    validate_product_valuation_rules, valuation_control_definitions, verify_tail_convention,
};
