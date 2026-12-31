//! Pure signed opening-to-closing reserve movement bridge, counterfactual step
//! provenance, pre-netting per-scope materiality, and residual isolation
//! (`spec/reserve-movement-bridge/`, `#640` MOV-01..03).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::comparison::{BridgeDriverContribution, ChangeDriverCategory};
use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::numerical::{DeterministicPointOutcome, NumericalPolicy, compare_deterministic_value};

pub const MOVEMENT_BRIDGE_EVIDENCE_KEY: &str = "reserve_movement_bridge";
pub const MOVEMENT_BRIDGE_FORMAT_VERSION: &str = "v1";
pub const MAX_STORED_MOVEMENT_SCOPES: usize = 512;
const DEFAULT_FALLBACK_TOLERANCE: f64 = 1e-6;
const DEDUP_CONFLICT_EPS: f64 = 1e-12;

/// Typed movement driver category (`MOV-01`, `REQ-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MovementDriverCategory {
    ExpectedRelease,
    InterestAccretion,
    NewBusiness,
    Exits,
    MortalityExperience,
    LapseExperience,
    EconomicMarket,
    AssumptionRevision,
    MethodologyChange,
    CededReinsurance,
    PortfolioTransfer,
    OtherModeledTrueUp,
}

impl MovementDriverCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExpectedRelease => "expected_release",
            Self::InterestAccretion => "interest_accretion",
            Self::NewBusiness => "new_business",
            Self::Exits => "exits",
            Self::MortalityExperience => "mortality_experience",
            Self::LapseExperience => "lapse_experience",
            Self::EconomicMarket => "economic_market",
            Self::AssumptionRevision => "assumption_revision",
            Self::MethodologyChange => "methodology_change",
            Self::CededReinsurance => "ceded_reinsurance",
            Self::PortfolioTransfer => "portfolio_transfer",
            Self::OtherModeledTrueUp => "other_modeled_true_up",
        }
    }

    pub fn parse_label(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "expected_release" | "release" => Ok(Self::ExpectedRelease),
            "interest_accretion" | "accretion" | "interest" => Ok(Self::InterestAccretion),
            "new_business" => Ok(Self::NewBusiness),
            "exits" | "terminations" => Ok(Self::Exits),
            "mortality" | "mortality_experience" => Ok(Self::MortalityExperience),
            "lapse" | "lapse_experience" => Ok(Self::LapseExperience),
            "economic" | "economic_market" | "market" => Ok(Self::EconomicMarket),
            "assumption" | "assumption_revision" => Ok(Self::AssumptionRevision),
            "methodology" | "methodology_change" | "edition" => Ok(Self::MethodologyChange),
            "reinsurance" | "ceded" | "ceded_reinsurance" => Ok(Self::CededReinsurance),
            "portfolio_transfer" | "transfer" => Ok(Self::PortfolioTransfer),
            "true_up" | "other_modeled_true_up" => Ok(Self::OtherModeledTrueUp),
            other => Err(format!("unknown movement driver category '{other}'")),
        }
    }

    /// Project a `#648` run-comparison driver category onto a `#640` movement driver leg.
    pub const fn from_comparison_driver(cat: ChangeDriverCategory) -> Self {
        match cat {
            ChangeDriverCategory::Population | ChangeDriverCategory::ProjectionDates => {
                Self::PortfolioTransfer
            }
            ChangeDriverCategory::MortalityAssumption | ChangeDriverCategory::LapseAssumption => {
                Self::AssumptionRevision
            }
            ChangeDriverCategory::CreditOrEconomicScenario
            | ChangeDriverCategory::ReinvestmentOrHedging => Self::EconomicMarket,
            ChangeDriverCategory::ValuationRuleEdition
            | ChangeDriverCategory::ProductOrPricingDefinition
            | ChangeDriverCategory::AccountMapping
            | ChangeDriverCategory::NumericalOrControlPolicy
            | ChangeDriverCategory::ExecutionPathOrDevice
            | ChangeDriverCategory::EngineBuild => Self::MethodologyChange,
            ChangeDriverCategory::Reinsurance => Self::CededReinsurance,
            ChangeDriverCategory::RandomSeed | ChangeDriverCategory::OtherConfig => {
                Self::OtherModeledTrueUp
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeAllocationMethod {
    ControlledReruns,
    DirectRollForward,
    HybridRerunAndRollForward,
}

impl BridgeAllocationMethod {
    pub fn parse_label(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "controlled_reruns" | "reruns" => Ok(Self::ControlledReruns),
            "direct_roll_forward" | "roll_forward" => Ok(Self::DirectRollForward),
            "hybrid" | "hybrid_rerun_and_roll_forward" => Ok(Self::HybridRerunAndRollForward),
            other => Err(format!("unknown bridge allocation method '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionConvention {
    SequentialStepwise,
    ShapleySymmetric,
    FirstOrderWithExplicitInteraction,
}

impl InteractionConvention {
    pub fn parse_label(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sequential" | "sequential_stepwise" | "stepwise" => Ok(Self::SequentialStepwise),
            "shapley" | "shapley_symmetric" => Ok(Self::ShapleySymmetric),
            "first_order" | "first_order_with_explicit_interaction" => {
                Ok(Self::FirstOrderWithExplicitInteraction)
            }
            other => Err(format!("unknown interaction convention '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperienceOrigin {
    Modeled,
    Observed,
}

impl ExperienceOrigin {
    pub fn parse_label(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "modeled" => Ok(Self::Modeled),
            "observed" => Ok(Self::Observed),
            other => Err(format!("unknown experience origin '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverMeasurementStatus {
    Measured,
    Unmeasured,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CounterfactualStepSpec {
    pub step_index: u32,
    pub driver: MovementDriverCategory,
    pub origin: ExperienceOrigin,
    pub counterfactual_inputs: String,
    pub comparison_population: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_run_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MovementDriverLeg {
    pub driver: MovementDriverCategory,
    pub origin: ExperienceOrigin,
    pub status: DriverMeasurementStatus,
    pub signed_amount: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_order_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmeasured_reason: Option<String>,
    pub detail: String,
}

impl MovementDriverLeg {
    pub fn measured(
        driver: MovementDriverCategory,
        origin: ExperienceOrigin,
        signed_amount: f64,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            driver,
            origin,
            status: DriverMeasurementStatus::Measured,
            signed_amount,
            step_order_index: None,
            dedup_key: None,
            unmeasured_reason: None,
            detail: detail.into(),
        }
    }

    pub fn unmeasured(
        driver: MovementDriverCategory,
        origin: ExperienceOrigin,
        reason: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            driver,
            origin,
            status: DriverMeasurementStatus::Unmeasured,
            signed_amount: 0.0,
            step_order_index: None,
            dedup_key: None,
            unmeasured_reason: Some(reason.into()),
            detail: detail.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MovementScopeKey {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_month: Option<u32>,
    pub block_id: String,
    pub basis: String,
    pub scenario_index: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MovementScopeInput {
    pub key: MovementScopeKey,
    pub metric_id: String,
    pub opening_reserve: f64,
    pub closing_reserve: f64,
    pub drivers: Vec<MovementDriverLeg>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MovementScopeBridge {
    pub key: MovementScopeKey,
    pub metric_id: String,
    pub opening_reserve: f64,
    pub closing_reserve: f64,
    pub total_change: f64,
    pub measured_total: f64,
    pub modeled_total: f64,
    pub observed_total: f64,
    pub unexplained_residual: f64,
    pub abs_unexplained_residual: f64,
    pub tolerance: f64,
    pub within_tolerance: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drivers: Vec<MovementDriverLeg>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmeasured_drivers: Vec<MovementDriverCategory>,
}

pub struct ReserveMovementBridgeInput<'a> {
    pub bridge_id: String,
    pub opening_run_id: String,
    pub closing_run_id: String,
    pub source_compare_id: Option<String>,
    pub allocation_method: BridgeAllocationMethod,
    pub interaction_convention: InteractionConvention,
    pub comparison_population: String,
    pub counterfactual_steps: Vec<CounterfactualStepSpec>,
    pub scopes: Vec<MovementScopeInput>,
    pub policy: &'a NumericalPolicy,
    pub residual_metric_id: String,
    pub residual_tolerance_override: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReserveMovementBridgeReport {
    pub format_version: String,
    pub bridge_id: String,
    pub opening_run_id: String,
    pub closing_run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_compare_id: Option<String>,
    pub allocation_method: BridgeAllocationMethod,
    pub interaction_convention: InteractionConvention,
    pub comparison_population: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub counterfactual_steps: Vec<CounterfactualStepSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<MovementScopeBridge>,
    pub deduplicated_contribution_count: usize,
    pub net_unexplained_residual: f64,
    pub gross_abs_unexplained_residual: f64,
    pub breaching_scope_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_breaching_scope: Option<MovementScopeBridge>,
    pub unmeasured_driver_count: usize,
    pub nonfinite_count: usize,
    pub numerical_policy_hash: String,
    pub residual_metric_id: String,
    pub mov01_passed: bool,
    pub mov02_passed: bool,
    pub mov03_passed: bool,
    pub detail: String,
}

impl ReserveMovementBridgeReport {
    pub fn all_passed(&self) -> bool {
        self.mov01_passed && self.mov02_passed && self.mov03_passed
    }
}

/// Project one `#648` `BridgeDriverContribution` into a deduplicated movement leg.
pub fn driver_leg_from_comparison_contribution(
    c: &BridgeDriverContribution,
    origin: ExperienceOrigin,
    detail: impl Into<String>,
) -> (MovementScopeKey, MovementDriverLeg) {
    let key = MovementScopeKey {
        period_month: c.period_month,
        block_id: c.block_id.clone(),
        basis: c.basis.clone(),
        scenario_index: c.scenario_index,
    };
    let leg = MovementDriverLeg {
        driver: MovementDriverCategory::from_comparison_driver(c.driver_category),
        origin,
        status: DriverMeasurementStatus::Measured,
        signed_amount: c.signed_amount_or_zero(),
        step_order_index: c.isolation_order_index,
        dedup_key: Some(c.contribution_key.clone()),
        unmeasured_reason: None,
        detail: detail.into(),
    };
    (key, leg)
}

trait BridgeSignedAmountExt {
    fn signed_amount_or_zero(&self) -> f64;
}

impl BridgeSignedAmountExt for BridgeDriverContribution {
    fn signed_amount_or_zero(&self) -> f64 {
        self.signed_delta
    }
}

fn validate_steps(
    method: BridgeAllocationMethod,
    steps: &[CounterfactualStepSpec],
) -> Result<(), String> {
    if matches!(
        method,
        BridgeAllocationMethod::ControlledReruns
            | BridgeAllocationMethod::HybridRerunAndRollForward
    ) && steps.is_empty()
    {
        return Err(
            "controlled rerun bridge requires non-empty ordered counterfactual_steps".to_string(),
        );
    }
    let mut prev_idx: Option<u32> = None;
    for s in steps {
        if let Some(prev) = prev_idx
            && s.step_index <= prev
        {
            return Err(format!(
                "counterfactual_steps must be strictly increasing (step_index {} after {})",
                s.step_index, prev
            ));
        }
        if s.counterfactual_inputs.trim().is_empty() {
            return Err(format!(
                "counterfactual step {} missing counterfactual_inputs",
                s.step_index
            ));
        }
        if s.comparison_population.trim().is_empty() {
            return Err(format!(
                "counterfactual step {} missing comparison_population",
                s.step_index
            ));
        }
        prev_idx = Some(s.step_index);
    }
    Ok(())
}

fn evaluate_scope_tolerance(
    expected_closing: f64,
    actual_closing: f64,
    metric_id: &str,
    fallback_metric_id: &str,
    policy: &NumericalPolicy,
    tol_override: Option<f64>,
) -> (bool, f64, bool) {
    if !expected_closing.is_finite() || !actual_closing.is_finite() {
        return (false, 0.0, true);
    }
    if let Some(tol) = tol_override {
        if !tol.is_finite() || tol < 0.0 {
            return (false, 0.0, true);
        }
        let abs_diff = (actual_closing - expected_closing).abs();
        return (abs_diff <= tol, tol, false);
    }
    let rule = policy
        .metric(metric_id)
        .or_else(|_| policy.metric(fallback_metric_id))
        .ok()
        .and_then(|m| m.deterministic.as_ref());
    match rule {
        Some(r) => match compare_deterministic_value(r, expected_closing, actual_closing) {
            DeterministicPointOutcome::Passed { effective_tol, .. } => (true, effective_tol, false),
            DeterministicPointOutcome::FailedTolerance { effective_tol, .. } => {
                (false, effective_tol, false)
            }
            DeterministicPointOutcome::FailedNonFinite { .. } => (false, 0.0, true),
        },
        None => {
            let abs_diff = (actual_closing - expected_closing).abs();
            (
                abs_diff <= DEFAULT_FALLBACK_TOLERANCE,
                DEFAULT_FALLBACK_TOLERANCE,
                false,
            )
        }
    }
}

/// Evaluate an opening-to-closing reserve movement bridge across all scopes (`MOV-01..03`).
pub fn evaluate_reserve_movement_bridge(
    input: ReserveMovementBridgeInput<'_>,
) -> ReserveMovementBridgeReport {
    let mut errors: Vec<String> = Vec::new();
    let mut mov01_ok = true;
    let mut mov02_ok = true;
    let mut mov03_ok = true;

    if input.opening_run_id.trim().is_empty() || input.closing_run_id.trim().is_empty() {
        mov03_ok = false;
        errors.push("opening_run_id and closing_run_id are required".to_string());
    }
    if input.comparison_population.trim().is_empty() {
        mov02_ok = false;
        errors.push("comparison_population is required".to_string());
    }
    if let Some(tol) = input.residual_tolerance_override
        && (!tol.is_finite() || tol < 0.0)
    {
        mov03_ok = false;
        errors.push(format!("invalid residual_tolerance_override: {tol}"));
    }
    if let Err(e) = validate_steps(input.allocation_method, &input.counterfactual_steps) {
        mov02_ok = false;
        errors.push(e);
    }
    if input.scopes.is_empty() {
        mov01_ok = false;
        errors.push("at least one movement scope is required".to_string());
    }

    let mut raw_scopes = input.scopes;
    raw_scopes.sort_by(|a, b| a.key.cmp(&b.key));

    let mut seen_scope_keys: BTreeSet<MovementScopeKey> = BTreeSet::new();
    let mut scope_bridges: Vec<MovementScopeBridge> = Vec::with_capacity(raw_scopes.len());
    let mut dedup_count = 0usize;
    let mut net_residual = 0.0_f64;
    let mut gross_abs_residual = 0.0_f64;
    let mut breaching_scope_count = 0usize;
    let mut first_breaching_scope: Option<MovementScopeBridge> = None;
    let mut unmeasured_driver_count = 0usize;
    let mut nonfinite_count = 0usize;

    for scope in raw_scopes {
        if !seen_scope_keys.insert(scope.key.clone()) {
            mov01_ok = false;
            errors.push(format!(
                "duplicate movement scope (block='{}', basis='{}', scenario={}, period={:?})",
                scope.key.block_id,
                scope.key.basis,
                scope.key.scenario_index,
                scope.key.period_month
            ));
            continue;
        }
        if !scope.opening_reserve.is_finite() || !scope.closing_reserve.is_finite() {
            nonfinite_count += 1;
            mov03_ok = false;
            errors.push(format!(
                "non-finite opening/closing reserve on block='{}' basis='{}'",
                scope.key.block_id, scope.key.basis
            ));
        }

        let mut seen_dedup: BTreeMap<String, f64> = BTreeMap::new();
        let mut kept_drivers: Vec<MovementDriverLeg> = Vec::new();
        let mut unmeasured_cats: BTreeSet<MovementDriverCategory> = BTreeSet::new();
        let mut measured_total = 0.0_f64;
        let mut modeled_total = 0.0_f64;
        let mut observed_total = 0.0_f64;

        for leg in scope.drivers {
            match leg.status {
                DriverMeasurementStatus::Measured => {
                    if !leg.signed_amount.is_finite() {
                        nonfinite_count += 1;
                        mov03_ok = false;
                        errors.push(format!(
                            "non-finite signed_amount on driver '{}' (block='{}', basis='{}')",
                            leg.driver.as_str(),
                            scope.key.block_id,
                            scope.key.basis
                        ));
                        continue;
                    }
                    if let Some(ref dk) = leg.dedup_key {
                        if let Some(&prev_amt) = seen_dedup.get(dk) {
                            if (prev_amt - leg.signed_amount).abs() > DEDUP_CONFLICT_EPS {
                                mov01_ok = false;
                                errors.push(format!(
                                    "conflicting duplicate dedup_key '{dk}': {prev_amt} vs {}",
                                    leg.signed_amount
                                ));
                            } else {
                                dedup_count += 1;
                            }
                            continue;
                        }
                        seen_dedup.insert(dk.clone(), leg.signed_amount);
                    }
                    measured_total += leg.signed_amount;
                    match leg.origin {
                        ExperienceOrigin::Modeled => modeled_total += leg.signed_amount,
                        ExperienceOrigin::Observed => observed_total += leg.signed_amount,
                    }
                    kept_drivers.push(leg);
                }
                DriverMeasurementStatus::Unmeasured => {
                    if leg
                        .unmeasured_reason
                        .as_deref()
                        .is_none_or(|r| r.trim().is_empty())
                    {
                        mov03_ok = false;
                        errors.push(format!(
                            "unmeasured driver '{}' missing non-empty unmeasured_reason",
                            leg.driver.as_str()
                        ));
                    }
                    unmeasured_driver_count += 1;
                    unmeasured_cats.insert(leg.driver);
                    kept_drivers.push(MovementDriverLeg {
                        signed_amount: 0.0,
                        ..leg
                    });
                }
            }
        }

        let total_change = scope.closing_reserve - scope.opening_reserve;
        let unexplained_residual = total_change - measured_total;
        let abs_unexplained_residual = unexplained_residual.abs();
        let expected_closing = scope.opening_reserve + measured_total;
        let (within_tolerance, tolerance, tol_nonfinite) = evaluate_scope_tolerance(
            expected_closing,
            scope.closing_reserve,
            &scope.metric_id,
            &input.residual_metric_id,
            input.policy,
            input.residual_tolerance_override,
        );
        if tol_nonfinite {
            nonfinite_count += 1;
            mov03_ok = false;
        }

        if total_change.is_finite() && unexplained_residual.is_finite() {
            net_residual += unexplained_residual;
            gross_abs_residual += abs_unexplained_residual;
        }

        let bridge = MovementScopeBridge {
            key: scope.key,
            metric_id: scope.metric_id,
            opening_reserve: scope.opening_reserve,
            closing_reserve: scope.closing_reserve,
            total_change,
            measured_total,
            modeled_total,
            observed_total,
            unexplained_residual,
            abs_unexplained_residual,
            tolerance,
            within_tolerance,
            drivers: kept_drivers,
            unmeasured_drivers: unmeasured_cats.into_iter().collect(),
        };

        if !bridge.within_tolerance {
            breaching_scope_count += 1;
            mov03_ok = false;
            if first_breaching_scope.is_none() {
                first_breaching_scope = Some(bridge.clone());
            }
        }
        scope_bridges.push(bridge);
    }

    if nonfinite_count > 0 {
        mov03_ok = false;
    }
    if breaching_scope_count > 0 {
        errors.push(format!(
            "{breaching_scope_count} scope(s) exceeded residual tolerance (gross_abs_residual={gross_abs_residual:.6}, net_residual={net_residual:.6})"
        ));
    }

    scope_bridges.truncate(MAX_STORED_MOVEMENT_SCOPES);

    let detail = if errors.is_empty() {
        format!(
            "reconciled {} scope(s); net_residual={net_residual:.6}, gross_abs_residual={gross_abs_residual:.6}, deduplicated={dedup_count}, unmeasured={unmeasured_driver_count}",
            scope_bridges.len()
        )
    } else {
        errors.join("; ")
    };

    ReserveMovementBridgeReport {
        format_version: MOVEMENT_BRIDGE_FORMAT_VERSION.to_string(),
        bridge_id: input.bridge_id,
        opening_run_id: input.opening_run_id,
        closing_run_id: input.closing_run_id,
        source_compare_id: input.source_compare_id,
        allocation_method: input.allocation_method,
        interaction_convention: input.interaction_convention,
        comparison_population: input.comparison_population,
        counterfactual_steps: input.counterfactual_steps,
        scopes: scope_bridges,
        deduplicated_contribution_count: dedup_count,
        net_unexplained_residual: net_residual,
        gross_abs_unexplained_residual: gross_abs_residual,
        breaching_scope_count,
        first_breaching_scope,
        unmeasured_driver_count,
        nonfinite_count,
        numerical_policy_hash: input.policy.policy_hash.clone(),
        residual_metric_id: input.residual_metric_id,
        mov01_passed: mov01_ok,
        mov02_passed: mov02_ok,
        mov03_passed: mov03_ok,
        detail,
    }
}

/// Built-in `ControlDefinition`s for `#640` (`MOV-01..03`), activated in `ControlCatalog v2026.12.17`.
pub fn movement_control_definitions() -> Vec<ControlDefinition> {
    let row = |id: &str, purpose: &str, freq: ControlFrequency, rule: &str| ControlDefinition {
        control_id: id.to_string(),
        owner_role: "valuation_actuary".to_string(),
        business_purpose: purpose.to_string(),
        applicable_products: ProductApplicability::All,
        applicable_bases: BasisApplicability::All,
        scope: ControlScope::Run,
        frequency: freq,
        severity: ControlSeverity::Required,
        comparison_rule: rule.to_string(),
        required_evidence: vec![MOVEMENT_BRIDGE_EVIDENCE_KEY.to_string()],
    };
    vec![
        row(
            "MOV-01",
            "Reconcile opening-to-closing reserve bridges across period, block, basis, and scenario with typed driver separation and #648 deduplication",
            ControlFrequency::EndOfRun,
            "scopes_non_empty && no_duplicate_scopes && no_conflicting_dedup_keys",
        ),
        row(
            "MOV-02",
            "Enforce repeatable step ordering, counterfactual/population provenance, modeled vs. observed separation, and zero forced residuals",
            ControlFrequency::EndOfRun,
            "valid_counterfactual_step_order && population_and_inputs_recorded",
        ),
        row(
            "MOV-03",
            "Isolate explicit unexplained residuals, evaluate pre-netting per-scope materiality, disclose unmeasured drivers, and retain dual source run IDs",
            ControlFrequency::PostPersistence,
            "breaching_scope_count == 0 && nonfinite_count == 0 && dual_run_ids_retained",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::controls::{
        ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, PublicationStatus,
        ResultQuality, derive_publication_status,
    };

    fn scope_key(block: &str, basis: &str) -> MovementScopeKey {
        MovementScopeKey {
            period_month: Some(12),
            block_id: block.to_string(),
            basis: basis.to_string(),
            scenario_index: 0,
        }
    }

    #[test]
    fn clean_and_breaching_residual_100_to_107_vs_109() {
        let policy = NumericalPolicy::default_policy();
        let legs = vec![
            MovementDriverLeg::measured(
                MovementDriverCategory::ExpectedRelease,
                ExperienceOrigin::Modeled,
                -4.0,
                "scheduled release",
            ),
            MovementDriverLeg::measured(
                MovementDriverCategory::InterestAccretion,
                ExperienceOrigin::Modeled,
                3.0,
                "reserve interest accretion",
            ),
            MovementDriverLeg::measured(
                MovementDriverCategory::NewBusiness,
                ExperienceOrigin::Observed,
                8.0,
                "new issues",
            ),
        ];

        let pass = evaluate_reserve_movement_bridge(ReserveMovementBridgeInput {
            bridge_id: "mov-clean".into(),
            opening_run_id: "open-1".into(),
            closing_run_id: "close-1".into(),
            source_compare_id: None,
            allocation_method: BridgeAllocationMethod::DirectRollForward,
            interaction_convention: InteractionConvention::SequentialStepwise,
            comparison_population: "inforce_full_block".into(),
            counterfactual_steps: Vec::new(),
            scopes: vec![MovementScopeInput {
                key: scope_key("BLK_UL", "statutory"),
                metric_id: "statutory_reserve".into(),
                opening_reserve: 100.0,
                closing_reserve: 107.0,
                drivers: legs.clone(),
            }],
            policy: &policy,
            residual_metric_id: "statutory_reserve".into(),
            residual_tolerance_override: Some(1.0),
        });
        assert!(pass.all_passed(), "detail={}", pass.detail);
        assert_eq!(pass.breaching_scope_count, 0);
        assert!((pass.net_unexplained_residual - 0.0).abs() < 1e-12);
        assert!((pass.scopes[0].modeled_total - (-1.0)).abs() < 1e-12);
        assert!((pass.scopes[0].observed_total - 8.0).abs() < 1e-12);

        let fail = evaluate_reserve_movement_bridge(ReserveMovementBridgeInput {
            bridge_id: "mov-breach".into(),
            opening_run_id: "open-1".into(),
            closing_run_id: "close-2".into(),
            source_compare_id: None,
            allocation_method: BridgeAllocationMethod::DirectRollForward,
            interaction_convention: InteractionConvention::SequentialStepwise,
            comparison_population: "inforce_full_block".into(),
            counterfactual_steps: Vec::new(),
            scopes: vec![MovementScopeInput {
                key: scope_key("BLK_UL", "statutory"),
                metric_id: "statutory_reserve".into(),
                opening_reserve: 100.0,
                closing_reserve: 109.0,
                drivers: legs,
            }],
            policy: &policy,
            residual_metric_id: "statutory_reserve".into(),
            residual_tolerance_override: Some(1.5),
        });
        assert!(fail.mov01_passed);
        assert!(fail.mov02_passed);
        assert!(!fail.mov03_passed);
        assert_eq!(fail.breaching_scope_count, 1);
        assert!((fail.net_unexplained_residual - 2.0).abs() < 1e-12);
    }

    #[test]
    fn methodology_only_and_ordered_interacting_drivers_reconcile() {
        let policy = NumericalPolicy::default_policy();
        let meth = evaluate_reserve_movement_bridge(ReserveMovementBridgeInput {
            bridge_id: "mov-meth".into(),
            opening_run_id: "open-1".into(),
            closing_run_id: "close-meth".into(),
            source_compare_id: Some("cmp-meth".into()),
            allocation_method: BridgeAllocationMethod::ControlledReruns,
            interaction_convention: InteractionConvention::SequentialStepwise,
            comparison_population: "matched_inforce_2026".into(),
            counterfactual_steps: vec![CounterfactualStepSpec {
                step_index: 1,
                driver: MovementDriverCategory::MethodologyChange,
                origin: ExperienceOrigin::Modeled,
                counterfactual_inputs: "valuation_elections={vm20_2027_transition:retrospective}"
                    .into(),
                comparison_population: "matched_inforce_2026".into(),
                step_run_id: Some("step-meth-1".into()),
            }],
            scopes: vec![MovementScopeInput {
                key: scope_key("BLK_UL", "statutory"),
                metric_id: "statutory_reserve".into(),
                opening_reserve: 250.0,
                closing_reserve: 265.0,
                drivers: vec![MovementDriverLeg::measured(
                    MovementDriverCategory::MethodologyChange,
                    ExperienceOrigin::Modeled,
                    15.0,
                    "edition transition",
                )],
            }],
            policy: &policy,
            residual_metric_id: "statutory_reserve".into(),
            residual_tolerance_override: None,
        });
        assert!(meth.all_passed(), "detail={}", meth.detail);

        let interacting = evaluate_reserve_movement_bridge(ReserveMovementBridgeInput {
            bridge_id: "mov-interact".into(),
            opening_run_id: "open-1".into(),
            closing_run_id: "close-both".into(),
            source_compare_id: None,
            allocation_method: BridgeAllocationMethod::ControlledReruns,
            interaction_convention: InteractionConvention::SequentialStepwise,
            comparison_population: "matched_inforce_2026".into(),
            counterfactual_steps: vec![
                CounterfactualStepSpec {
                    step_index: 1,
                    driver: MovementDriverCategory::MortalityExperience,
                    origin: ExperienceOrigin::Observed,
                    counterfactual_inputs: "actual_deaths_2026".into(),
                    comparison_population: "matched_inforce_2026".into(),
                    step_run_id: Some("step-1".into()),
                },
                CounterfactualStepSpec {
                    step_index: 2,
                    driver: MovementDriverCategory::MethodologyChange,
                    origin: ExperienceOrigin::Modeled,
                    counterfactual_inputs: "edition_2027_marginal_over_step_1".into(),
                    comparison_population: "matched_inforce_2026".into(),
                    step_run_id: Some("step-2".into()),
                },
            ],
            scopes: vec![MovementScopeInput {
                key: scope_key("BLK_UL", "statutory"),
                metric_id: "statutory_reserve".into(),
                opening_reserve: 100.0,
                closing_reserve: 118.0,
                drivers: vec![
                    MovementDriverLeg::measured(
                        MovementDriverCategory::MortalityExperience,
                        ExperienceOrigin::Observed,
                        6.0,
                        "step 1 mortality",
                    ),
                    MovementDriverLeg::measured(
                        MovementDriverCategory::MethodologyChange,
                        ExperienceOrigin::Modeled,
                        12.0,
                        "step 2 methodology marginal",
                    ),
                ],
            }],
            policy: &policy,
            residual_metric_id: "statutory_reserve".into(),
            residual_tolerance_override: None,
        });
        assert!(interacting.all_passed(), "detail={}", interacting.detail);

        // Out-of-order counterfactual steps fail MOV-02 loudly.
        let bad_order = evaluate_reserve_movement_bridge(ReserveMovementBridgeInput {
            bridge_id: "mov-bad-order".into(),
            opening_run_id: "open-1".into(),
            closing_run_id: "close-both".into(),
            source_compare_id: None,
            allocation_method: BridgeAllocationMethod::ControlledReruns,
            interaction_convention: InteractionConvention::SequentialStepwise,
            comparison_population: "matched_inforce_2026".into(),
            counterfactual_steps: vec![
                CounterfactualStepSpec {
                    step_index: 2,
                    driver: MovementDriverCategory::MethodologyChange,
                    origin: ExperienceOrigin::Modeled,
                    counterfactual_inputs: "step 2".into(),
                    comparison_population: "pop".into(),
                    step_run_id: None,
                },
                CounterfactualStepSpec {
                    step_index: 1,
                    driver: MovementDriverCategory::MortalityExperience,
                    origin: ExperienceOrigin::Observed,
                    counterfactual_inputs: "step 1".into(),
                    comparison_population: "pop".into(),
                    step_run_id: None,
                },
            ],
            scopes: vec![MovementScopeInput {
                key: scope_key("BLK_UL", "statutory"),
                metric_id: "statutory_reserve".into(),
                opening_reserve: 100.0,
                closing_reserve: 118.0,
                drivers: vec![],
            }],
            policy: &policy,
            residual_metric_id: "statutory_reserve".into(),
            residual_tolerance_override: Some(100.0),
        });
        assert!(!bad_order.mov02_passed);
    }

    #[test]
    fn opposite_block_residuals_fail_pre_netting_and_dedup_unmeasured_nonfinite() {
        let policy = NumericalPolicy::default_policy();
        let rep = evaluate_reserve_movement_bridge(ReserveMovementBridgeInput {
            bridge_id: "mov-opp".into(),
            opening_run_id: "open-1".into(),
            closing_run_id: "close-opp".into(),
            source_compare_id: None,
            allocation_method: BridgeAllocationMethod::DirectRollForward,
            interaction_convention: InteractionConvention::SequentialStepwise,
            comparison_population: "full_portfolio".into(),
            counterfactual_steps: Vec::new(),
            scopes: vec![
                MovementScopeInput {
                    key: scope_key("BLK_A", "statutory"),
                    metric_id: "statutory_reserve".into(),
                    opening_reserve: 100.0,
                    closing_reserve: 115.0,
                    drivers: vec![MovementDriverLeg::measured(
                        MovementDriverCategory::ExpectedRelease,
                        ExperienceOrigin::Modeled,
                        10.0,
                        "measured change",
                    )],
                },
                MovementScopeInput {
                    key: scope_key("BLK_B", "statutory"),
                    metric_id: "statutory_reserve".into(),
                    opening_reserve: 100.0,
                    closing_reserve: 105.0,
                    drivers: vec![MovementDriverLeg::measured(
                        MovementDriverCategory::ExpectedRelease,
                        ExperienceOrigin::Modeled,
                        10.0,
                        "measured change",
                    )],
                },
            ],
            policy: &policy,
            residual_metric_id: "statutory_reserve".into(),
            residual_tolerance_override: Some(1.0),
        });
        assert!(!rep.mov03_passed);
        assert!((rep.net_unexplained_residual - 0.0).abs() < 1e-12);
        assert!((rep.gross_abs_unexplained_residual - 10.0).abs() < 1e-12);
        assert_eq!(rep.breaching_scope_count, 2);

        // Dedup `#648` BridgeDriverContribution + Unmeasured disclosure + nonfinite rejection.
        let c = BridgeDriverContribution {
            contribution_key: "k1".into(),
            driver_category: ChangeDriverCategory::ValuationRuleEdition,
            period_month: Some(12),
            block_id: "BLK_A".into(),
            basis: "statutory".into(),
            scenario_index: 0,
            signed_delta: 7.0,
            isolated: true,
            isolation_order_index: Some(0),
        };
        let (k1, l1) =
            driver_leg_from_comparison_contribution(&c, ExperienceOrigin::Modeled, "from cmp");
        let (_, l1_dup) =
            driver_leg_from_comparison_contribution(&c, ExperienceOrigin::Modeled, "dup");
        let dedup_rep = evaluate_reserve_movement_bridge(ReserveMovementBridgeInput {
            bridge_id: "mov-dedup".into(),
            opening_run_id: "open-1".into(),
            closing_run_id: "close-1".into(),
            source_compare_id: Some("cmp-1".into()),
            allocation_method: BridgeAllocationMethod::HybridRerunAndRollForward,
            interaction_convention: InteractionConvention::SequentialStepwise,
            comparison_population: "matched_inforce".into(),
            counterfactual_steps: vec![CounterfactualStepSpec {
                step_index: 1,
                driver: MovementDriverCategory::MethodologyChange,
                origin: ExperienceOrigin::Modeled,
                counterfactual_inputs: "edition_2027".into(),
                comparison_population: "matched_inforce".into(),
                step_run_id: None,
            }],
            scopes: vec![MovementScopeInput {
                key: k1,
                metric_id: "statutory_reserve".into(),
                opening_reserve: 100.0,
                closing_reserve: 107.0,
                drivers: vec![
                    l1,
                    l1_dup,
                    MovementDriverLeg::unmeasured(
                        MovementDriverCategory::PortfolioTransfer,
                        ExperienceOrigin::Observed,
                        "transfer extract unavailable",
                        "unmeasured leg",
                    ),
                ],
            }],
            policy: &policy,
            residual_metric_id: "statutory_reserve".into(),
            residual_tolerance_override: None,
        });
        assert!(dedup_rep.all_passed(), "detail={}", dedup_rep.detail);
        assert_eq!(dedup_rep.deduplicated_contribution_count, 1);
        assert_eq!(dedup_rep.unmeasured_driver_count, 1);
        assert_eq!(
            dedup_rep.scopes[0].unmeasured_drivers,
            vec![MovementDriverCategory::PortfolioTransfer]
        );

        let nan_rep = evaluate_reserve_movement_bridge(ReserveMovementBridgeInput {
            bridge_id: "mov-nan".into(),
            opening_run_id: "open-1".into(),
            closing_run_id: "close-1".into(),
            source_compare_id: None,
            allocation_method: BridgeAllocationMethod::DirectRollForward,
            interaction_convention: InteractionConvention::SequentialStepwise,
            comparison_population: "full".into(),
            counterfactual_steps: Vec::new(),
            scopes: vec![MovementScopeInput {
                key: scope_key("BLK_A", "statutory"),
                metric_id: "statutory_reserve".into(),
                opening_reserve: f64::NAN,
                closing_reserve: 100.0,
                drivers: vec![],
            }],
            policy: &policy,
            residual_metric_id: "statutory_reserve".into(),
            residual_tolerance_override: None,
        });
        assert!(!nan_rep.mov03_passed);
        assert!(nan_rep.nonfinite_count >= 1);
    }

    #[test]
    fn movement_control_definitions_hold_catalog_v2026_12_16_until_pr3() {
        assert_eq!(ControlCatalog::current().catalog_version, "2026.12.19");
        assert_eq!(ControlCatalog::current().controls.len(), 61);

        let defs = movement_control_definitions();
        let ids: Vec<&str> = defs.iter().map(|d| d.control_id.as_str()).collect();
        assert_eq!(ids, vec!["MOV-01", "MOV-02", "MOV-03"]);

        let custom = ControlCatalog::try_new("test-mov", defs).unwrap();
        let inputs: BTreeMap<String, ControlCheckInput> = custom
            .controls
            .iter()
            .map(|c| {
                (
                    c.control_id.clone(),
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                )
            })
            .collect();
        let blocked = custom.evaluate(&inputs, &EvidenceBag::new());
        assert_eq!(blocked.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &blocked, None),
            PublicationStatus::Blocked
        );
    }
}
