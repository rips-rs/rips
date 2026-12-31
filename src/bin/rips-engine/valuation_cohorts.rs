//! Pre-grouping valuation rule resolution and conditional cohort splitting
//! (`spec/valuation-versioning`, `#628` Track 3A, `#639` `VAL-01`).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use actuarial_math::common::{
    BusinessScope, ResolvedValuationRule, UNVERSIONED_EDITION, ValuationRuleDecl,
    resolve_rule_for_contract, validate_elections_referenced,
};
use chrono::NaiveDate;
use flexible_engine::product_config::{CompanyExpense, ValuationBasisConfig};
use flexible_engine::valuation_assumptions::resolve_basis_set;
use flexible_engine::valuation_method::ValuationMethodLibrary;
use rips::engine::RunConfig;

use crate::alm_setup::parse_contract_issue_date;
use crate::contracts::Contract;
use crate::product_catalog::{ProductCatalog, ProductDeclaration};

/// Output of pre-grouping valuation rule resolution (`VAL-01`).
#[derive(Debug, Clone, Default)]
pub(crate) struct ValuationCohortPlan {
    /// Per-policy cohort slug (`policy_id -> cohort_slug`), populated **only** for
    /// products whose contracts in this run split across `>= 2` distinct rule tuples.
    pub policy_cohorts: HashMap<u64, String>,
    /// Canonical sorted ledger of resolved `(valuation_config_key -> basis -> rule)`
    /// entries recorded on `RunManifest.resolved_valuation_rules`.
    pub resolved_rules: BTreeMap<String, BTreeMap<String, ResolvedValuationRule>>,
}

fn sanitize_cohort_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "cohort".to_string()
    } else {
        trimmed.to_string()
    }
}

fn basis_config_from_rule(
    product_id: &str,
    rule: &ValuationRuleDecl,
) -> anyhow::Result<ValuationBasisConfig> {
    let company_expense = match rule.company_expense.as_deref() {
        None => None,
        Some("include") => Some(CompanyExpense::Include),
        Some("exclude") => Some(CompanyExpense::Exclude),
        Some(other) => {
            return Err(anyhow::anyhow!(
                "product '{product_id}' valuation_rule '{}': invalid company_expense '{other}' \
                 (expected 'include' or 'exclude')",
                rule.rule_id
            ));
        }
    };
    Ok(ValuationBasisConfig {
        name: rule.basis.clone(),
        method: rule.method.clone(),
        edition: Some(rule.edition.clone()),
        assumption_set: Some(rule.assumption_set.clone()),
        tax_multiplier: None,
        derived_from: None,
        company_expense,
        hydrated: false,
        recipe: None,
    })
}

fn synthesize_cohort_bases(
    product_id: &str,
    legacy_bases: &[ValuationBasisConfig],
    matched_rules_by_basis: &BTreeMap<String, &ValuationRuleDecl>,
) -> anyhow::Result<Vec<ValuationBasisConfig>> {
    let mut out = Vec::with_capacity(legacy_bases.len() + matched_rules_by_basis.len());
    let mut seen = BTreeSet::new();
    for legacy in legacy_bases {
        if let Some(rule) = matched_rules_by_basis.get(&legacy.name) {
            if legacy.is_derived() {
                return Err(anyhow::anyhow!(
                    "product '{product_id}': basis '{}' is declared as a derived tax basis in \
                     `[[valuation_bases]]` and cannot also be overridden by `[[valuation_rules]]` \
                     (rule '{}')",
                    legacy.name,
                    rule.rule_id
                ));
            }
            out.push(basis_config_from_rule(product_id, rule)?);
        } else {
            out.push(legacy.clone());
        }
        seen.insert(legacy.name.clone());
    }
    for (basis_name, rule) in matched_rules_by_basis {
        if !seen.contains(basis_name) {
            out.push(basis_config_from_rule(product_id, rule)?);
        }
    }
    Ok(out)
}

/// Evaluate `[[valuation_rules]]` and `RunConfig.valuation_elections` across all
/// loaded products and contracts, hydrating single- or multi-cohort
/// `ValuationBasisConfig`s onto `catalog`.
pub(crate) fn resolve_valuation_cohorts(
    run_config: &RunConfig,
    contracts: &[Contract],
    catalog: &mut ProductCatalog,
    method_library: &ValuationMethodLibrary,
) -> anyhow::Result<ValuationCohortPlan> {
    let all_rules = catalog
        .declarations
        .values()
        .flat_map(ProductDeclaration::valuation_rules);
    validate_elections_referenced(&run_config.valuation_elections, all_rules)
        .map_err(anyhow::Error::msg)?;

    let mut contracts_by_product: BTreeMap<&str, Vec<(&Contract, NaiveDate)>> = BTreeMap::new();
    for c in contracts {
        let pid = c.product_id.as_str();
        if !catalog.declarations.contains_key(pid) {
            continue;
        }
        let issue_date =
            parse_contract_issue_date(c.policy_id, &c.issue_date, run_config.projection_date)?;
        contracts_by_product
            .entry(pid)
            .or_default()
            .push((c, issue_date));
    }

    let requested_inner_bases: BTreeSet<&str> = run_config
        .inner_loop
        .as_ref()
        .map(|il| il.bases.iter().map(String::as_str).collect())
        .unwrap_or_default();

    let mut policy_cohorts: HashMap<u64, String> = HashMap::new();
    let mut resolved_rules: BTreeMap<String, BTreeMap<String, ResolvedValuationRule>> =
        BTreeMap::new();

    for (&pid, product_contracts) in &contracts_by_product {
        let decl = &catalog.declarations[pid];
        let base_ul = decl.as_ul().cloned();
        let is_ul = base_ul.is_some();
        let declared_rules: Vec<ValuationRuleDecl> = decl.valuation_rules().to_vec();
        let legacy_bases: Vec<ValuationBasisConfig> = decl.valuation_bases().to_vec();
        let basis_names: BTreeSet<String> = legacy_bases
            .iter()
            .map(|b| b.name.clone())
            .chain(declared_rules.iter().map(|r| r.basis.clone()))
            .collect();

        if is_ul {
            for r in &declared_rules {
                let is_primary = matches!(
                    r.basis.as_str(),
                    "statutory" | "gaap" | "best_estimate" | "tax"
                ) || requested_inner_bases.contains(r.basis.as_str());
                if is_primary && r.method.is_none() {
                    return Err(anyhow::anyhow!(
                        "UL product '{pid}' valuation_rule '{}' (basis '{}') must specify `method`",
                        r.rule_id,
                        r.basis
                    ));
                }
            }
        }

        let rule_by_id: HashMap<&str, &ValuationRuleDecl> = declared_rules
            .iter()
            .map(|r| (r.rule_id.as_str(), r))
            .collect();
        let rule_governed_bases: BTreeSet<&str> =
            declared_rules.iter().map(|r| r.basis.as_str()).collect();

        let mut sig_to_policies: BTreeMap<Vec<(String, String)>, Vec<u64>> = BTreeMap::new();
        for (c, issue_date) in product_contracts {
            let mut sig = Vec::with_capacity(rule_governed_bases.len());
            for &bname in &rule_governed_bases {
                let matched = resolve_rule_for_contract(
                    pid,
                    &c.policy_id.to_string(),
                    bname,
                    &declared_rules,
                    run_config.projection_date,
                    *issue_date,
                    &run_config.valuation_elections,
                )
                .map_err(anyhow::Error::msg)?;
                sig.push((bname.to_string(), matched.rule_id.clone()));
            }
            sig_to_policies.entry(sig).or_default().push(c.policy_id);
        }

        let multi_cohort = sig_to_policies.len() >= 2;
        for (idx, (sig, member_ids)) in sig_to_policies.iter().enumerate() {
            let cohort_slug = multi_cohort.then(|| {
                let tag = sig
                    .first()
                    .map_or_else(|| "default".into(), |(_, rid)| sanitize_cohort_slug(rid));
                let slug = format!("c{}_{tag}", idx + 1);
                for &policy_id in member_ids {
                    policy_cohorts.insert(policy_id, slug.clone());
                }
                slug
            });

            let matched_map: BTreeMap<String, &ValuationRuleDecl> = sig
                .iter()
                .map(|(b, rid)| (b.clone(), rule_by_id[rid.as_str()]))
                .collect();
            let synthesized = synthesize_cohort_bases(pid, &legacy_bases, &matched_map)?;
            let pid_owned = pid.to_string();

            if let Some(ref ul_template) = base_ul {
                let mut cohort_cfg = ul_template.clone();
                cohort_cfg.valuation_bases = synthesized.clone();
                cohort_cfg
                    .hydrate_with_library(method_library)
                    .map_err(|e| {
                        anyhow::anyhow!("Failed to hydrate valuation methods for '{pid}': {e}")
                    })?;
                if let Some(ref slug) = cohort_slug {
                    let vkey = format!("{pid}@{slug}");
                    if idx == 0 {
                        catalog.effective_ul_configs.remove(pid);
                        if legacy_bases.is_empty()
                            && let Some(decl) = catalog.declarations.get_mut(pid)
                        {
                            *decl = ProductDeclaration::UniversalLife(Box::new(cohort_cfg.clone()));
                        }
                    }
                    catalog
                        .cohort_ul_configs
                        .insert(vkey.clone(), cohort_cfg.clone());
                    catalog.effective_ul_configs.insert(vkey, cohort_cfg);
                } else if !declared_rules.is_empty() {
                    if let Some(decl) = catalog.declarations.get_mut(pid) {
                        *decl = ProductDeclaration::UniversalLife(Box::new(cohort_cfg.clone()));
                    }
                    catalog
                        .effective_ul_configs
                        .insert(pid_owned.clone(), cohort_cfg);
                }
            } else if let Some(ref slug) = cohort_slug {
                if idx == 0
                    && legacy_bases.is_empty()
                    && let Some(decl) = catalog.declarations.get_mut(pid)
                {
                    decl.set_valuation_bases(synthesized.clone());
                }
                catalog
                    .cohort_non_ul_bases
                    .insert(format!("{pid}@{slug}"), synthesized.clone());
            } else if !declared_rules.is_empty()
                && let Some(decl) = catalog.declarations.get_mut(pid)
            {
                decl.set_valuation_bases(synthesized.clone());
            }

            let cohort_key = cohort_slug
                .as_ref()
                .map_or_else(|| pid_owned.clone(), |slug| format!("{pid}@{slug}"));
            let cohort_entry = resolved_rules.entry(cohort_key).or_default();
            let default_label = |bname: &str| {
                catalog
                    .declarations
                    .get(pid)
                    .map_or("formula_schedule", |d| d.default_method_label(bname))
            };

            for bname in &basis_names {
                if let Some(rule) = matched_map.get(bname) {
                    let assumption_set = run_config
                        .basis_overrides
                        .get(bname)
                        .cloned()
                        .unwrap_or_else(|| rule.assumption_set.clone());
                    let method = rule
                        .method
                        .clone()
                        .unwrap_or_else(|| default_label(bname).into());
                    cohort_entry.insert(
                        bname.clone(),
                        ResolvedValuationRule {
                            rule_id: rule.rule_id.clone(),
                            product_id: pid_owned.clone(),
                            cohort_id: cohort_slug.clone(),
                            basis: bname.clone(),
                            method,
                            edition: rule.edition.clone(),
                            assumption_set,
                            business_scope: rule.applicability.business_scope,
                            transition_election: rule
                                .applicability
                                .requires_election
                                .as_ref()
                                .map(|e| format!("{}={}", e.key, e.value)),
                            matched_issue_date_range: rule.applicability.issue_range_label(),
                            policy_count: member_ids.len(),
                        },
                    );
                } else if let Some(bcfg) = synthesized.iter().find(|b| &b.name == bname) {
                    let set = || {
                        resolve_basis_set(bname, &run_config.basis_overrides, &synthesized)
                            .to_string()
                    };
                    let (method, edition, assumption_set) = if bcfg.is_derived() {
                        (
                            "derived_irc807".into(),
                            UNVERSIONED_EDITION.into(),
                            format!(
                                "derived_from:{}",
                                bcfg.derived_from.as_deref().unwrap_or("unknown")
                            ),
                        )
                    } else if bcfg.is_binding_only() && is_ul {
                        ("aux_binding".into(), UNVERSIONED_EDITION.into(), set())
                    } else if let Some(ref m) = bcfg.method {
                        let ed = bcfg
                            .edition
                            .clone()
                            .or_else(|| {
                                method_library
                                    .get(m)
                                    .map(|e| e.effective_edition().to_string())
                            })
                            .unwrap_or_else(|| UNVERSIONED_EDITION.into());
                        (m.clone(), ed, set())
                    } else {
                        (
                            default_label(bname).into(),
                            UNVERSIONED_EDITION.into(),
                            set(),
                        )
                    };
                    cohort_entry.insert(
                        bname.clone(),
                        ResolvedValuationRule {
                            rule_id: format!("legacy_default:{pid}:{bname}"),
                            product_id: pid_owned.clone(),
                            cohort_id: cohort_slug.clone(),
                            basis: bname.clone(),
                            method,
                            edition,
                            assumption_set,
                            business_scope: BusinessScope::AllInforce,
                            transition_election: None,
                            matched_issue_date_range: None,
                            policy_count: member_ids.len(),
                        },
                    );
                }
            }
        }
    }

    Ok(ValuationCohortPlan {
        policy_cohorts,
        resolved_rules,
    })
}

// ============================================================================
// Runtime VAL-02 & VAL-03 Verification Assembly (`#628` Track 3A, `#639`)
// ============================================================================

#[derive(Debug, Clone, Default)]
pub(crate) struct BreakdownAuditAccumulator {
    pub constraint_checks: Vec<actuarial_math::common::ValuationConstraintAudit>,
    pub tail_audits: Vec<actuarial_math::common::TailConventionAudit>,
    pub violations: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ValuationVerificationSeed {
    pub has_reserve_valuation: bool,
    pub cross_form_checks: Vec<actuarial_math::common::CrossFormCheckRecord>,
    pub inapplicable_comparisons: Vec<actuarial_math::common::InapplicableComparisonRecord>,
    pub cross_form_violations: Vec<String>,
    pub policy_valuation_key: HashMap<String, String>,
    pub ul_floor_negative_permitted: HashMap<(String, String), bool>,
    pub block_negative_permitted: HashMap<(String, String), bool>,
    pub yrt_only_blocks: BTreeSet<String>,
}

fn recipe_has_non_negative_floor(recipe: &flexible_engine::reserve_recipe::ReserveRecipe) -> bool {
    use flexible_engine::reserve_recipe::FloorKind;
    recipe.floors.stack.iter().any(|f| match f {
        FloorKind::Zero
        | FloorKind::CashSurrenderValue
        | FloorKind::TabularCost { .. }
        | FloorKind::NetPremiumReserve { .. } => true,
        FloorKind::FixedAmount { amount } => *amount >= 0.0,
        FloorKind::Unitary | FloorKind::ShadowAccountFunded { .. } => false,
    })
}

fn recipe_guarantees_non_negative_nsl(
    recipe: &flexible_engine::reserve_recipe::ReserveRecipe,
) -> bool {
    use flexible_engine::reserve_recipe::{AggregationSpec, ReportedReserveRule, ReserveComponent};
    let non_neg_floor = recipe_has_non_negative_floor(recipe);
    if !non_neg_floor || !recipe.offsets.stack.is_empty() {
        return false;
    }
    match &recipe.reported_reserve_rule {
        ReportedReserveRule::MaxOf { components }
            if components.contains(&ReserveComponent::Npr) =>
        {
            true
        }
        _ => matches!(recipe.aggregation, AggregationSpec::Single),
    }
}

pub(crate) type ObservedModelRiskTails<'a> = (f64, &'a BTreeMap<String, (f64, f64)>);

#[expect(clippy::too_many_arguments)]
fn record_tail_audit(
    scope: String,
    observed: f64,
    samples: &[f64],
    cte_level: f64,
    conv: actuarial_math::common::TailConvention,
    agg_level: &str,
    tol: f64,
    acc: &mut BreakdownAuditAccumulator,
) {
    match actuarial_math::common::verify_tail_convention(
        scope,
        observed,
        samples,
        None,
        cte_level,
        conv,
        actuarial_math::common::TailDirection::UpperLiabilityWorst,
        agg_level,
        tol,
    ) {
        Ok(a) => acc.tail_audits.push(a),
        Err(e) => acc.violations.push(e),
    }
}

impl ValuationVerificationSeed {
    pub(crate) fn build(
        run_config: &RunConfig,
        groups: &[crate::affinity::AffinityGroup],
        catalog: &ProductCatalog,
        schedules: &crate::alm_setup::LoadedReserveSchedules,
        inner_loop_configs: Option<&HashMap<String, flexible_engine::InnerLoopConfig<'_>>>,
        reinsurance: Option<&crate::pipeline::LoadedReinsurance>,
        reinsurance_report: Option<&insurance_core::alm::reinsurance::ReinsuranceValidationReport>,
    ) -> Self {
        use actuarial_math::common::{InapplicableComparisonReason, InapplicableComparisonRecord};
        use actuarial_math::reinsurance::Treaty;
        use insurance_core::alm::BlockProduct;
        use insurance_core::alm::transaction_generator::BOOKED_RESERVE_BASIS;

        let has_inner_valuations =
            inner_loop_configs.is_some_and(|m| m.values().any(|c| !c.valuations.is_empty()));
        let has_deferred_annuity = groups
            .iter()
            .any(|g| matches!(g.product, BlockProduct::DeferredAnnuity(_)));
        let has_reserve_valuation = has_inner_valuations
            || has_deferred_annuity
            || !schedules.fixed.is_empty()
            || !schedules.iswl.is_empty()
            || !schedules.par_wl.is_empty();

        let mut policy_valuation_key = HashMap::new();
        for g in groups {
            let vkey = g.key.valuation_config_key();
            for c in &g.contracts {
                policy_valuation_key.insert(c.policy_id.to_string(), vkey.clone());
            }
        }

        let mut ul_floor_negative_permitted: HashMap<(String, String), bool> = HashMap::new();
        for (vkey, ul_cfg) in &catalog.effective_ul_configs {
            for bcfg in &ul_cfg.valuation_bases {
                if let Some(ref recipe) = bcfg.recipe {
                    ul_floor_negative_permitted.insert(
                        (vkey.clone(), bcfg.name.clone()),
                        !recipe_has_non_negative_floor(recipe),
                    );
                }
            }
            for bcfg in &ul_cfg.valuation_bases {
                if let Some(ref src) = bcfg.derived_from {
                    let src_perm = ul_floor_negative_permitted
                        .get(&(vkey.clone(), src.clone()))
                        .copied()
                        .unwrap_or(false);
                    ul_floor_negative_permitted.insert((vkey.clone(), bcfg.name.clone()), src_perm);
                }
            }
        }

        let mut inapplicable_comparisons = schedules.inapplicable_comparisons.clone();
        let mut seen_inapp: BTreeSet<(String, String)> = inapplicable_comparisons
            .iter()
            .map(|r| (r.scope.clone(), r.comparison.clone()))
            .collect();

        let mut block_negative_permitted: HashMap<(String, String), bool> = HashMap::new();
        let mark_block_basis = |map: &mut HashMap<(String, String), bool>,
                                block_id: &str,
                                basis: &str,
                                neg_ok: bool| {
            let adj_active = run_config.block_adjustments.contains_key(block_id);
            map.entry((block_id.to_string(), basis.to_string()))
                .and_modify(|cur| *cur = *cur || neg_ok || adj_active)
                .or_insert(neg_ok || adj_active);
        };

        for g in groups {
            let pkey = g.key.product_key();
            let vkey = g.key.valuation_config_key();
            match &g.product {
                BlockProduct::Fixed(_) => {
                    let any_neg = schedules
                        .fixed
                        .iter()
                        .filter(|(k, _)| *k == &pkey || k.starts_with(&format!("{pkey}@")))
                        .any(|(_, s)| s.reserves.terminal.iter().any(|&v| v < -1e-12));
                    mark_block_basis(
                        &mut block_negative_permitted,
                        &g.block_id,
                        BOOKED_RESERVE_BASIS,
                        any_neg,
                    );
                }
                BlockProduct::Iswl(_) | BlockProduct::ParWl(_) => {
                    mark_block_basis(
                        &mut block_negative_permitted,
                        &g.block_id,
                        BOOKED_RESERVE_BASIS,
                        false,
                    );
                }
                BlockProduct::DeferredAnnuity(_) => {
                    mark_block_basis(
                        &mut block_negative_permitted,
                        &g.block_id,
                        "account_value",
                        false,
                    );
                    let scope = format!("{vkey}:account_value");
                    if seen_inapp.insert((scope.clone(), "prospective_vs_retrospective".into())) {
                        inapplicable_comparisons.push(InapplicableComparisonRecord {
                            scope,
                            comparison: "prospective_vs_retrospective".into(),
                            reason: InapplicableComparisonReason::PathDependentDynamicCashFlows,
                            explanation: "deferred annuity account-value liability evolves with path-dependent crediting and withdrawals".into(),
                        });
                    }
                }
                BlockProduct::UniversalLife(_) => {}
            }

            if let Some(il_cfg) = inner_loop_configs.and_then(|m| m.get(&pkey)) {
                for val in &il_cfg.valuations {
                    let neg_ok = val
                        .recipe
                        .as_ref()
                        .is_none_or(|r| !recipe_guarantees_non_negative_nsl(r));
                    mark_block_basis(
                        &mut block_negative_permitted,
                        &g.block_id,
                        &val.basis_name,
                        neg_ok,
                    );
                    let scope = format!("{vkey}:{}", val.basis_name);
                    if seen_inapp.insert((scope.clone(), "prospective_vs_retrospective".into())) {
                        let (reason, explanation) = if val
                            .recipe
                            .as_ref()
                            .is_some_and(|r| !r.floors.stack.is_empty())
                        {
                            (
                                InapplicableComparisonReason::NonLinearFloorStack,
                                "inner-loop recipe applies a non-linear floor stack so closed-form linear retrospective accumulation does not hold".into(),
                            )
                        } else {
                            (
                                InapplicableComparisonReason::PathDependentDynamicCashFlows,
                                "inner-loop projection reserve depends on path-dependent fund mechanics, charges, or dynamic crediting".into(),
                            )
                        };
                        inapplicable_comparisons.push(InapplicableComparisonRecord {
                            scope,
                            comparison: "prospective_vs_retrospective".into(),
                            reason,
                            explanation,
                        });
                    }
                }
            }
            if let Some(ul_cfg) = catalog.effective_ul_configs.get(&vkey) {
                for bcfg in &ul_cfg.valuation_bases {
                    if let Some(ref src) = bcfg.derived_from {
                        let src_neg = block_negative_permitted
                            .get(&(g.block_id.clone(), src.clone()))
                            .copied()
                            .unwrap_or(false);
                        mark_block_basis(
                            &mut block_negative_permitted,
                            &g.block_id,
                            &bcfg.name,
                            src_neg,
                        );
                    }
                }
            }
        }
        inapplicable_comparisons
            .sort_by(|a, b| (&a.scope, &a.comparison).cmp(&(&b.scope, &b.comparison)));

        let mut yrt_only_blocks = BTreeSet::new();
        if let (Some(loaded), Some(rep)) = (reinsurance, reinsurance_report) {
            let mut block_has_yrt: HashMap<&str, bool> = HashMap::new();
            let mut block_has_coins: HashMap<&str, bool> = HashMap::new();
            for g in groups {
                if let Some(tid) = rep.matched_treaties.get(&g.key.product_id) {
                    match loaded.config.treaty_by_id(tid) {
                        Some(Treaty::Yrt(_)) => {
                            block_has_yrt.insert(g.block_id.as_str(), true);
                        }
                        Some(Treaty::Coinsurance(_)) => {
                            block_has_coins.insert(g.block_id.as_str(), true);
                        }
                        None => {}
                    }
                }
            }
            for (bid, &has_yrt) in &block_has_yrt {
                if has_yrt && !block_has_coins.get(bid).copied().unwrap_or(false) {
                    yrt_only_blocks.insert((*bid).to_string());
                }
            }
        }

        Self {
            has_reserve_valuation,
            cross_form_checks: schedules.cross_form_checks.clone(),
            inapplicable_comparisons,
            cross_form_violations: schedules.cross_form_violations.clone(),
            policy_valuation_key,
            ul_floor_negative_permitted,
            block_negative_permitted,
            yrt_only_blocks,
        }
    }

    pub(crate) fn is_block_negative_permitted(&self, block_id: &str, basis: &str) -> bool {
        self.block_negative_permitted
            .get(&(block_id.to_string(), basis.to_string()))
            .copied()
            .unwrap_or(true)
    }

    pub(crate) fn is_any_block_negative_permitted(&self, basis: &str) -> bool {
        let mut any = false;
        let mut matched = false;
        for ((_, b), &neg_ok) in &self.block_negative_permitted {
            if b == basis {
                matched = true;
                any |= neg_ok;
            }
        }
        !matched || any
    }

    pub(crate) fn audit_breakdown(
        &self,
        policy_id: &str,
        alm_month: u32,
        basis: &str,
        bd: &flexible_engine::breakdown::ReserveBreakdown,
        acc: &mut BreakdownAuditAccumulator,
    ) {
        use actuarial_math::common::{TailConvention, ValuationConstraintAudit};
        use flexible_engine::aggregation::AggregationKind;

        let vkey = self
            .policy_valuation_key
            .get(policy_id)
            .map_or("", String::as_str);
        let neg_permitted = self
            .ul_floor_negative_permitted
            .get(&(vkey.to_string(), basis.to_string()))
            .copied()
            .unwrap_or(bd.floor_values.is_empty());
        let scope = format!("policy:{policy_id}:m{alm_month}:{basis}");

        let check_single = |label: &str,
                            s: &flexible_engine::breakdown::ReserveBreakdown,
                            violations: &mut Vec<String>|
         -> bool {
            let tol = 1e-6 * s.nsl.abs().max(s.subtotal.abs()).max(1.0);
            let mut ok = true;
            if !s.subtotal.is_finite()
                || !s.floored_reserve.is_finite()
                || !s.nsl.is_finite()
                || s.invariant_residual() > tol
            {
                violations.push(format!(
                    "VAL-02: {label} breakdown arithmetic residual {} exceeds {tol:.2e}",
                    s.invariant_residual()
                ));
                ok = false;
            }
            if s.floored_reserve + tol < s.subtotal
                || s.floor_values
                    .iter()
                    .any(|&fv| s.floored_reserve + tol < fv)
            {
                violations.push(format!(
                    "VAL-02: {label} floored_reserve {:.6} fell below subtotal {:.6} or floor stack {:?}",
                    s.floored_reserve, s.subtotal, s.floor_values
                ));
                ok = false;
            }
            let floor_ok = match s.binding_floor_index {
                Some(idx) => {
                    idx < s.floor_values.len()
                        && s.binding_floor_name.is_some()
                        && (s.floored_reserve - s.floor_values[idx]).abs() <= tol
                }
                None => {
                    let exp = if s.floor_values.is_empty() && !neg_permitted {
                        s.subtotal.max(0.0)
                    } else {
                        s.subtotal
                    };
                    s.binding_floor_name.is_none() && (s.floored_reserve - exp).abs() <= tol
                }
            };
            if !floor_ok {
                violations.push(format!(
                    "VAL-02: {label} floor provenance mismatch (idx={:?}, name={:?}, subtotal={:.6}, floored={:.6})",
                    s.binding_floor_index, s.binding_floor_name, s.subtotal, s.floored_reserve
                ));
                ok = false;
            }
            if !neg_permitted && s.floored_reserve < -tol {
                violations.push(format!(
                    "VAL-02: {label} negative floored_reserve {:.6} on non-negative basis",
                    s.floored_reserve
                ));
                ok = false;
            }
            ok
        };

        let passed = if let Some(ref scen_bds) = bd.scenario_breakdowns {
            let mut all_ok = bd.nsl.is_finite();
            if !all_ok {
                acc.violations
                    .push(format!("VAL-02: {scope} non-finite aggregated nsl"));
            }
            for (i, child) in scen_bds.iter().enumerate() {
                all_ok &= check_single(&format!("{scope}:scen{i}"), child, &mut acc.violations);
            }
            if let (Some(comps), Some(rep)) = (&bd.reported_reserve_components, bd.reported_reserve)
                && !comps.is_empty()
            {
                let max_c = comps.values().copied().fold(f64::NEG_INFINITY, f64::max);
                if !rep.is_finite() || (rep - max_c).abs() > 1e-6 * rep.abs().max(1.0) {
                    acc.violations.push(format!(
                        "VAL-02: {scope} MaxOf reported_reserve {rep:.6} != max component {max_c:.6}"
                    ));
                    all_ok = false;
                }
            }
            if let Some(ref meta) = bd.aggregation_metadata
                && meta.kind == AggregationKind::Cte
                && let Some(alpha) = meta.cte_level
                && !scen_bds.is_empty()
            {
                let samples: Vec<f64> = scen_bds.iter().map(|c| c.nsl).collect();
                record_tail_audit(
                    format!("{scope}:recipe_cte"),
                    bd.nsl,
                    &samples,
                    alpha,
                    TailConvention::DiscreteWorstKCeiling,
                    "policy_recipe_cte",
                    1e-6 * bd.nsl.abs().max(1.0),
                    acc,
                );
            }
            all_ok
        } else {
            check_single(&scope, bd, &mut acc.violations)
        };

        let floored_reserve = if bd.scenario_breakdowns.is_some() {
            bd.nsl
        } else {
            bd.floored_reserve
        };
        acc.constraint_checks.push(ValuationConstraintAudit {
            scope,
            raw_reserve: bd.subtotal,
            floored_reserve,
            binding_floor_index: bd.binding_floor_index,
            binding_floor_name: bd.binding_floor_name.clone(),
            negative_permitted: neg_permitted,
            ceded_reserve_credit: None,
            passed,
        });
    }

    fn audit_gross_and_credit(
        &self,
        scope: String,
        block_id: Option<&str>,
        gross: f64,
        neg_ok: bool,
        ceded: Option<f64>,
        acc: &mut BreakdownAuditAccumulator,
    ) {
        let tol = 1e-6 * gross.abs().max(1.0);
        let mut passed = gross.is_finite() && (neg_ok || gross >= -tol);
        if !passed {
            acc.violations.push(format!(
                "VAL-02: {scope} invalid reserve {gross:.6} (negative_permitted={neg_ok})"
            ));
        }
        if let Some(credit) = ceded {
            let in_bounds = if gross >= 0.0 {
                credit >= -tol && credit <= gross + tol
            } else {
                credit <= tol && credit >= gross - tol
            };
            let yrt_bad =
                block_id.is_some_and(|b| self.yrt_only_blocks.contains(b)) && credit.abs() > tol;
            if !credit.is_finite() || yrt_bad || !in_bounds {
                acc.violations.push(format!(
                    "VAL-02: {scope} invalid ceded reserve credit {credit:.6} (gross={gross:.6}, yrt_only={yrt_bad})"
                ));
                passed = false;
            }
        }
        acc.constraint_checks
            .push(actuarial_math::common::ValuationConstraintAudit {
                scope,
                raw_reserve: gross,
                floored_reserve: gross,
                binding_floor_index: None,
                binding_floor_name: None,
                negative_permitted: neg_ok,
                ceded_reserve_credit: ceded,
                passed,
            });
    }

    pub(crate) fn verify_single_run_valuation(
        &self,
        result: &insurance_core::alm::AlmRunResult,
        mut acc: BreakdownAuditAccumulator,
        remaining_breakdowns: &HashMap<
            (String, u32, String),
            flexible_engine::breakdown::ReserveBreakdown,
        >,
    ) -> Option<actuarial_math::common::ValuationVerificationReport> {
        if !self.has_reserve_valuation {
            return None;
        }
        let mut sorted_rem: Vec<_> = remaining_breakdowns.iter().collect();
        sorted_rem.sort_by(|a, b| a.0.cmp(b.0));
        for ((pid, month, basis), bd) in sorted_rem {
            self.audit_breakdown(pid, *month, basis, bd, &mut acc);
        }

        let mut prev_violations = self.cross_form_violations.clone();
        prev_violations.append(&mut acc.violations);
        acc.violations = prev_violations;

        let mut block_ids: Vec<&String> = result.block_results.keys().collect();
        block_ids.sort();
        for bid in block_ids {
            let months = &result.block_results[bid];
            for m in months.iter().take(months.len().saturating_sub(1)) {
                let mut bases: Vec<_> = m.total_reserves.iter().collect();
                bases.sort_by(|a, b| a.0.cmp(b.0));
                for (basis, &val) in bases {
                    let neg_ok = self.is_block_negative_permitted(bid, basis);
                    if !val.is_finite() || (!neg_ok && val < -1e-6 * val.abs().max(1.0)) {
                        acc.violations.push(format!(
                            "VAL-02: block:{bid}:m{}:{basis} invalid reserve {val:.6} (negative_permitted={neg_ok})",
                            m.month
                        ));
                    }
                }
            }
            if let Some(last) = months.last() {
                let mut bases: Vec<_> = last.total_reserves.iter().collect();
                bases.sort_by(|a, b| a.0.cmp(b.0));
                for (basis, &gross) in bases {
                    let ceded = result
                        .reinsurance_summary
                        .get(bid)
                        .and_then(|r| r.ending_reserve_credit.get(basis))
                        .copied();
                    self.audit_gross_and_credit(
                        format!("block:{bid}:ending:{basis}"),
                        Some(bid),
                        gross,
                        self.is_block_negative_permitted(bid, basis),
                        ceded,
                        &mut acc,
                    );
                }
            }
        }

        acc.constraint_checks.sort_by(|a, b| a.scope.cmp(&b.scope));
        acc.tail_audits.sort_by(|a, b| a.scope.cmp(&b.scope));
        Some(actuarial_math::common::ValuationVerificationReport {
            constraint_checks: acc.constraint_checks,
            cross_form_checks: self.cross_form_checks.clone(),
            tail_audits: acc.tail_audits,
            inapplicable_comparisons: self.inapplicable_comparisons.clone(),
            violations: acc.violations,
        })
    }

    pub(crate) fn verify_multi_scenario_valuation(
        &self,
        complete_summaries: &[&insurance_core::alm::scenario_runner::ScenarioSummary],
        model_risk_tails: Option<ObservedModelRiskTails<'_>>,
    ) -> Option<actuarial_math::common::ValuationVerificationReport> {
        use actuarial_math::common::{TailConvention, ValuationVerificationReport};

        if !self.has_reserve_valuation {
            return None;
        }
        let mut acc = BreakdownAuditAccumulator {
            violations: self.cross_form_violations.clone(),
            ..Default::default()
        };

        for s in complete_summaries {
            for bid in &self.yrt_only_blocks {
                if let Some(reins) = s.reinsurance_summary.get(bid) {
                    for (basis, &cred) in &reins.ending_reserve_credit {
                        if !cred.is_finite() || cred.abs() > 1e-6 {
                            acc.violations.push(format!(
                                "VAL-02: scenario:{}:block:{bid}:{basis} YRT-only block reported non-zero reserve credit {cred:.6}",
                                s.scenario_index
                            ));
                        }
                    }
                }
            }
            let mut bases: Vec<_> = s.final_reserves.iter().collect();
            bases.sort_by(|a, b| a.0.cmp(b.0));
            for (basis, &gross) in bases {
                let (mut ceded_sum, mut has_ceded) = (0.0, false);
                for r in s.reinsurance_summary.values() {
                    if let Some(&c) = r.ending_reserve_credit.get(basis) {
                        ceded_sum += c;
                        has_ceded = true;
                    }
                }
                self.audit_gross_and_credit(
                    format!("scenario:{}:ending:{basis}", s.scenario_index),
                    None,
                    gross,
                    self.is_any_block_negative_permitted(basis),
                    has_ceded.then_some(ceded_sum),
                    &mut acc,
                );
            }
        }

        if let Some((cte_level, metrics)) = model_risk_tails {
            for (name, &(base_cte, discrete_cte)) in metrics {
                let samples: Vec<f64> = match name.as_str() {
                    "final_total_account_value" => complete_summaries
                        .iter()
                        .map(|s| s.final_total_account_value)
                        .collect(),
                    "total_net_cash_outflow" => complete_summaries
                        .iter()
                        .map(|s| -s.total_net_cash_flow)
                        .collect(),
                    other => other
                        .strip_prefix("final_reserves.")
                        .map(|b| {
                            complete_summaries
                                .iter()
                                .filter_map(|s| s.final_reserves.get(b).copied())
                                .collect()
                        })
                        .unwrap_or_default(),
                };
                if samples.is_empty() {
                    continue;
                }
                let tol = 1e-6 * base_cte.abs().max(discrete_cte.abs()).max(1.0);
                for (tag, obs, conv) in [
                    (
                        "continuous_cvar",
                        base_cte,
                        TailConvention::FractionalBoundaryCvar,
                    ),
                    (
                        "discrete_naic_cte",
                        discrete_cte,
                        TailConvention::DiscreteWorstKCeiling,
                    ),
                ] {
                    record_tail_audit(
                        format!("model_risk:{name}:{tag}"),
                        obs,
                        &samples,
                        cte_level,
                        conv,
                        "outer_scenario_fan",
                        tol,
                        &mut acc,
                    );
                }
            }
        } else if complete_summaries.len() >= 2 {
            let all_bases: BTreeSet<_> = complete_summaries
                .iter()
                .flat_map(|s| s.final_reserves.keys().cloned())
                .collect();
            for basis in all_bases {
                let vals: Vec<f64> = complete_summaries
                    .iter()
                    .filter_map(|s| s.final_reserves.get(&basis).copied())
                    .collect();
                if vals.len() == complete_summaries.len() && vals.iter().all(|v| v.is_finite()) {
                    let obs = actuarial_math::gpvad::aggregate_cte(&vals, 0.70).cte;
                    record_tail_audit(
                        format!("scenario_fan:final_reserves.{basis}:cte70"),
                        obs,
                        &vals,
                        0.70,
                        TailConvention::DiscreteWorstKCeiling,
                        "outer_scenario_fan",
                        1e-6 * obs.abs().max(1.0),
                        &mut acc,
                    );
                }
            }
        }

        acc.constraint_checks.sort_by(|a, b| a.scope.cmp(&b.scope));
        acc.tail_audits.sort_by(|a, b| a.scope.cmp(&b.scope));
        Some(ValuationVerificationReport {
            constraint_checks: acc.constraint_checks,
            cross_form_checks: self.cross_form_checks.clone(),
            tail_audits: acc.tail_audits,
            inapplicable_comparisons: self.inapplicable_comparisons.clone(),
            violations: acc.violations,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actuarial_math::common::RateTableRegistry;
    use actuarial_math::fixed::FixedProductTemplate;
    use flexible_engine::product_config::ProductConfigFile;
    use flexible_engine::reserve_recipe::FloorKind;

    use crate::affinity::{BlockComposition, FixedProductDecl, build_affinity_groups_with_cohorts};

    fn test_contract(policy_id: u64, product_id: &str, issue_date: &str) -> Contract {
        Contract {
            policy_id,
            product_id: product_id.into(),
            issue_age: 35,
            gender: "M".into(),
            risk_class: "NS".into(),
            face_amount: 100_000.0,
            annual_premium: 1_200.0,
            premium_mode: None,
            issue_date: issue_date.into(),
            audit: false,
            db_option: None,
            loan_balance: 0.0,
            loan_accrued_interest: 0.0,
            loan_rate: None,
            loaned_fund_spread: None,
            minimum_monthly_premium: None,
            fund_value: 0.0,
            premium_offset: false,
            par_wl: None,
            fixed_annuity: None,
            va_inforce: None,
            rila_inforce: None,
            inforce: None,
        }
    }

    fn fixtures() -> (ValuationMethodLibrary, ProductConfigFile) {
        let lib = ValuationMethodLibrary::from_toml(
            r#"
[[methods]]
name = "vm20_ul_stat"
edition = "2025"
recipe = { projection_basis = "guaranteed", floors = { stack = [{ kind = "zero" }] } }
[[methods]]
name = "vm20_ul_stat"
edition = "2027"
recipe = { projection_basis = "guaranteed", floors = { stack = [{ kind = "fixed_amount", amount = 100.0 }] } }
[[methods]]
name = "be_continue"
recipe = { projection_basis = "current", valuation_premium = { kind = "continue" } }
"#,
        )
        .unwrap();
        let pcfg = ProductConfigFile::from_toml(
            r#"
[product]
product_id = "ul_test"
product_type = "UL"
guaranteed_interest_rate = 0.03
[[valuation_bases]]
name = "best_estimate"
method = "be_continue"
assumption_set = "ul_be_2025Q1"
[[valuation_rules]]
rule_id = "stat_2025_legacy"
basis = "statutory"
method = "vm20_ul_stat"
edition = "2025"
assumption_set = "ul_stat_2025Q1"
applicability = { valuation_date_from = "2025-01-01", issue_date_to = "2026-12-31", business_scope = "prospective_issues", requires_election = { key = "vm20_2027_transition", value = "prospective_only" } }
[[valuation_rules]]
rule_id = "stat_2027_new"
basis = "statutory"
method = "vm20_ul_stat"
edition = "2027"
assumption_set = "ul_stat_2027Q1"
applicability = { valuation_date_from = "2027-01-01", issue_date_from = "2027-01-01", business_scope = "prospective_issues", requires_election = { key = "vm20_2027_transition", value = "prospective_only" } }
[[valuation_rules]]
rule_id = "stat_2027_retro"
basis = "statutory"
method = "vm20_ul_stat"
edition = "2027"
assumption_set = "ul_stat_2027Q1"
applicability = { valuation_date_from = "2027-01-01", business_scope = "all_inforce", requires_election = { key = "vm20_2027_transition", value = "retrospective_all" } }
"#,
        )
        .unwrap();
        (lib, pcfg)
    }

    fn ul_catalog(mut pcfg: ProductConfigFile, lib: &ValuationMethodLibrary) -> ProductCatalog {
        pcfg.hydrate_with_library(lib).unwrap();
        let ul = HashMap::from([(pcfg.product.product_id.clone(), pcfg)]);
        ProductCatalog::try_from_maps(
            &ul,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        )
        .unwrap()
    }

    #[test]
    fn prospective_split_creates_two_cohorts_while_retrospective_election_stays_zero_overhead() {
        let (lib, pcfg) = fixtures();
        let contracts = vec![
            test_contract(101, "ul_test", "2025-06-15"),
            test_contract(102, "ul_test", "2027-02-01"),
        ];
        let comp = BlockComposition::resolve(&[], &["ul_test".into()].into()).unwrap();
        let reg = RateTableRegistry::new();

        let mut cat_prosp = ul_catalog(pcfg.clone(), &lib);
        let cfg_prosp = RunConfig {
            projection_date: NaiveDate::from_ymd_opt(2027, 3, 31).unwrap(),
            valuation_elections: BTreeMap::from([(
                "vm20_2027_transition".into(),
                "prospective_only".into(),
            )]),
            ..Default::default()
        };
        let plan_prosp =
            resolve_valuation_cohorts(&cfg_prosp, &contracts, &mut cat_prosp, &lib).unwrap();
        assert_eq!(plan_prosp.policy_cohorts.len(), 2);
        let (c101, c102) = (
            &plan_prosp.policy_cohorts[&101],
            &plan_prosp.policy_cohorts[&102],
        );
        assert_ne!(c101, c102);

        let groups = build_affinity_groups_with_cohorts(
            &contracts,
            &cat_prosp,
            &reg,
            &comp,
            Some(&plan_prosp.policy_cohorts),
        )
        .unwrap();
        assert_eq!(groups.len(), 2);
        assert!(
            groups
                .iter()
                .all(|g| g.block_id == "ul_test" && g.key.product_key().contains("_vc_"))
        );

        let floors_for = |cat: &ProductCatalog, k: &str| {
            cat.effective_ul_configs[k]
                .valuation_bases
                .iter()
                .find(|b| b.name == "statutory")
                .unwrap()
                .recipe
                .as_ref()
                .unwrap()
                .floors
                .stack
                .clone()
        };
        assert_eq!(
            floors_for(&cat_prosp, &format!("ul_test@{c101}")),
            vec![FloorKind::Zero]
        );
        assert_eq!(
            floors_for(&cat_prosp, &format!("ul_test@{c102}")),
            vec![FloorKind::FixedAmount { amount: 100.0 }]
        );

        let mut cat_retro = ul_catalog(pcfg, &lib);
        let cfg_retro = RunConfig {
            projection_date: NaiveDate::from_ymd_opt(2027, 3, 31).unwrap(),
            valuation_elections: BTreeMap::from([(
                "vm20_2027_transition".into(),
                "retrospective_all".into(),
            )]),
            ..Default::default()
        };
        let plan_retro =
            resolve_valuation_cohorts(&cfg_retro, &contracts, &mut cat_retro, &lib).unwrap();
        assert!(plan_retro.policy_cohorts.is_empty());
        let groups_retro =
            build_affinity_groups_with_cohorts(&contracts, &cat_retro, &reg, &comp, None).unwrap();
        assert_eq!(groups_retro.len(), 1);
        assert_eq!(groups_retro[0].key.product_key(), "ul_test_M_NS_age35");
        assert_eq!(
            floors_for(&cat_retro, "ul_test"),
            vec![FloorKind::FixedAmount { amount: 100.0 }]
        );
    }

    #[test]
    fn unused_election_key_and_fixed_product_cohort_split_behave_deterministically() {
        let (lib, _) = fixtures();
        let contracts = vec![
            test_contract(201, "TERM_20", "2025-05-01"),
            test_contract(202, "TERM_20", "2027-05-01"),
        ];
        #[derive(serde::Deserialize)]
        struct Wrap {
            valuation_rules: Vec<ValuationRuleDecl>,
        }
        let w: Wrap = toml::from_str(
            r#"
[[valuation_rules]]
rule_id = "term_stat_2025"
basis = "statutory"
edition = "2025"
assumption_set = "term_stat_2025Q1"
applicability = { issue_date_to = "2026-12-31", business_scope = "prospective_issues" }
[[valuation_rules]]
rule_id = "term_stat_2027"
basis = "statutory"
edition = "2027"
assumption_set = "term_stat_2027Q1"
applicability = { issue_date_from = "2027-01-01", business_scope = "prospective_issues" }
"#,
        )
        .unwrap();

        let mut catalog = ProductCatalog::default();
        catalog
            .insert_unique(
                "TERM_20".into(),
                ProductDeclaration::Fixed(FixedProductDecl {
                    template: FixedProductTemplate::Term {
                        term_years: 20,
                        premium_term: None,
                        is_decreasing: false,
                    },
                    valuation_bases: vec![],
                    valuation_rules: w.valuation_rules,
                }),
            )
            .unwrap();

        let bad_cfg = RunConfig {
            projection_date: NaiveDate::from_ymd_opt(2027, 6, 30).unwrap(),
            valuation_elections: BTreeMap::from([("misspelled_election".into(), "x".into())]),
            ..Default::default()
        };
        assert!(
            resolve_valuation_cohorts(&bad_cfg, &contracts, &mut catalog, &lib)
                .unwrap_err()
                .to_string()
                .contains("misspelled_election")
        );

        let ok_cfg = RunConfig {
            projection_date: NaiveDate::from_ymd_opt(2027, 6, 30).unwrap(),
            ..Default::default()
        };
        let plan = resolve_valuation_cohorts(&ok_cfg, &contracts, &mut catalog, &lib).unwrap();
        assert_eq!(plan.policy_cohorts.len(), 2);
        assert_eq!(catalog.cohort_non_ul_bases.len(), 2);
        let editions: Vec<&str> = plan
            .resolved_rules
            .values()
            .map(|m| m["statutory"].edition.as_str())
            .collect();
        assert_eq!(editions, vec!["2025", "2027"]);
    }
}
