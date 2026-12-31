//! Pure valuation rule versioning, applicability routing, tail-convention
//! auditing, and `VAL-01..03` control definitions (`spec/valuation-versioning/`,
//! `#628` Track 3A, `#639` VAL).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};

/// Canonical edition tag recorded for legacy unversioned valuation methods and bases.
pub const UNVERSIONED_EDITION: &str = "unversioned";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BusinessScope {
    AllInforce,
    ProspectiveIssues,
}

impl BusinessScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AllInforce => "all_inforce",
            Self::ProspectiveIssues => "prospective_issues",
        }
    }
}

impl fmt::Display for BusinessScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransitionElectionMatch {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValuationApplicability {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valuation_date_from: Option<NaiveDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valuation_date_to: Option<NaiveDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_date_from: Option<NaiveDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_date_to: Option<NaiveDate>,
    pub business_scope: BusinessScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_election: Option<TransitionElectionMatch>,
}

impl ValuationApplicability {
    pub fn validate(&self, rule_id: &str) -> Result<(), String> {
        if let (Some(f), Some(t)) = (self.valuation_date_from, self.valuation_date_to)
            && f > t
        {
            return Err(format!(
                "valuation rule '{rule_id}': valuation_date_from ({f}) > valuation_date_to ({t})"
            ));
        }
        if let (Some(f), Some(t)) = (self.issue_date_from, self.issue_date_to)
            && f > t
        {
            return Err(format!(
                "valuation rule '{rule_id}': issue_date_from ({f}) > issue_date_to ({t})"
            ));
        }
        if self.business_scope == BusinessScope::ProspectiveIssues
            && self.issue_date_from.is_none()
            && self.issue_date_to.is_none()
        {
            return Err(format!(
                "valuation rule '{rule_id}': business_scope 'prospective_issues' requires issue_date_from and/or issue_date_to"
            ));
        }
        if let Some(ref el) = self.requires_election
            && (el.key.trim().is_empty() || el.value.trim().is_empty())
        {
            return Err(format!(
                "valuation rule '{rule_id}': requires_election.key and value must be non-empty"
            ));
        }
        Ok(())
    }

    pub fn matches(
        &self,
        valuation_date: NaiveDate,
        issue_date: NaiveDate,
        elections: &BTreeMap<String, String>,
    ) -> bool {
        if self
            .valuation_date_from
            .is_some_and(|from| valuation_date < from)
            || self.valuation_date_to.is_some_and(|to| valuation_date > to)
        {
            return false;
        }
        if self.issue_date_from.is_some_and(|from| issue_date < from)
            || self.issue_date_to.is_some_and(|to| issue_date > to)
        {
            return false;
        }
        if let Some(ref req) = self.requires_election {
            return elections
                .get(req.key.as_str())
                .is_some_and(|actual| actual == &req.value);
        }
        true
    }

    pub fn issue_range_label(&self) -> Option<String> {
        if self.issue_date_from.is_none() && self.issue_date_to.is_none() {
            return None;
        }
        let lo = self
            .issue_date_from
            .map_or_else(|| "open".to_string(), |d| d.to_string());
        let hi = self
            .issue_date_to
            .map_or_else(|| "open".to_string(), |d| d.to_string());
        Some(format!("{lo}..={hi}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValuationRuleDecl {
    pub rule_id: String,
    pub basis: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub edition: String,
    pub assumption_set: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub company_expense: Option<String>,
    pub applicability: ValuationApplicability,
}

impl ValuationRuleDecl {
    pub fn validate(&self, require_method: bool) -> Result<(), String> {
        if self.rule_id.trim().is_empty() {
            return Err("valuation_rules entry has empty rule_id".to_string());
        }
        if self.basis.trim().is_empty() {
            return Err(format!(
                "valuation rule '{}': basis must be non-empty",
                self.rule_id
            ));
        }
        if self.edition.trim().is_empty() {
            return Err(format!(
                "valuation rule '{}': edition must be non-empty",
                self.rule_id
            ));
        }
        if self.assumption_set.trim().is_empty() {
            return Err(format!(
                "valuation rule '{}': assumption_set must be non-empty",
                self.rule_id
            ));
        }
        if require_method && self.method.as_deref().is_none_or(|m| m.trim().is_empty()) {
            return Err(format!(
                "valuation rule '{}': method is required on basis '{}'",
                self.rule_id, self.basis
            ));
        }
        self.applicability.validate(&self.rule_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedValuationRule {
    pub rule_id: String,
    pub product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cohort_id: Option<String>,
    pub basis: String,
    pub method: String,
    pub edition: String,
    pub assumption_set: String,
    pub business_scope: BusinessScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition_election: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_issue_date_range: Option<String>,
    pub policy_count: usize,
}

/// Validate a product's `[[valuation_rules]]` slice for unique `rule_id`s and
/// well-formed applicability predicates (`REQ-102`).
pub fn validate_product_valuation_rules(
    product_id: &str,
    rules: &[ValuationRuleDecl],
    require_method: bool,
) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for r in rules {
        r.validate(require_method)
            .map_err(|e| format!("product '{product_id}': {e}"))?;
        if !seen.insert(r.rule_id.as_str()) {
            return Err(format!(
                "product '{product_id}': duplicate valuation rule_id '{}'",
                r.rule_id
            ));
        }
    }
    Ok(())
}

/// Resolve the single applicable [`ValuationRuleDecl`] for one contract and
/// basis, failing loudly on zero matches or `>= 2` overlapping matches (`REQ-103`).
pub fn resolve_rule_for_contract<'a>(
    product_id: &str,
    policy_id: &str,
    basis: &str,
    rules: &'a [ValuationRuleDecl],
    valuation_date: NaiveDate,
    issue_date: NaiveDate,
    elections: &BTreeMap<String, String>,
) -> Result<&'a ValuationRuleDecl, String> {
    let candidates: Vec<&ValuationRuleDecl> = rules.iter().filter(|r| r.basis == basis).collect();
    if candidates.is_empty() {
        return Err(format!(
            "product '{product_id}' basis '{basis}': no valuation_rules declared"
        ));
    }
    let matches: Vec<&ValuationRuleDecl> = candidates
        .iter()
        .copied()
        .filter(|r| {
            r.applicability
                .matches(valuation_date, issue_date, elections)
        })
        .collect();
    match matches.as_slice() {
        [single] => Ok(*single),
        [] => {
            let cand_ids: Vec<&str> = candidates.iter().map(|r| r.rule_id.as_str()).collect();
            Err(format!(
                "VAL-01 applicability gap: product '{product_id}' policy '{policy_id}' (issue_date={issue_date}) matched 0 rules for basis '{basis}' at valuation_date={valuation_date} (elections={elections:?}; candidates={cand_ids:?})"
            ))
        }
        many => {
            let ids: Vec<&str> = many.iter().map(|r| r.rule_id.as_str()).collect();
            Err(format!(
                "VAL-01 overlapping rules: product '{product_id}' policy '{policy_id}' (issue_date={issue_date}) matched {} rules {ids:?} for basis '{basis}' at valuation_date={valuation_date}",
                many.len()
            ))
        }
    }
}

/// Reject any `RunConfig.valuation_elections` key not referenced by any active
/// product's `valuation_rules` (`REQ-102` typo safety).
pub fn validate_elections_referenced<'a, I>(
    elections: &BTreeMap<String, String>,
    all_rules: I,
) -> Result<(), String>
where
    I: IntoIterator<Item = &'a ValuationRuleDecl>,
{
    if elections.is_empty() {
        return Ok(());
    }
    let known: BTreeSet<&str> = all_rules
        .into_iter()
        .filter_map(|r| r.applicability.requires_election.as_ref())
        .map(|el| el.key.as_str())
        .collect();
    let unused: Vec<&str> = elections
        .keys()
        .map(String::as_str)
        .filter(|k| !known.contains(k))
        .collect();
    if !unused.is_empty() {
        return Err(format!(
            "valuation_elections specifies unrecognized key(s) {unused:?} not referenced by any active product's valuation_rules (referenced keys: {:?})",
            known
        ));
    }
    Ok(())
}

// ============================================================================
// VAL-02 & VAL-03: Constraints, Cross-Form Equivalence & Stochastic Tail Audit
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TailConvention {
    /// NAIC VM-20 discrete worst-`k` unweighted mean, `k = ceil((1 - alpha) * N)`.
    DiscreteWorstKCeiling,
    /// Rockafellar-Uryasev continuous-quantile CVaR with fractional weight on
    /// the boundary scenario `(1 - alpha) * N - floor((1 - alpha) * N)`.
    FractionalBoundaryCvar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TailDirection {
    /// Worst scenarios are the largest reserve liabilities (upper tail).
    UpperLiabilityWorst,
    /// Worst scenarios are the smallest / most negative surplus values (lower tail).
    LowerSurplusWorst,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TailConventionAudit {
    pub scope: String,
    pub convention: TailConvention,
    pub direction: TailDirection,
    pub aggregation_level: String,
    pub weighted: bool,
    pub scenario_count: usize,
    pub cte_level: f64,
    pub exact_tail_mass: f64,
    pub discrete_tail_count: usize,
    pub is_noninteger_tail: bool,
    pub expected_value: f64,
    pub alternative_convention_value: f64,
}

/// Evaluate a scenario distribution under an explicit `(TailConvention, TailDirection)`
/// and optional scenario `weights` (`REQ-302`).
pub fn evaluate_tail_statistic(
    samples: &[f64],
    weights: Option<&[f64]>,
    cte_level: f64,
    convention: TailConvention,
    direction: TailDirection,
) -> Result<f64, String> {
    if samples.is_empty() {
        return Err("tail evaluation requires at least 1 scenario sample".to_string());
    }
    if !cte_level.is_finite() || !(0.0..1.0).contains(&cte_level) {
        return Err(format!(
            "cte_level must be finite in [0.0, 1.0), got {cte_level}"
        ));
    }
    if samples.iter().any(|x| !x.is_finite()) {
        return Err("tail samples contain non-finite value".to_string());
    }
    let oriented: Vec<f64> = match direction {
        TailDirection::UpperLiabilityWorst => samples.to_vec(),
        TailDirection::LowerSurplusWorst => samples.iter().map(|x| -*x).collect(),
    };

    let raw = if let Some(w) = weights {
        if w.len() != oriented.len() {
            return Err(format!(
                "weights length ({}) != samples length ({})",
                w.len(),
                oriented.len()
            ));
        }
        let total_w: f64 = w.iter().sum();
        if !total_w.is_finite() || total_w <= 0.0 || w.iter().any(|x| !x.is_finite() || *x < 0.0) {
            return Err("scenario weights must be finite, non-negative, and sum > 0".to_string());
        }
        let mut pairs: Vec<(f64, f64)> = oriented
            .iter()
            .copied()
            .zip(w.iter().map(|wi| *wi / total_w))
            .collect();
        pairs.sort_by(|a, b| b.0.total_cmp(&a.0));
        let tail_prob = 1.0 - cte_level;
        match convention {
            TailConvention::DiscreteWorstKCeiling => {
                let mut acc_w = 0.0;
                let mut acc_val = 0.0;
                for (val, wi) in pairs {
                    if wi == 0.0 {
                        continue;
                    }
                    acc_w += wi;
                    acc_val += wi * val;
                    if acc_w + 1e-12 >= tail_prob {
                        break;
                    }
                }
                acc_val / acc_w
            }
            TailConvention::FractionalBoundaryCvar => {
                let mut rem = tail_prob;
                let mut acc_val = 0.0;
                for (val, wi) in pairs {
                    if rem <= 1e-15 {
                        break;
                    }
                    let take = wi.min(rem);
                    acc_val += take * val;
                    rem -= take;
                }
                acc_val / tail_prob
            }
        }
    } else {
        match convention {
            TailConvention::DiscreteWorstKCeiling => {
                crate::gpvad::aggregate_cte(&oriented, cte_level).cte
            }
            TailConvention::FractionalBoundaryCvar => {
                crate::optimal_transport::empirical_cte(&oriented, cte_level)
                    .map_err(|e| e.to_string())?
            }
        }
    };

    Ok(match direction {
        TailDirection::UpperLiabilityWorst => raw,
        TailDirection::LowerSurplusWorst => -raw,
    })
}

/// Verify an observed tail statistic against `expected_convention` and
/// `expected_direction`, explicitly distinguishing `DiscreteWorstKCeiling` from
/// `FractionalBoundaryCvar` on non-integer tail sizes (`#639` Acceptance #2).
#[expect(clippy::too_many_arguments)]
pub fn verify_tail_convention(
    scope: impl Into<String>,
    observed: f64,
    samples: &[f64],
    weights: Option<&[f64]>,
    cte_level: f64,
    expected_convention: TailConvention,
    expected_direction: TailDirection,
    aggregation_level: impl Into<String>,
    tol: f64,
) -> Result<TailConventionAudit, String> {
    let scope = scope.into();
    let aggregation_level = aggregation_level.into();
    let expected_value = evaluate_tail_statistic(
        samples,
        weights,
        cte_level,
        expected_convention,
        expected_direction,
    )?;
    let alt_conv = match expected_convention {
        TailConvention::DiscreteWorstKCeiling => TailConvention::FractionalBoundaryCvar,
        TailConvention::FractionalBoundaryCvar => TailConvention::DiscreteWorstKCeiling,
    };
    let alternative_convention_value =
        evaluate_tail_statistic(samples, weights, cte_level, alt_conv, expected_direction)?;

    let n = samples.len();
    let exact_tail_mass = (1.0 - cte_level) * (n as f64);
    let discrete_tail_count = n - crate::gpvad::discrete_cte_tail_start(n, cte_level);
    let is_noninteger_tail = (exact_tail_mass - exact_tail_mass.round()).abs() > 1e-9;

    if !observed.is_finite() || (observed - expected_value).abs() > tol {
        let near_alt = (observed - alternative_convention_value).abs() <= tol.max(1e-6);
        let hint = if near_alt {
            format!(
                " (matches substituted convention {alt_conv:?}={alternative_convention_value:.6})"
            )
        } else {
            String::new()
        };
        return Err(format!(
            "VAL-03 tail convention mismatch on '{scope}': observed {observed:.6} != expected {expected_value:.6} under {expected_convention:?}/{expected_direction:?} (tol={tol:.2e}){hint}"
        ));
    }

    Ok(TailConventionAudit {
        scope,
        convention: expected_convention,
        direction: expected_direction,
        aggregation_level,
        weighted: weights.is_some(),
        scenario_count: n,
        cte_level,
        exact_tail_mass,
        discrete_tail_count,
        is_noninteger_tail,
        expected_value,
        alternative_convention_value,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InapplicableComparisonReason {
    ModifiedCrvmAllowanceWithoutRetroAsset,
    NonLinearFloorStack,
    PathDependentDynamicCashFlows,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InapplicableComparisonRecord {
    pub scope: String,
    pub comparison: String,
    pub reason: InapplicableComparisonReason,
    pub explanation: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrossFormCheckRecord {
    pub scope: String,
    pub durations_checked: usize,
    pub max_abs_diff_recursive_vs_direct: f64,
    pub max_abs_diff_prospective_vs_retrospective: f64,
    pub opening_reserve_zero: bool,
    pub terminal_endowment_matched: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValuationConstraintAudit {
    pub scope: String,
    pub raw_reserve: f64,
    pub floored_reserve: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_floor_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_floor_name: Option<String>,
    pub negative_permitted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ceded_reserve_credit: Option<f64>,
    pub passed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ValuationVerificationReport {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraint_checks: Vec<ValuationConstraintAudit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cross_form_checks: Vec<CrossFormCheckRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tail_audits: Vec<TailConventionAudit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inapplicable_comparisons: Vec<InapplicableComparisonRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub violations: Vec<String>,
}

/// Built-in `ControlDefinition`s for `#639` (`VAL-01`, `VAL-02`, `VAL-03`),
/// activated in `ControlCatalog` `v2026.12.3`.
pub fn valuation_control_definitions() -> Vec<ControlDefinition> {
    use ControlFrequency::{EndOfRun, Preflight};
    use ControlScope::Basis;
    [
        (
            "VAL-01",
            "valuation_actuary",
            "Verify selected basis, method, rule edition, assumption set, issue cohort, and transition election without gaps or overlap",
            Basis,
            Preflight,
            "unambiguous_valuation_rule_edition_and_cohort_selection",
            &["valuation_rule_resolution_ledger"][..],
        ),
        (
            "VAL-02",
            "valuation_actuary",
            "Verify opening state, premium/benefit timing, discounting, maturity release, negative-reserve policy, ordered floor binding, and reinsurance credit bounds",
            Basis,
            EndOfRun,
            "zero_reserve_timing_floor_or_reinsurance_credit_violations",
            &["valuation_methodology_and_constraint_audit"][..],
        ),
        (
            "VAL-03",
            "valuation_actuary",
            "Verify recursive/direct/retrospective cross-form equivalence, stochastic tail convention, non-integer tail boundary handling, and inapplicable disclosures",
            Basis,
            EndOfRun,
            "verified_cross_form_equivalence_and_tail_conventions",
            &["valuation_equivalence_and_tail_audit"][..],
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
    use super::*;
    use crate::common::controls::{
        ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, PublicationStatus,
        ResultQuality, derive_publication_status,
    };

    fn sample_edition_rules() -> Vec<ValuationRuleDecl> {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        vec![
            ValuationRuleDecl {
                rule_id: "stat_vm20_2025_pre2027".into(),
                basis: "statutory".into(),
                method: Some("vm20_ul".into()),
                edition: "2025".into(),
                assumption_set: "ul_stat_2025".into(),
                company_expense: None,
                applicability: ValuationApplicability {
                    valuation_date_from: Some(d(2025, 1, 1)),
                    valuation_date_to: Some(d(2026, 12, 31)),
                    issue_date_from: None,
                    issue_date_to: None,
                    business_scope: BusinessScope::AllInforce,
                    requires_election: None,
                },
            },
            ValuationRuleDecl {
                rule_id: "stat_vm20_2025_legacy_cohort".into(),
                basis: "statutory".into(),
                method: Some("vm20_ul".into()),
                edition: "2025".into(),
                assumption_set: "ul_stat_2025".into(),
                company_expense: None,
                applicability: ValuationApplicability {
                    valuation_date_from: Some(d(2027, 1, 1)),
                    valuation_date_to: None,
                    issue_date_from: None,
                    issue_date_to: Some(d(2026, 12, 31)),
                    business_scope: BusinessScope::ProspectiveIssues,
                    requires_election: Some(TransitionElectionMatch {
                        key: "vm20_2027_transition".into(),
                        value: "prospective_only".into(),
                    }),
                },
            },
            ValuationRuleDecl {
                rule_id: "stat_vm20_2027_new_issues".into(),
                basis: "statutory".into(),
                method: Some("vm20_ul".into()),
                edition: "2027".into(),
                assumption_set: "ul_stat_2027".into(),
                company_expense: None,
                applicability: ValuationApplicability {
                    valuation_date_from: Some(d(2027, 1, 1)),
                    valuation_date_to: None,
                    issue_date_from: Some(d(2027, 1, 1)),
                    issue_date_to: None,
                    business_scope: BusinessScope::ProspectiveIssues,
                    requires_election: Some(TransitionElectionMatch {
                        key: "vm20_2027_transition".into(),
                        value: "prospective_only".into(),
                    }),
                },
            },
            ValuationRuleDecl {
                rule_id: "stat_vm20_2027_retro_all".into(),
                basis: "statutory".into(),
                method: Some("vm20_ul".into()),
                edition: "2027".into(),
                assumption_set: "ul_stat_2027".into(),
                company_expense: None,
                applicability: ValuationApplicability {
                    valuation_date_from: Some(d(2027, 1, 1)),
                    valuation_date_to: None,
                    issue_date_from: None,
                    issue_date_to: None,
                    business_scope: BusinessScope::AllInforce,
                    requires_election: Some(TransitionElectionMatch {
                        key: "vm20_2027_transition".into(),
                        value: "retrospective_all_inforce".into(),
                    }),
                },
            },
        ]
    }

    /// `#639` Acceptance #2: Edition change routing on either side of effective
    /// dates (`2026-12-31` vs `2027-01-01`), prospective vs. retrospective
    /// transition elections, and non-integer tail convention sensitivity.
    #[test]
    fn acceptance_2_edition_transition_cohorts_and_noninteger_tail_convention_guard() {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        let rules = sample_edition_rules();
        validate_product_valuation_rules("ul_standard", &rules, true).unwrap();

        // 1. Pre-transition valuation date (2026-12-31): all inforce selects 2025 edition.
        let r_pre = resolve_rule_for_contract(
            "ul_standard",
            "P_2025",
            "statutory",
            &rules,
            d(2026, 12, 31),
            d(2025, 6, 15),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            (r_pre.edition.as_str(), r_pre.assumption_set.as_str()),
            ("2025", "ul_stat_2025")
        );

        // 2. Post-transition valuation date (2027-01-01) under `prospective_only`:
        // 2026-12-31 issue stays on 2025 edition; 2027-01-01 issue routes to 2027 edition.
        let prosp_el = BTreeMap::from([("vm20_2027_transition".into(), "prospective_only".into())]);
        let r_old = resolve_rule_for_contract(
            "ul_standard",
            "P_2026_12_31",
            "statutory",
            &rules,
            d(2027, 1, 1),
            d(2026, 12, 31),
            &prosp_el,
        )
        .unwrap();
        let r_new = resolve_rule_for_contract(
            "ul_standard",
            "P_2027_01_01",
            "statutory",
            &rules,
            d(2027, 1, 1),
            d(2027, 1, 1),
            &prosp_el,
        )
        .unwrap();
        assert_eq!(r_old.edition, "2025");
        assert_eq!(r_new.edition, "2027");

        // 3. Retrospective transition election routes BOTH cohorts to 2027 edition.
        let retro_el = BTreeMap::from([(
            "vm20_2027_transition".into(),
            "retrospective_all_inforce".into(),
        )]);
        let r_retro = resolve_rule_for_contract(
            "ul_standard",
            "P_2026_12_31",
            "statutory",
            &rules,
            d(2027, 1, 1),
            d(2026, 12, 31),
            &retro_el,
        )
        .unwrap();
        assert_eq!(r_retro.edition, "2027");

        // 4. Missing election at 2027-01-01 or misspelled election key fails loudly.
        assert!(
            resolve_rule_for_contract(
                "ul_standard",
                "P_2026_12_31",
                "statutory",
                &rules,
                d(2027, 1, 1),
                d(2026, 12, 31),
                &BTreeMap::new(),
            )
            .is_err()
        );
        let typo_el = BTreeMap::from([("vm20_2027_transiton".into(), "prospective_only".into())]);
        assert!(validate_elections_referenced(&typo_el, &rules).is_err());

        // 5. Non-integer tail size: N = 7 scenarios at CTE70 => exact tail mass = 2.1 scenarios.
        // Hand-worked distribution where discrete worst-3 mean (102.0) and fractional
        // boundary CVaR ((103.5 + 102.5 + 0.1 * 100.0) / 2.1 = 102.857143) are < 0.85% apart!
        let hand_dist = [94.0, 96.0, 98.0, 99.0, 100.0, 102.5, 103.5];
        let audit = verify_tail_convention(
            "ul_standard:statutory",
            102.0,
            &hand_dist,
            None,
            0.70,
            TailConvention::DiscreteWorstKCeiling,
            TailDirection::UpperLiabilityWorst,
            "block_aggregate",
            1e-9,
        )
        .unwrap();
        assert!(audit.is_noninteger_tail);
        assert_eq!(audit.discrete_tail_count, 3);
        assert!((audit.alternative_convention_value - (216.0 / 2.1)).abs() < 1e-12);

        // Substituting FractionalBoundaryCvar (216.0 / 2.1 = 102.857143) MUST fail loudly
        // even though totals are within < 1%!
        let sub_err = verify_tail_convention(
            "ul_standard:statutory",
            216.0 / 2.1,
            &hand_dist,
            None,
            0.70,
            TailConvention::DiscreteWorstKCeiling,
            TailDirection::UpperLiabilityWorst,
            "block_aggregate",
            1e-6,
        )
        .unwrap_err();
        assert!(
            sub_err.contains("substituted convention FractionalBoundaryCvar"),
            "{sub_err}"
        );
    }

    /// `#639` Acceptance #3: Reproducible passing example, deliberately failing
    /// example, and missing-evidence (`NotEvaluated` -> `Blocked`) reporting.
    #[test]
    fn acceptance_3_passing_failing_and_missing_evidence_val_controls() {
        let cat = ControlCatalog::current();
        assert_eq!(cat.catalog_version, "2026.12.19");
        assert_eq!(cat.controls.len(), 61);

        let mut all_ev = EvidenceBag::new();
        for c in &cat.controls {
            for k in &c.required_evidence {
                all_ev.insert(k.clone());
            }
        }
        let mut inputs: BTreeMap<String, ControlCheckInput> = cat
            .controls
            .iter()
            .map(|c| {
                (
                    c.control_id.clone(),
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                )
            })
            .collect();

        // 1. Passing example -> Eligible.
        let pass_rep = cat.evaluate(&inputs, &all_ev);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &pass_rep, None),
            PublicationStatus::Eligible
        );

        // 2. Deliberately failing example (wrong cohort / substituted tail) -> Blocked.
        inputs.insert(
            "VAL-03".into(),
            ControlCheckInput::Evaluate(ControlOutcome::Failed {
                reason: "substituted FractionalBoundaryCvar on non-integer N=7 CTE70 tail".into(),
            }),
        );
        let fail_rep = cat.evaluate(&inputs, &all_ev);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &fail_rep, None),
            PublicationStatus::Blocked
        );

        // 3. Missing evidence (`valuation_methodology_and_constraint_audit` omitted):
        // Even if caller supplies `Passed`, CTL-02 forces `NotEvaluated` and blocks release.
        inputs.insert(
            "VAL-03".into(),
            ControlCheckInput::Evaluate(ControlOutcome::Passed),
        );
        let mut partial_ev = EvidenceBag::new();
        for c in &cat.controls {
            for k in &c.required_evidence {
                if k != "valuation_methodology_and_constraint_audit" {
                    partial_ev.insert(k.clone());
                }
            }
        }
        let miss_rep = cat.evaluate(&inputs, &partial_ev);
        let val02 = miss_rep
            .evaluations
            .iter()
            .find(|e| e.control_id == "VAL-02")
            .unwrap();
        assert_eq!(
            val02.outcome,
            ControlOutcome::NotEvaluated {
                reason: "missing_evidence: valuation_methodology_and_constraint_audit".into()
            }
        );
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &miss_rep, None),
            PublicationStatus::Blocked
        );
    }
}
