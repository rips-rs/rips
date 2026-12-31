//! Pure assumption disposition, precedence, and pre-march table/curve coverage
//! provenance (`spec/assumption-disposition/`, `#628` Track 2B, `#635` ASM).

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssumptionProductFamily {
    UniversalLife,
    Fixed,
    DeferredAnnuity,
    Iswl,
    ParWl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssumptionDisposition {
    Applied,
    Overridden,
    Inapplicable,
    Unsupported,
    Defaulted,
}

impl AssumptionDisposition {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Overridden => "overridden",
            Self::Inapplicable => "inapplicable",
            Self::Unsupported => "unsupported",
            Self::Defaulted => "defaulted",
        }
    }
}

impl fmt::Display for AssumptionDisposition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssumptionPrecedenceTier {
    EngineDefault,
    ProductContractualTerm,
    ProductDefaultBundle,
    BasisOverrideBundle,
    OuterScenarioPath,
    ProjectionAssumptionsOverlay,
    RunConfigOverride,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssumptionBasisRole {
    OuterLoop,
    ValuationBasis(String),
}

impl AssumptionBasisRole {
    pub fn label(&self) -> String {
        match self {
            Self::OuterLoop => "outer_loop".into(),
            Self::ValuationBasis(b) => format!("valuation_basis:{b}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssumptionScenarioScope {
    Deterministic,
    PerScenarioPath,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssumptionValueRef {
    pub source: String,
    pub value_or_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_or_hash: Option<String>,
    pub units: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveAssumptionRecord {
    pub product_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub block_ids: Vec<String>,
    pub basis_role: AssumptionBasisRole,
    pub effective_date: String,
    pub scenario_scope: AssumptionScenarioScope,
    pub input_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested: Option<AssumptionValueRef>,
    pub effective: AssumptionValueRef,
    pub precedence_tier: AssumptionPrecedenceTier,
    pub winning_source: String,
    pub disposition: AssumptionDisposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TableCoverageStatus {
    ExactCoverage,
    ApprovedInterpolation {
        method: String,
        interior_range: String,
    },
    ApprovedTailClamp {
        axis: String,
        table_max: i64,
        required_max: i64,
        rule: String,
    },
    CoverageGap {
        detail: String,
    },
}

impl TableCoverageStatus {
    pub const fn is_gap(&self) -> bool {
        matches!(self, Self::CoverageGap { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableCoverageAudit {
    pub product_id: String,
    pub basis_role: AssumptionBasisRole,
    pub input_key: String,
    pub table_or_curve_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table_hash: Option<String>,
    pub required_domain: String,
    pub available_domain: String,
    pub coverage: TableCoverageStatus,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssumptionDispositionReport {
    pub records: Vec<EffectiveAssumptionRecord>,
    pub table_coverage: Vec<TableCoverageAudit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtime_substitutions: Vec<String>,
    pub reconciled_post_march: bool,
}

impl AssumptionDispositionReport {
    pub fn unsupported_records(&self) -> Vec<&EffectiveAssumptionRecord> {
        self.records
            .iter()
            .filter(|r| r.disposition == AssumptionDisposition::Unsupported)
            .collect()
    }

    pub fn coverage_gaps(&self) -> Vec<&TableCoverageAudit> {
        self.table_coverage
            .iter()
            .filter(|c| c.coverage.is_gap())
            .collect()
    }

    pub fn has_preflight_blockers(&self) -> bool {
        !self.unsupported_records().is_empty() || !self.coverage_gaps().is_empty()
    }

    pub fn format_preflight_errors(&self) -> Vec<String> {
        let mut errs = Vec::new();
        for r in self.unsupported_records() {
            let src = r
                .requested
                .as_ref()
                .map_or(r.winning_source.as_str(), |v| v.source.as_str());
            let why = r.explanation.as_deref().unwrap_or("unimplemented input");
            errs.push(format!(
                "unsupported assumption (ASM-03): product '{}' [{}] key '{}' ({src}) — {why}",
                r.product_id,
                r.basis_role.label(),
                r.input_key
            ));
        }
        for c in self.coverage_gaps() {
            if let TableCoverageStatus::CoverageGap { detail } = &c.coverage {
                errs.push(format!("assumption coverage gap (ASM-02): product '{}' [{}] key '{}' '{}' ({} vs {}) — {detail}", c.product_id, c.basis_role.label(), c.input_key, c.table_or_curve_id, c.required_domain, c.available_domain));
            }
        }
        errs
    }

    pub fn verify_single_dispositions(&self) -> Result<(), String> {
        if self.records.is_empty() {
            return Err("assumption disposition ledger is empty".into());
        }
        let mut seen = BTreeSet::new();
        for r in &self.records {
            if r.winning_source.trim().is_empty() {
                return Err(format!(
                    "blank winning_source for {} {}",
                    r.product_id, r.input_key
                ));
            }
            if !seen.insert((
                r.product_id.clone(),
                r.basis_role.label(),
                r.input_key.clone(),
            )) {
                return Err(format!(
                    "duplicate disposition for {} {}",
                    r.product_id, r.input_key
                ));
            }
        }
        Ok(())
    }
}

pub fn assumption_control_definitions() -> Vec<ControlDefinition> {
    use ControlFrequency::{EndOfRun, Preflight};
    use ControlScope::{Basis, Run};
    [
        (
            "ASM-01",
            "valuation_actuary",
            "Single unambiguous disposition and winning source for every bound assumption",
            Basis,
            Preflight,
            "every_bound_assumption_has_single_disposition_and_winning_source",
            &["assumption_disposition_ledger"][..],
        ),
        (
            "ASM-02",
            "valuation_actuary",
            "Pre-march table/curve/window coverage with zero unplanned runtime substitutions",
            Basis,
            EndOfRun,
            "table_domains_cover_horizon_and_zero_unplanned_runtime_substitutions",
            &[
                "assumption_table_coverage_audit",
                "assumption_runtime_reconciliation",
            ][..],
        ),
        (
            "ASM-03",
            "model_governance",
            "Zero unsupported requested assumptions in production valuation runs",
            Run,
            Preflight,
            "zero_unsupported_requested_assumptions_in_production",
            &["assumption_preflight_gate"][..],
        ),
    ]
    .into_iter()
    .map(
        |(id, owner, purpose, scope, frequency, rule, ev)| ControlDefinition {
            control_id: id.into(),
            owner_role: owner.into(),
            business_purpose: purpose.into(),
            applicable_products: ProductApplicability::All,
            applicable_bases: BasisApplicability::All,
            scope,
            frequency,
            severity: ControlSeverity::Required,
            comparison_rule: rule.into(),
            required_evidence: ev.iter().map(|s| (*s).into()).collect(),
        },
    )
    .collect()
}

#[cfg(test)]
mod tests {
    use crate::common::controls::{
        ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, PublicationStatus,
        ResearchExceptionConfig, ResultQuality, derive_publication_status,
    };
    use chrono::DateTime;
    use std::collections::BTreeMap;

    #[test]
    fn asm_controls_block_on_missing_evidence_and_honor_scoped_research_exception() {
        let cat = ControlCatalog::current();
        assert_eq!(cat.catalog_version, "2026.12.19");
        assert_eq!(cat.controls.len(), 61);
        let mut inp: BTreeMap<_, _> = cat
            .controls
            .iter()
            .map(|c| {
                (
                    c.control_id.clone(),
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                )
            })
            .collect();
        let mut ev = EvidenceBag::new();
        for c in &cat.controls {
            for k in &c.required_evidence {
                if k != "assumption_table_coverage_audit" {
                    ev.insert(k.clone());
                }
            }
        }
        let miss = cat.evaluate(&inp, &ev);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &miss, None),
            PublicationStatus::Blocked
        );
        assert!(matches!(
            miss.evaluations
                .iter()
                .find(|e| e.control_id == "ASM-02")
                .unwrap()
                .outcome,
            ControlOutcome::NotEvaluated { .. }
        ));

        ev.insert("assumption_table_coverage_audit");
        inp.insert(
            "ASM-03".into(),
            ControlCheckInput::Evaluate(ControlOutcome::Failed {
                reason: "unsupported".into(),
            }),
        );
        let fail = cat.evaluate(&inp, &ev);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &fail, None),
            PublicationStatus::Blocked
        );

        let exc = ResearchExceptionConfig {
            actor: "actuary@example.com".into(),
            reason: "Dynamic lapse sandbox".into(),
            scope: "ASM-03".into(),
            approved_at: DateTime::from_timestamp(1_765_555_200, 0).unwrap(),
            allow_incomplete_distributions: false,
            allow_unsupported_assumptions: true,
            allow_relaxed_numerical_policy: false,
        };
        assert!(exc.covers_control("ASM-03") && !exc.covers_control("ASM-02"));
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &fail, Some(&exc)),
            PublicationStatus::ResearchOnly
        );
    }
}
