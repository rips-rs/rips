//! Batch Processing for UL Projections
//!
//! Runs projections (with or without inner loop reserves) across a collection
//! of policies. Groups policies by shared characteristics to minimize
//! redundant data resolution, then projects in parallel.
//!
//! # Design
//!
//! The batch API separates **what to project** (`BatchPolicy`) from
//! **how to project** (`BatchConfig`). Shared resources — mortality tables,
//! COI table references, valuation assumptions — are resolved once per
//! unique group and reused across all policies in that group.
//!
//! # Example
//!
//! ```ignore
//! let results = ProjectionBatch::new(&engine, &product_config, &registry)
//!     .with_assumptions(&assumption_registry, issue_date)
//!     .with_inner_loops(InnerLoopFrequency::Annual)
//!     .with_max_months(600)
//!     .run(&policies)?;
//! ```

use std::collections::HashMap;
use std::hash::Hash;

use chrono::NaiveDate;
use rayon::prelude::*;

use crate::assumptions::bridge::to_flexible_assumptions;
use crate::assumptions::{AssembledAssumptions, AssumptionResolver};
use crate::aux_resolver::{InnerBasisAux, resolve_basis_aux_from_recipe};
use crate::product_config::{InnerLoopBasis, PolicyInputs, ProductConfigFile};
use crate::valuation_assumptions::ValuationAssumptionRegistry;
use crate::{
    DeathBenefitOption, FlexibleAssumptions, FlexibleProductEngine, FlexibleProjection,
    InnerLoopConfig, InnerLoopFrequency, PolicyOverrides, ProjectionBasis, UniversalLifeProduct,
};
use actuarial_math::common::{RateTable, RateTableRegistry};
use actuarial_math::error::{ActuarialError, ActuarialResult};

// ============================================================================
// Input types
// ============================================================================

/// A single policy to project in a batch.
#[derive(Debug, Clone)]
pub struct BatchPolicy {
    /// Unique identifier for this policy. User-assigned, must be unique within a batch.
    pub policy_id: u64,
    /// Policy inputs (issue age, face amount, premium, characteristics).
    pub inputs: PolicyInputs,
    /// Annual premium for the projection. If `None`, defaults to
    /// `inputs.target_premium`.
    pub annual_premium: Option<f64>,
}

/// Configuration for a batch projection run.
#[derive(Debug, Clone)]
pub struct BatchConfig {
    /// Credited rate for the outer loop projection.
    pub outer_credited_rate: f64,
    /// Maximum projection months.
    pub max_months: u32,
    /// Inner loop reserve frequency. `None` = no reserves (outer loop only).
    pub inner_loop_frequency: Option<InnerLoopFrequency>,
    /// Policy issue date for assumption resolution.
    pub issue_date: NaiveDate,
    /// Minimum batch size before parallelizing. Below this, runs sequentially.
    pub parallel_threshold: usize,
    /// Which assumption basis drives the outer loop mortality.
    /// Defaults to `"best_estimate"`. Must exist in the assumption set.
    pub outer_basis_name: String,
}

impl Default for BatchConfig {
    fn default() -> Self {
        Self {
            outer_credited_rate: 0.04,
            max_months: 600,
            inner_loop_frequency: None,
            issue_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            parallel_threshold: 100,
            outer_basis_name: "best_estimate".to_string(),
        }
    }
}

// ============================================================================
// Output types
// ============================================================================

/// Result of a single policy projection within a batch.
#[derive(Debug)]
pub struct BatchResult {
    /// Policy identifier (matches `BatchPolicy::policy_id`).
    pub policy_id: u64,
    /// The projection, or an error message if the projection failed.
    pub result: Result<FlexibleProjection, String>,
}

/// Summary statistics from a batch run.
#[derive(Debug, Default)]
pub struct BatchSummary {
    /// Total policies processed.
    pub total: usize,
    /// Successful projections.
    pub succeeded: usize,
    /// Failed projections.
    pub failed: usize,
    /// Number of unique affinity groups.
    pub groups: usize,
    /// Wall-clock time for the batch.
    pub elapsed: std::time::Duration,
}

// ============================================================================
// Affinity grouping
// ============================================================================

/// Key for grouping policies that share the same resolved data.
///
/// Policies with the same affinity key reuse the same built product template,
/// COI table reference, and mortality tables — avoiding redundant resolution.
///
/// Stores the canonical sorted `(key, value)` characteristic pairs directly so
/// `Eq` / `Hash` compare full values with zero hash-collision risk.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AffinityKey {
    issue_age: u32,
    db_option: Option<DeathBenefitOption>,
    /// Sorted `(key, value)` characteristic pairs for collision-free equality.
    characteristics: Vec<(String, String)>,
}

impl AffinityKey {
    fn from_inputs(inputs: &PolicyInputs) -> Self {
        let mut characteristics: Vec<(String, String)> = inputs
            .characteristics
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        characteristics.sort_unstable();
        Self {
            issue_age: inputs.issue_age,
            db_option: inputs.db_option,
            characteristics,
        }
    }
}

/// Resolved shared data for an affinity group.
struct AffinityGroup<'a> {
    /// Template product (face_amount and premium are per-policy overrides).
    product_template: UniversalLifeProduct,
    /// Resolved Current COI table reference.
    current_coi_table: &'a RateTable,
    /// Resolved Guaranteed COI table reference (falls back to Current only when
    /// no separate Guaranteed COI mapping is declared on the product).
    guaranteed_coi_table: &'a RateTable,
    /// Optional NLG required-premium schedule table.
    nlg_schedule: Option<&'a RateTable>,
    /// Optional basic-NLG Minimum Monthly Premium rate table.
    basic_nlg_mmp_table: Option<&'a RateTable>,
    /// Optional CG-bucket COI tables A / B.
    cg_coi_table_a: Option<&'a RateTable>,
    cg_coi_table_b: Option<&'a RateTable>,
    /// Optional shadow-account COI tables parallel to `nlg.shadow_accounts`.
    shadow_coi_tables: Vec<Option<&'a RateTable>>,
    /// Policy indices in this group.
    policy_indices: Vec<usize>,
}

impl<'a> AffinityGroup<'a> {
    fn coi_table_for(&self, basis: ProjectionBasis) -> &'a RateTable {
        match basis {
            ProjectionBasis::Current => self.current_coi_table,
            ProjectionBasis::Guaranteed => self.guaranteed_coi_table,
        }
    }

    fn attach_nlg_tables<'b>(
        &'b self,
        mut assumptions: FlexibleAssumptions<'b>,
    ) -> FlexibleAssumptions<'b>
    where
        'a: 'b,
    {
        if let Some(table) = self.nlg_schedule {
            assumptions = assumptions.with_nlg_schedule(table);
        }
        if let Some(table) = self.basic_nlg_mmp_table {
            assumptions = assumptions.with_basic_nlg_mmp_table(table);
        }
        if self.cg_coi_table_a.is_some() {
            assumptions.cg_coi_table_a = self.cg_coi_table_a;
        }
        if self.cg_coi_table_b.is_some() {
            assumptions.cg_coi_table_b = self.cg_coi_table_b;
        }
        if !self.shadow_coi_tables.is_empty() {
            assumptions = assumptions.with_shadow_coi_tables(self.shadow_coi_tables.clone());
        }
        assumptions
    }
}

// ============================================================================
// Batch runner
// ============================================================================

/// Runs batch projections with affinity grouping and parallelism.
///
/// Pre-resolves shared resources per affinity group, then projects all
/// policies (optionally with inner loop reserves) in parallel.
pub fn run_batch(
    policies: &[BatchPolicy],
    config: &BatchConfig,
    engine: &FlexibleProductEngine,
    product_config: &ProductConfigFile,
    registry: &RateTableRegistry,
    assumption_registry: Option<&ValuationAssumptionRegistry>,
) -> ActuarialResult<(Vec<BatchResult>, BatchSummary)> {
    let start = std::time::Instant::now();

    if policies.is_empty() {
        return Ok((
            Vec::new(),
            BatchSummary {
                elapsed: start.elapsed(),
                ..Default::default()
            },
        ));
    }

    // ── Validate per-policy constraints & group by affinity key ──
    let mut groups: HashMap<AffinityKey, Vec<usize>> = HashMap::new();
    for (i, policy) in policies.iter().enumerate() {
        product_config.constraints.validate(&policy.inputs)?;
        let key = AffinityKey::from_inputs(&policy.inputs);
        groups.entry(key).or_default().push(i);
    }
    let num_groups = groups.len();

    // ── Build per-group shared data ─────────────────────────────
    let mut affinity_groups: Vec<AffinityGroup> = Vec::with_capacity(num_groups);
    for (key, indices) in &groups {
        // Use the first policy in the group as template
        let first = &policies[indices[0]];
        let product_template = product_config
            .build_with_registry(first.inputs.clone(), registry)
            .map_err(|e| {
                ActuarialError::FlexibleProduct(format!(
                    "Failed to build product for group (age={}, chars={:?}): {}",
                    key.issue_age, key.characteristics, e
                ))
            })?;

        let current_coi_name = product_template
            .resolved_table("coi", ProjectionBasis::Current)
            .ok_or_else(|| {
                ActuarialError::FlexibleProduct(format!(
                    "No COI table resolved for group (age={})",
                    key.issue_age
                ))
            })?;
        let current_coi_table = registry
            .resolve_with_characteristics(current_coi_name, &product_template.characteristics)?;
        let guaranteed_coi_table =
            match product_template.resolved_table("coi", ProjectionBasis::Guaranteed) {
                Some(guar_name) if guar_name != current_coi_name => registry
                    .resolve_with_characteristics(guar_name, &product_template.characteristics)?,
                _ => current_coi_table,
            };

        let nlg_schedule = if product_template.nlg.as_ref().is_some_and(|n| n.enabled) {
            match product_template.resolved_table("nlg_schedule", ProjectionBasis::Current) {
                Some(name) => match registry.resolve_single(name) {
                    Ok(t) => Some(t),
                    Err(_) => {
                        tracing::warn!(
                            product = %product_template.product_id,
                            table = name,
                            "run_batch: NLG guarantee schedule table not found in registry"
                        );
                        None
                    }
                },
                None => None,
            }
        } else {
            None
        };
        let basic_nlg_mmp_table = match product_template
            .basic_nlg
            .as_ref()
            .and_then(|b| b.rate_table_name.as_deref())
        {
            Some(name) => Some(
                registry.resolve_with_characteristics(name, &product_template.characteristics)?,
            ),
            None => None,
        };
        let (cg_coi_table_a, cg_coi_table_b) = match product_template
            .nlg
            .as_ref()
            .and_then(|n| n.cg_buckets.as_ref())
        {
            Some(cg) => {
                let a = if cg.coi_table_a_name.is_empty() {
                    None
                } else {
                    Some(registry.resolve_with_characteristics(
                        &cg.coi_table_a_name,
                        &product_template.characteristics,
                    )?)
                };
                let b = if cg.coi_table_b_name.is_empty() {
                    None
                } else {
                    Some(registry.resolve_with_characteristics(
                        &cg.coi_table_b_name,
                        &product_template.characteristics,
                    )?)
                };
                (a, b)
            }
            None => (None, None),
        };
        let shadow_coi_tables: Vec<Option<&RateTable>> = match product_template.nlg.as_ref() {
            Some(nlg) if !nlg.shadow_accounts.is_empty() => nlg
                .shadow_accounts
                .iter()
                .map(|sa| {
                    if sa.coi_table_name.is_empty() {
                        Ok(None)
                    } else {
                        registry
                            .resolve_with_characteristics(
                                &sa.coi_table_name,
                                &product_template.characteristics,
                            )
                            .map(Some)
                    }
                })
                .collect::<ActuarialResult<Vec<_>>>()?,
            _ => Vec::new(),
        };

        affinity_groups.push(AffinityGroup {
            product_template,
            current_coi_table,
            guaranteed_coi_table,
            nlg_schedule,
            basic_nlg_mmp_table,
            cg_coi_table_a,
            cg_coi_table_b,
            shadow_coi_tables,
            policy_indices: indices.clone(),
        });
    }

    // ── Distinct characteristics variants across groups ──────────
    // Valuation mortality (and aux mortalities) resolve per variant so
    // categorical mortality tables (e.g., sex/smoker-distinct CSO) select
    // the right class; a non-categorical table yields identical builds.
    let mut variant_index: HashMap<Vec<(String, String)>, usize> = HashMap::new();
    let mut variant_chars: Vec<&HashMap<String, String>> = Vec::new();
    let mut group_variant: Vec<usize> = Vec::with_capacity(affinity_groups.len());
    for group in &affinity_groups {
        let mut key: Vec<(String, String)> = group
            .product_template
            .characteristics
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        key.sort();
        let next_idx = variant_chars.len();
        let idx = *variant_index.entry(key).or_insert(next_idx);
        if idx == next_idx {
            variant_chars.push(&group.product_template.characteristics);
        }
        group_variant.push(idx);
    }

    // ── Resolve inner loop assumptions (if reserves requested) ──
    let mut resolver = AssumptionResolver::new(None);
    let inner_loop_data = if config.inner_loop_frequency.is_some() {
        let ar = assumption_registry.ok_or_else(|| {
            ActuarialError::FlexibleProduct(
                "Inner-loop reserves requested in run_batch but no assumption registry provided"
                    .into(),
            )
        })?;
        let inner_bases: Vec<_> = product_config.inner_loop_bases().collect();
        // Resolve each inner basis through its own assumption bundle
        // (mortality, lapse, expenses, commissions, discount curve), once per
        // characteristics variant: per_variant[v] = (assembled, aux) parallel
        // to `inner_bases`.
        let per_variant: Vec<(Vec<AssembledAssumptions>, Vec<InnerBasisAux>)> = variant_chars
            .iter()
            .map(|characteristics| {
                let assembled: Vec<AssembledAssumptions> = inner_bases
                    .iter()
                    .map(|bc| {
                        let bundle = ar
                            .resolve_bundle(bc.assumption_set_name(), config.issue_date)
                            .ok_or_else(|| {
                                ActuarialError::FlexibleProduct(format!(
                                    "No assumption bundle '{}' for basis '{}', date {}",
                                    bc.assumption_set_name(),
                                    bc.name,
                                    config.issue_date
                                ))
                            })?;
                        resolver.resolve_from_bundle(bundle, characteristics, registry)
                    })
                    .collect::<ActuarialResult<Vec<_>>>()?;

                // Phase 9.7 — Pre-resolve aux mortalities per basis when
                // the recipe declares them (alt-min for AltMinBasis
                // deficiency overlay; prescribed for NetPremiumReserve
                // floor). See `flexible/aux_resolver.rs`.
                let aux: Vec<InnerBasisAux> = inner_bases
                    .iter()
                    .map(|bc| {
                        resolve_basis_aux_from_recipe(
                            bc,
                            &product_config.valuation_bases,
                            config.issue_date,
                            ar,
                            registry,
                            characteristics,
                            config.outer_credited_rate,
                            product_config.product.guaranteed_interest_rate,
                        )
                    })
                    .collect::<ActuarialResult<Vec<_>>>()?;

                Ok((assembled, aux))
            })
            .collect::<ActuarialResult<Vec<_>>>()?;

        // Pre-compute per-basis credited rate and projection basis
        let params: Vec<(f64, ProjectionBasis)> = inner_bases
            .iter()
            .map(|bc| match bc.projection_basis_resolved() {
                InnerLoopBasis::Guaranteed => (
                    product_config.product.guaranteed_interest_rate,
                    ProjectionBasis::Guaranteed,
                ),
                InnerLoopBasis::Current => (config.outer_credited_rate, ProjectionBasis::Current),
            })
            .collect();

        Some((inner_bases, per_variant, params))
    } else {
        None
    };

    // ── Build flat work items: (policy_index, template ref, overrides) ─
    // No product cloning — just references to shared templates plus per-policy scalars.
    struct WorkItem<'a> {
        policy_idx: usize,
        group_idx: usize,
        product_template: &'a UniversalLifeProduct,
        overrides: PolicyOverrides,
    }

    let mut work_items: Vec<WorkItem> = Vec::with_capacity(policies.len());
    for (group_idx, group) in affinity_groups.iter().enumerate() {
        for &idx in &group.policy_indices {
            let policy = &policies[idx];
            let premium = policy
                .annual_premium
                .unwrap_or(policy.inputs.target_premium);

            work_items.push(WorkItem {
                policy_idx: idx,
                group_idx,
                product_template: &group.product_template,
                overrides: PolicyOverrides {
                    face_amount: policy.inputs.face_amount,
                    annual_premium: premium,
                    premium_mode: policy.inputs.premium_mode,
                    minimum_monthly_premium: None,
                },
            });
        }
    }

    // Sort by original index so results come back in order
    work_items.sort_by_key(|w| w.policy_idx);

    // ── Build outer-loop assumptions from the named basis ──────
    // Full bundle resolution (mortality, lapse, expenses, commissions, discount
    // curve) per characteristics variant, indexed like `variant_chars`.
    let outer_assembled: Vec<AssembledAssumptions> = {
        let ar = assumption_registry.ok_or_else(|| {
            ActuarialError::FlexibleProduct(
                "No assumption registry provided for outer loop mortality".into(),
            )
        })?;
        let outer_basis = product_config
            .valuation_bases
            .iter()
            .find(|b| b.name == config.outer_basis_name)
            .ok_or_else(|| {
                ActuarialError::FlexibleProduct(format!(
                    "No '{}' basis in product valuation_bases for outer loop",
                    config.outer_basis_name
                ))
            })?;
        let bundle = ar
            .resolve_bundle(outer_basis.assumption_set_name(), config.issue_date)
            .ok_or_else(|| {
                ActuarialError::FlexibleProduct(format!(
                    "No assumption bundle '{}' for outer-loop basis '{}'",
                    outer_basis.assumption_set_name(),
                    config.outer_basis_name
                ))
            })?;
        variant_chars
            .iter()
            .map(|characteristics| resolver.resolve_from_bundle(bundle, characteristics, registry))
            .collect::<ActuarialResult<Vec<_>>>()?
    };

    let frequency = config.inner_loop_frequency.clone();
    let max_months = config.max_months;
    let outer_rate = config.outer_credited_rate;

    // Hoist per-group `FlexibleAssumptions` and `InnerLoopConfig` once per
    // affinity group rather than rebuilding valuations / cloning recipes and
    // allocating `Arc` reserve closures for every policy.
    let group_outer_assumptions: Vec<FlexibleAssumptions<'_>> = affinity_groups
        .iter()
        .enumerate()
        .map(|(g_idx, group)| {
            let variant = group_variant[g_idx];
            let mut fa = to_flexible_assumptions(
                &outer_assembled[variant],
                Some(group.coi_table_for(ProjectionBasis::Current)),
            )
            .with_projection_basis(ProjectionBasis::Current)
            .with_max_months(max_months);
            fa.credited_rate_monthly =
                actuarial_math::policy_month::conventions::monthly_rate(outer_rate);
            group.attach_nlg_tables(fa)
        })
        .collect();

    let group_inner_configs: Vec<Option<InnerLoopConfig<'_>>> =
        affinity_groups
            .iter()
            .enumerate()
            .map(
                |(g_idx, group)| -> ActuarialResult<Option<InnerLoopConfig<'_>>> {
                    let (Some(freq), Some((bases, per_variant, params))) =
                        (&frequency, &inner_loop_data)
                    else {
                        return Ok(None);
                    };
                    let variant = group_variant[g_idx];
                    let (assembled_list, aux_data) = &per_variant[variant];
                    let valuations: Vec<_> = bases
                .iter()
                .zip(assembled_list.iter())
                .zip(params.iter())
                .zip(aux_data.iter())
                .map(|(((bc, assembled), &(cr, proj_basis)), aux)| {
                    let coi_table = group.coi_table_for(proj_basis);
                    let mut assumptions = to_flexible_assumptions(assembled, Some(coi_table))
                        .with_max_months(max_months)
                        .with_projection_basis(proj_basis);
                    assumptions.credited_rate_monthly =
                        actuarial_math::policy_month::conventions::monthly_rate(cr);
                    let assumptions = group.attach_nlg_tables(assumptions);
                    let mut valuation = bc.to_inner_loop_valuation(assumptions).ok_or_else(|| {
                        ActuarialError::FlexibleProduct(format!(
                            "Valuation basis '{}' could not be converted to an inner-loop \
                             valuation (check valuation_method / reserve_formula / recipe)",
                            bc.name
                        ))
                    })?;
                    // Phase 9.7 — attach aux assumptions when the recipe
                    // needs them. The aux mortalities live in
                    // `inner_loop_data.aux` for the closure's lifetime, so
                    // borrowing them here for FlexibleAssumptions is sound.
                    if let Some((alt_mort, alt_cr, alt_dr)) = aux.alt_min.as_ref() {
                        let alt_min_assumptions = group.attach_nlg_tables(
                            FlexibleAssumptions::new(alt_mort, *alt_cr)
                                .with_coi_table(coi_table)
                                .with_max_months(max_months)
                                .with_projection_basis(proj_basis)
                                .with_discount_rate(*alt_dr),
                        );
                        valuation = valuation.with_alt_min_assumptions(alt_min_assumptions);
                    }
                    if let Some((presc_mort, presc_cr, presc_dr)) = aux.prescribed.as_ref() {
                        let prescribed_assumptions = group.attach_nlg_tables(
                            FlexibleAssumptions::new(presc_mort, *presc_cr)
                                .with_coi_table(coi_table)
                                .with_max_months(max_months)
                                .with_projection_basis(proj_basis)
                                .with_discount_rate(*presc_dr),
                        );
                        valuation = valuation.with_prescribed_assumptions(prescribed_assumptions);
                    }
                    Ok(valuation)
                })
                .collect::<ActuarialResult<Vec<_>>>()?;

                    Ok(Some(InnerLoopConfig {
                        valuations,
                        frequency: freq.clone(),
                        stochastic: None,
                    }))
                },
            )
            .collect::<ActuarialResult<Vec<_>>>()?;

    // Share firing-invariant `AtIssueSolve`s across both firings of one policy
    // and policies in the same affinity group with identical `(face, premium, mode)`.
    type BatchSolveKey = (usize, usize, u64, u64, u32);
    let solve_cache: std::sync::RwLock<
        HashMap<BatchSolveKey, Option<std::sync::Arc<crate::dispatch::AtIssueSolve>>>,
    > = std::sync::RwLock::new(HashMap::new());

    // ── Project (parallel or sequential) ────────────────────────
    let project_one = |item: &WorkItem| -> BatchResult {
        let outer_assumptions = &group_outer_assumptions[item.group_idx];
        let result = if let Some(inner_config) = &group_inner_configs[item.group_idx] {
            let premium_mode = item
                .overrides
                .premium_mode
                .unwrap_or(item.product_template.premium_mode);
            let solves: Option<Vec<Option<std::sync::Arc<crate::dispatch::AtIssueSolve>>>> =
                if premium_mode > 0 && 12 % premium_mode == 0 {
                    let premium_per_payment = item.overrides.annual_premium / premium_mode as f64;
                    let payment_interval = 12 / premium_mode;
                    let face_bits = item.overrides.face_amount.to_bits();
                    let prem_bits = premium_per_payment.to_bits();
                    Some(
                        inner_config
                            .valuations
                            .iter()
                            .enumerate()
                            .map(|(basis_idx, val)| {
                                let key = (
                                    item.group_idx,
                                    basis_idx,
                                    face_bits,
                                    prem_bits,
                                    payment_interval,
                                );
                                if let Ok(guard) = solve_cache.read()
                                    && let Some(hit) = guard.get(&key)
                                {
                                    return hit.clone();
                                }
                                let built = engine
                                    .build_at_issue_solve(
                                        item.product_template,
                                        val,
                                        premium_per_payment,
                                        payment_interval,
                                        item.overrides.face_amount,
                                        None,
                                    )
                                    .map(std::sync::Arc::new);
                                if let Ok(mut guard) = solve_cache.write() {
                                    guard.entry(key).or_insert_with(|| built.clone());
                                }
                                built
                            })
                            .collect(),
                    )
                } else {
                    None
                };

            engine.project_ul_with_reserves_and_overrides_with_solves(
                item.product_template,
                &item.overrides,
                outer_assumptions,
                item.overrides.annual_premium,
                inner_config,
                solves.as_deref(),
            )
        } else {
            engine.project_ul_with_overrides(
                item.product_template,
                &item.overrides,
                outer_assumptions,
                item.overrides.annual_premium,
            )
        };

        BatchResult {
            policy_id: policies[item.policy_idx].policy_id,
            result: result.map_err(|e| e.to_string()),
        }
    };

    let results: Vec<BatchResult> = if work_items.len() >= config.parallel_threshold {
        work_items.par_iter().map(project_one).collect()
    } else {
        work_items.iter().map(project_one).collect()
    };

    let succeeded = results.iter().filter(|r| r.result.is_ok()).count();
    let failed = results.len() - succeeded;

    let summary = BatchSummary {
        total: results.len(),
        succeeded,
        failed,
        groups: num_groups,
        elapsed: start.elapsed(),
    };

    Ok((results, summary))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_affinity_key_grouping() {
        let inputs_a = PolicyInputs {
            issue_age: 35,
            face_amount: 500_000.0,
            target_premium: 5_000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::from([
                ("Gender".into(), "M".into()),
                ("Risk_Class".into(), "NS".into()),
            ]),
        };
        let inputs_b = PolicyInputs {
            issue_age: 35,
            face_amount: 250_000.0, // different face amount
            target_premium: 3_000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::from([
                ("Risk_Class".into(), "NS".into()), // same chars, different order
                ("Gender".into(), "M".into()),
            ]),
        };
        let inputs_c = PolicyInputs {
            issue_age: 45, // different age
            face_amount: 500_000.0,
            target_premium: 5_000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::from([
                ("Gender".into(), "M".into()),
                ("Risk_Class".into(), "NS".into()),
            ]),
        };

        let key_a = AffinityKey::from_inputs(&inputs_a);
        let key_b = AffinityKey::from_inputs(&inputs_b);
        let key_c = AffinityKey::from_inputs(&inputs_c);

        // Same age + same characteristics → same group (regardless of face/premium)
        assert_eq!(key_a, key_b);
        // Different age → different group
        assert_ne!(key_a, key_c);
    }

    #[test]
    fn test_batch_empty() {
        let engine = FlexibleProductEngine::new();
        let config = BatchConfig::default();
        let mut product_toml = ProductConfigFile::from_file(
            crate::test_fixtures::products_dir().join("ul_standard.toml"),
        )
        .unwrap();
        let method_lib = crate::test_fixtures::method_library();
        product_toml.hydrate_with_library(&method_lib).unwrap();
        let registry = crate::test_fixtures::rate_table_registry();

        let (results, summary) = run_batch(&[], &config, &engine, &product_toml, &registry, None)
            .expect("Empty batch should succeed");
        assert_eq!(results.len(), 0);
        assert_eq!(summary.total, 0);
        assert_eq!(summary.groups, 0);
    }

    #[test]
    fn test_batch_small_group() {
        let engine = FlexibleProductEngine::new();
        let mut product_toml = ProductConfigFile::from_file(
            crate::test_fixtures::products_dir().join("ul_standard.toml"),
        )
        .unwrap();
        let method_lib = crate::test_fixtures::method_library();
        product_toml.hydrate_with_library(&method_lib).unwrap();
        let registry = crate::test_fixtures::rate_table_registry();
        let ar = crate::test_fixtures::assumption_registry();

        // 3 policies: 2 share an affinity group, 1 is different
        let policies = vec![
            BatchPolicy {
                policy_id: 1,
                inputs: PolicyInputs {
                    issue_age: 35,
                    face_amount: 500_000.0,
                    target_premium: 5_000.0,
                    db_option: None,
                    premium_mode: Some(1),
                    characteristics: HashMap::from([
                        ("Gender".into(), "M".into()),
                        ("Risk_Class".into(), "NS".into()),
                    ]),
                },
                annual_premium: Some(5_000.0),
            },
            BatchPolicy {
                policy_id: 2,
                inputs: PolicyInputs {
                    issue_age: 35,
                    face_amount: 250_000.0,
                    target_premium: 3_000.0,
                    db_option: None,
                    premium_mode: Some(1),
                    characteristics: HashMap::from([
                        ("Gender".into(), "M".into()),
                        ("Risk_Class".into(), "NS".into()),
                    ]),
                },
                annual_premium: Some(3_000.0),
            },
            BatchPolicy {
                policy_id: 3,
                inputs: PolicyInputs {
                    issue_age: 50,
                    face_amount: 1_000_000.0,
                    target_premium: 15_000.0,
                    db_option: None,
                    premium_mode: Some(1),
                    characteristics: HashMap::from([
                        ("Gender".into(), "M".into()),
                        ("Risk_Class".into(), "NS".into()),
                    ]),
                },
                annual_premium: Some(15_000.0),
            },
        ];

        let config = BatchConfig {
            outer_credited_rate: 0.045,
            max_months: 50 * 12,
            inner_loop_frequency: Some(InnerLoopFrequency::Annual),
            issue_date: NaiveDate::from_ymd_opt(2025, 3, 1).unwrap(),
            parallel_threshold: 100, // below threshold → sequential
            outer_basis_name: "best_estimate".to_string(),
        };

        let (results, summary) = run_batch(
            &policies,
            &config,
            &engine,
            &product_toml,
            &registry,
            Some(&ar),
        )
        .expect("Batch should succeed");

        assert_eq!(summary.total, 3);
        assert_eq!(summary.succeeded, 3);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.groups, 2); // age 35 group + age 50 group

        // Verify results are in order
        assert_eq!(results[0].policy_id, 1);
        assert_eq!(results[1].policy_id, 2);
        assert_eq!(results[2].policy_id, 3);

        // All should have reserves at year 1
        for r in &results {
            let proj = r.result.as_ref().unwrap();
            assert!(proj.num_months() > 12, "Policy {} too short", r.policy_id);
            let m12 = &proj.periods[11];
            assert!(
                m12.reserves.contains_key("statutory"),
                "Policy {} missing statutory reserve",
                r.policy_id
            );
        }

        // P001 and P002 share the same group but different face amounts
        // → different reserve magnitudes
        let r1 = results[0].result.as_ref().unwrap();
        let r2 = results[1].result.as_ref().unwrap();
        let stat1 = r1.periods[11].reserves["statutory"];
        let stat2 = r2.periods[11].reserves["statutory"];
        assert!(
            stat1 != stat2,
            "Same-group policies with different face amounts should have different reserves"
        );

        println!(
            "  Batch: {} policies, {} groups, {:.3?}",
            summary.total, summary.groups, summary.elapsed
        );
        for r in &results {
            let proj = r.result.as_ref().unwrap();
            let stat = proj.periods[11].reserves.get("statutory").unwrap_or(&0.0);
            println!(
                "    {}: {} months, statutory_y1={:.2}",
                r.policy_id,
                proj.num_months(),
                stat
            );
        }
    }

    /// **Phase 9.6 (production migration)** — Confirms `ul_standard.toml`'s
    /// statutory basis is dispatched through the recipe framework after
    /// the Phase 9.6 migration to `ul_crvm_no_deficiency`. The test loads
    /// the workspace product TOML, hydrates the recipe via the library,
    /// inspects the hydrated basis to verify the recipe is non-identity
    /// (so the engine routes through `compute_reserve_breakdown` per
    /// Phase 9.5's identity-bypass rule), runs a single-policy batch,
    /// and asserts the per-month statutory reserve emerges with the
    /// shape only the recipe path produces (positive at year-1, then
    /// rising with policy duration as the alpha-beta scheme accumulates).
    #[test]
    fn ul_standard_statutory_basis_dispatches_through_recipe_framework() {
        let mut product_toml = ProductConfigFile::from_file(
            crate::test_fixtures::products_dir().join("ul_standard.toml"),
        )
        .unwrap();
        let method_lib = crate::test_fixtures::method_library();
        product_toml.hydrate_with_library(&method_lib).unwrap();

        // The statutory basis must be hydrated to a NON-identity recipe
        // so the engine routes through compute_reserve_breakdown (Phase
        // 9.5's identity-bypass would short-circuit a Phase 0 recipe).
        let stat_basis = product_toml
            .valuation_bases
            .iter()
            .find(|b| b.name == "statutory")
            .expect("statutory basis must exist");
        assert_eq!(
            stat_basis.method.as_deref(),
            Some("ul_crvm_model_reg"),
            "ul_standard.toml's statutory basis must reference \
             ul_crvm_model_reg (the literal Model Reg 585 construct \
             adopted by the ul-model-reg-gmf DEC-301 flip: GMP-funded \
             track, GMF(v) at the valuation month, GMP deficiency gate, \
             TabularCost floor). The alt-min binding resolves through \
             [alt_min_1980_cso] exactly as before."
        );
        let stat_recipe = stat_basis
            .recipe
            .as_ref()
            .expect("hydration must have populated the recipe");
        assert!(
            !stat_recipe.is_identity_inner(),
            "ul_crvm_no_deficiency recipe must NOT be a Phase 0 identity \
             — otherwise the engine takes the legacy fast path and the \
             recipe-driven dispatch never runs"
        );
        // The other bases continue using legacy / identity recipes
        // (engine takes the fast path for them — preserves bit-identity
        // with pre-Phase-9.6 reserves).
        for basis_name in &["best_estimate", "guaranteed_gpv"] {
            let basis = product_toml
                .valuation_bases
                .iter()
                .find(|b| &b.name == basis_name)
                .expect("basis must exist");
            let recipe = basis
                .recipe
                .as_ref()
                .expect("hydration must have populated the recipe");
            assert!(
                recipe.is_identity_inner(),
                "{} basis should still be Phase 0 identity (legacy fast path)",
                basis_name
            );
        }

        // Run a single policy through the batch and confirm the
        // statutory reserve emerges. The recipe-driven path produces
        // a positive year-1 reserve (Alpha + E from the UL-CRVM solve).
        let engine = FlexibleProductEngine::new();
        let registry = crate::test_fixtures::rate_table_registry();
        let ar = crate::test_fixtures::assumption_registry();

        let policies = vec![BatchPolicy {
            policy_id: 1,
            inputs: PolicyInputs {
                issue_age: 35,
                face_amount: 500_000.0,
                target_premium: 5_000.0,
                db_option: None,
                premium_mode: Some(1),
                characteristics: HashMap::from([
                    ("Gender".into(), "M".into()),
                    ("Risk_Class".into(), "NS".into()),
                ]),
            },
            annual_premium: Some(5_000.0),
        }];

        let config = BatchConfig {
            outer_credited_rate: 0.045,
            max_months: 30 * 12,
            inner_loop_frequency: Some(InnerLoopFrequency::Annual),
            issue_date: NaiveDate::from_ymd_opt(2025, 3, 1).unwrap(),
            parallel_threshold: 100,
            outer_basis_name: "best_estimate".to_string(),
        };

        let (results, summary) = run_batch(
            &policies,
            &config,
            &engine,
            &product_toml,
            &registry,
            Some(&ar),
        )
        .expect("Recipe-driven UL-CRVM batch should succeed");
        assert_eq!(summary.succeeded, 1);
        assert_eq!(summary.failed, 0);

        let proj = results[0].result.as_ref().unwrap();
        assert!(proj.num_months() > 12, "Projection too short");

        // Year-1 statutory reserve should be present and positive.
        let stat_y1 = proj.periods[11].reserves["statutory"];
        assert!(
            stat_y1 > 0.0,
            "Recipe-driven UL-CRVM should produce a positive year-1 \
             statutory reserve; got {}",
            stat_y1
        );

        // Best-estimate (legacy) reserve also emerges. Its absolute
        // value differs from statutory because it's a different basis,
        // not because of the recipe migration.
        assert!(
            proj.periods[11].reserves.contains_key("best_estimate"),
            "best_estimate (legacy fast path) should still emerge"
        );

        println!(
            "ul_standard.toml dispatched through recipe framework — \
             year-1 statutory = {:.2}, best_estimate = {:.2}",
            stat_y1, proj.periods[11].reserves["best_estimate"]
        );
    }

    /// Phase 9.7 product-migration helper — runs the same end-to-end
    /// dispatch shape as `ul_standard_statutory_basis_dispatches_through_recipe_framework`
    /// but parameterized over the product TOML, expected recipe name,
    /// and characteristics. Returns the year-1 statutory reserve so
    /// per-product tests can assert recipe-driven reserves are positive
    /// and roughly in the expected range.
    fn run_migrated_product_test(
        product_file: &str,
        expected_method: &str,
        issue_age: u32,
        face_amount: f64,
        target_premium: f64,
        characteristics: HashMap<String, String>,
    ) -> f64 {
        let product_path = crate::test_fixtures::products_dir().join(product_file);
        let mut product_toml = ProductConfigFile::from_file(&product_path).unwrap();
        let method_lib = crate::test_fixtures::method_library();
        product_toml.hydrate_with_library(&method_lib).unwrap();

        let stat_basis = product_toml
            .valuation_bases
            .iter()
            .find(|b| b.name == "statutory")
            .expect("statutory basis must exist");
        assert_eq!(
            stat_basis.method.as_deref(),
            Some(expected_method),
            "{}: statutory basis must reference {} after Phase 9.7 migration",
            product_file,
            expected_method
        );
        let stat_recipe = stat_basis
            .recipe
            .as_ref()
            .expect("hydration must populate recipe");
        assert!(
            !stat_recipe.is_identity_inner(),
            "{}: {} recipe must NOT be Phase 0 identity",
            product_file,
            expected_method
        );

        let engine = FlexibleProductEngine::new();
        let registry = crate::test_fixtures::rate_table_registry();
        let ar = crate::test_fixtures::assumption_registry();

        let policies = vec![BatchPolicy {
            policy_id: 1,
            inputs: PolicyInputs {
                issue_age,
                face_amount,
                target_premium,
                db_option: None,
                premium_mode: Some(1),
                characteristics,
            },
            annual_premium: Some(target_premium),
        }];

        let config = BatchConfig {
            outer_credited_rate: 0.045,
            max_months: 30 * 12,
            inner_loop_frequency: Some(InnerLoopFrequency::Annual),
            issue_date: NaiveDate::from_ymd_opt(2025, 3, 1).unwrap(),
            parallel_threshold: 100,
            outer_basis_name: "best_estimate".to_string(),
        };

        let (results, summary) = run_batch(
            &policies,
            &config,
            &engine,
            &product_toml,
            &registry,
            Some(&ar),
        )
        .expect("Migrated product batch should succeed");
        assert_eq!(summary.succeeded, 1);
        let proj = results[0].result.as_ref().unwrap();
        assert!(proj.num_months() > 12);
        proj.periods[11].reserves["statutory"]
    }

    #[test]
    fn ul_banded_statutory_basis_dispatches_through_recipe_framework() {
        let chars = HashMap::from([
            ("Gender".into(), "M".into()),
            ("Risk_Class".into(), "NS".into()),
        ]);
        let stat_y1 = run_migrated_product_test(
            "ul_banded.toml",
            "ul_crvm_model_reg",
            35,
            500_000.0,
            5_000.0,
            chars,
        );
        assert!(
            stat_y1 > 0.0,
            "ul_banded recipe-driven statutory should be positive; got {}",
            stat_y1
        );
        println!("ul_banded year-1 statutory = {:.2}", stat_y1);
    }

    #[test]
    fn iul_accumulation_statutory_basis_dispatches_through_recipe_framework() {
        let chars = HashMap::from([
            ("Gender".into(), "M".into()),
            ("Risk_Class".into(), "NS".into()),
        ]);
        let stat_y1 = run_migrated_product_test(
            "iul_accumulation.toml",
            "ul_crvm_model_reg",
            45,
            1_000_000.0,
            20_000.0,
            chars,
        );
        assert!(
            stat_y1 > 0.0,
            "iul_accumulation recipe-driven statutory should be positive; got {}",
            stat_y1
        );
        println!("iul_accumulation year-1 statutory = {:.2}", stat_y1);
    }

    #[test]
    fn sul_survivorship_statutory_basis_dispatches_through_recipe_framework() {
        // SUL uses single-life characteristics — joint-life math lives
        // in the assumption file's mortality_adjustments (the 0.55× /
        // 0.65× joint factors), not in separate per-life rate-table
        // selections.
        let chars = HashMap::from([
            ("Gender".into(), "M".into()),
            ("Risk_Class".into(), "NS".into()),
        ]);
        let stat_y1 = run_migrated_product_test(
            "sul_survivorship.toml",
            "ul_crvm_model_reg",
            55,
            2_000_000.0,
            10_000.0,
            chars,
        );
        // SUL joint-life reserves can be quite small (joint mortality is
        // ~55% of single-life). Confirm the dispatch path produced a
        // finite reserve — sign isn't load-bearing for SUL at year 1.
        assert!(
            stat_y1.is_finite(),
            "sul_survivorship recipe-driven statutory must be finite; got {}",
            stat_y1
        );
        println!("sul_survivorship year-1 statutory = {:.2}", stat_y1);
    }

    #[test]
    fn gul_lifetime_statutory_basis_dispatches_through_recipe_framework() {
        let chars = HashMap::from([
            ("Gender".into(), "M".into()),
            ("Risk_Class".into(), "NS".into()),
        ]);
        let stat_y1 = run_migrated_product_test(
            "gul_lifetime.toml",
            "ag38_section_8d_model_reg",
            55,
            500_000.0,
            8_000.0,
            chars,
        );
        // AG38 §8D includes a shadow-fund floor in addition to the
        // standard UL-CRVM stack. Verify the dispatch produces a finite
        // reserve (sign and magnitude depend on which floor binds).
        assert!(
            stat_y1.is_finite(),
            "gul_lifetime AG38 §8D recipe-driven statutory must be finite; got {}",
            stat_y1
        );
        println!("gul_lifetime year-1 statutory = {:.2}", stat_y1);
    }

    #[test]
    fn run_batch_splits_db_option_and_validates_every_policy_constraints() {
        let engine = FlexibleProductEngine::new();
        let mut product_toml = ProductConfigFile::from_file(
            crate::test_fixtures::products_dir().join("ul_standard.toml"),
        )
        .unwrap();
        let method_lib = crate::test_fixtures::method_library();
        product_toml.hydrate_with_library(&method_lib).unwrap();
        let registry = crate::test_fixtures::rate_table_registry();
        let ar = crate::test_fixtures::assumption_registry();

        let chars = HashMap::from([
            ("Gender".into(), "M".into()),
            ("Risk_Class".into(), "NS".into()),
        ]);
        let p_a = PolicyInputs {
            issue_age: 35,
            face_amount: 500_000.0,
            target_premium: 5_000.0,
            db_option: Some(DeathBenefitOption::LevelA),
            premium_mode: Some(1),
            characteristics: chars.clone(),
        };
        let p_b = PolicyInputs {
            db_option: Some(DeathBenefitOption::IncreasingB),
            ..p_a.clone()
        };

        let config = BatchConfig {
            outer_credited_rate: 0.045,
            max_months: 24,
            inner_loop_frequency: None,
            issue_date: NaiveDate::from_ymd_opt(2025, 3, 1).unwrap(),
            parallel_threshold: 100,
            outer_basis_name: "best_estimate".to_string(),
        };
        let policies = vec![
            BatchPolicy {
                policy_id: 1,
                inputs: p_a.clone(),
                annual_premium: Some(5_000.0),
            },
            BatchPolicy {
                policy_id: 2,
                inputs: p_b.clone(),
                annual_premium: Some(5_000.0),
            },
        ];
        let (results, summary) = run_batch(
            &policies,
            &config,
            &engine,
            &product_toml,
            &registry,
            Some(&ar),
        )
        .unwrap();
        assert_eq!(
            summary.groups, 2,
            "LevelA and IncreasingB must not share an affinity group"
        );
        let proj_a = results[0].result.as_ref().unwrap();
        let proj_b = results[1].result.as_ref().unwrap();
        assert!(
            proj_b.periods[0].death_benefit > proj_a.periods[0].death_benefit,
            "IncreasingB death benefit ({}) must exceed LevelA ({})",
            proj_b.periods[0].death_benefit,
            proj_a.periods[0].death_benefit
        );

        // Standalone projection of IncreasingB with full bundle assembly
        // (mortality, lapse, expenses, commissions, discount curve) must match
        // batch results[1] bit-for-bit.
        let standalone_b = product_toml.build_with_registry(p_b, &registry).unwrap();
        let outer_basis = product_toml
            .valuation_bases
            .iter()
            .find(|b| b.name == config.outer_basis_name)
            .unwrap();
        let base_bundle = ar
            .resolve_bundle(outer_basis.assumption_set_name(), config.issue_date)
            .unwrap();
        let mut standalone_resolver = AssumptionResolver::new(None);
        let assembled_b = standalone_resolver
            .resolve_from_bundle(base_bundle, &chars, &registry)
            .unwrap();
        let coi_name = standalone_b
            .resolved_table("coi", ProjectionBasis::Current)
            .unwrap();
        let coi_b = registry
            .resolve_with_characteristics(coi_name, &chars)
            .unwrap();
        let mut sa = to_flexible_assumptions(&assembled_b, Some(coi_b))
            .with_projection_basis(ProjectionBasis::Current)
            .with_max_months(config.max_months);
        sa.credited_rate_monthly =
            actuarial_math::policy_month::conventions::monthly_rate(config.outer_credited_rate);
        let standalone_proj = engine
            .project_ul_with_overrides(
                &standalone_b,
                &PolicyOverrides {
                    face_amount: 500_000.0,
                    annual_premium: 5_000.0,
                    premium_mode: Some(1),
                    minimum_monthly_premium: None,
                },
                &sa,
                5_000.0,
            )
            .unwrap();
        for (b, s) in proj_b.periods.iter().zip(&standalone_proj.periods) {
            assert_eq!(b.death_benefit.to_bits(), s.death_benefit.to_bits());
            assert_eq!(b.eom_account_value.to_bits(), s.eom_account_value.to_bits());
        }

        // Second policy in same affinity group with invalid face_amount must fail constraints.validate!
        let bad_policies = vec![
            BatchPolicy {
                policy_id: 1,
                inputs: p_a.clone(),
                annual_premium: Some(5_000.0),
            },
            BatchPolicy {
                policy_id: 2,
                inputs: PolicyInputs {
                    face_amount: 1.0, // violates min face_amount constraint
                    ..p_a
                },
                annual_premium: Some(5_000.0),
            },
        ];
        assert!(
            run_batch(
                &bad_policies,
                &config,
                &engine,
                &product_toml,
                &registry,
                Some(&ar)
            )
            .is_err(),
            "second policy violating constraints must be rejected"
        );
    }

    /// Issue #480 Item 3: `run_batch` must wire full bundle assumptions (lapse,
    /// expenses, commissions, discount curve), bind Guaranteed COI (not Current COI)
    /// to `InnerLoopBasis::Guaranteed` valuations, and fail loudly when an inner
    /// valuation basis cannot be converted (instead of silently dropping via `.filter_map`).
    #[test]
    fn run_batch_wires_guaranteed_coi_lapse_expenses_and_rejects_invalid_basis() {
        let engine = FlexibleProductEngine::new();
        let mut product_toml = ProductConfigFile::from_file(
            crate::test_fixtures::products_dir().join("ul_standard.toml"),
        )
        .unwrap();
        let method_lib = crate::test_fixtures::method_library();
        product_toml.hydrate_with_library(&method_lib).unwrap();
        let registry = crate::test_fixtures::rate_table_registry();
        let ar = crate::test_fixtures::assumption_registry();

        let policy = BatchPolicy {
            policy_id: 1,
            inputs: PolicyInputs {
                issue_age: 35,
                face_amount: 500_000.0,
                target_premium: 5_000.0,
                db_option: Some(DeathBenefitOption::LevelA),
                premium_mode: Some(1),
                characteristics: HashMap::from([
                    ("Gender".into(), "M".into()),
                    ("Risk_Class".into(), "NS".into()),
                ]),
            },
            annual_premium: Some(5_000.0),
        };
        let config = BatchConfig {
            outer_credited_rate: 0.045,
            max_months: 24,
            inner_loop_frequency: Some(InnerLoopFrequency::Annual),
            ..Default::default()
        };

        // 1. Outer assumptions wire bundle lapse & expenses (non-zero lapse rate and expenses).
        let (results, summary) = run_batch(
            std::slice::from_ref(&policy),
            &config,
            &engine,
            &product_toml,
            &registry,
            Some(&ar),
        )
        .expect("run_batch must succeed with full bundle assumptions");
        assert_eq!(summary.succeeded, 1);
        let proj = results[0].result.as_ref().unwrap();
        assert!(
            proj.periods.iter().any(|p| p.lapse_rate > 0.0),
            "outer batch projection must wire bundle lapse table"
        );
        assert!(
            proj.periods
                .iter()
                .any(|p| p.maintenance_expense > 0.0 || p.acquisition_expense > 0.0),
            "outer batch projection must wire bundle expenses"
        );

        // 2. Switching the product's Guaranteed COI mapping to a distinct table
        //    (`coi_ulsg_guar`, which lowers guaranteed COI & GMP and opens the
        //    Model Reg deficiency gate) on a modestly-funded policy where CRVM
        //    exceeds the CSV floor must move Guaranteed inner-loop statutory
        //    reserves (proving Current COI is NOT substituted into Guaranteed
        //    inner loops).
        let low_fund_policy = BatchPolicy {
            annual_premium: Some(1_500.0),
            ..policy.clone()
        };
        let (base_low_res, _) = run_batch(
            std::slice::from_ref(&low_fund_policy),
            &config,
            &engine,
            &product_toml,
            &registry,
            Some(&ar),
        )
        .unwrap();
        let base_stat_reserve = base_low_res[0].result.as_ref().unwrap().periods[11]
            .reserves
            .get("statutory")
            .copied()
            .expect("statutory reserve must be computed at month 12");

        let mut alt_guar_product = product_toml.clone();
        // Change existing "coi" mapping to Current-only and add a distinct Guaranteed COI table.
        for m in alt_guar_product
            .rate_table_mappings
            .iter_mut()
            .filter(|m| m.role == "coi")
        {
            m.basis = crate::product_config::TableBasis::Current;
        }
        alt_guar_product
            .rate_table_mappings
            .push(crate::product_config::RateTableMapping {
                role: "coi".to_string(),
                table: "coi_ulsg_guar".to_string(),
                basis: crate::product_config::TableBasis::Guaranteed,
                match_on: HashMap::new(),
            });

        let (alt_results, _) = run_batch(
            std::slice::from_ref(&low_fund_policy),
            &config,
            &engine,
            &alt_guar_product,
            &registry,
            Some(&ar),
        )
        .expect("run_batch with distinct guaranteed COI must succeed");
        let alt_proj = alt_results[0].result.as_ref().unwrap();
        let alt_stat_reserve = alt_proj.periods[11]
            .reserves
            .get("statutory")
            .copied()
            .expect("statutory reserve must be computed at month 12");
        assert!(
            (alt_stat_reserve - base_stat_reserve).abs() > 1e-3,
            "Guaranteed inner loop must use Guaranteed COI table rather than Current COI: \
             base={base_stat_reserve}, alt={alt_stat_reserve}"
        );

        // 3. Invalid inner-loop basis (unhydrated, no recipe) must return Err
        //    instead of silently dropping the basis via `.filter_map`.
        let mut broken_product = product_toml;
        if let Some(stat) = broken_product
            .valuation_bases
            .iter_mut()
            .find(|b| b.name == "statutory")
        {
            stat.recipe = None;
        }
        let err = run_batch(
            std::slice::from_ref(&policy),
            &config,
            &engine,
            &broken_product,
            &registry,
            Some(&ar),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("statutory"),
            "invalid inner-loop basis must error loudly naming the basis; got: {err}"
        );
    }

    fn load_batch_fixtures() -> (
        FlexibleProductEngine,
        crate::valuation_method::ValuationMethodLibrary,
        RateTableRegistry,
        ValuationAssumptionRegistry,
    ) {
        (
            FlexibleProductEngine::new(),
            crate::test_fixtures::method_library(),
            crate::test_fixtures::rate_table_registry(),
            crate::test_fixtures::assumption_registry(),
        )
    }

    fn fp(results: &[BatchResult]) -> String {
        let mut ord: Vec<&BatchResult> = results.iter().collect();
        ord.sort_by_key(|r| r.policy_id);
        let mut h = actuarial_math::common::manifest::Sha256Hasher::new();
        for br in ord {
            let proj = br.result.as_ref().unwrap();
            assert_eq!(proj.periods.len(), 120);
            h.update(&br.policy_id.to_le_bytes());
            for (i, p) in proj.periods.iter().enumerate() {
                assert_eq!(p.month as usize, i + 1);
                let b = serde_json::to_vec(&serde_json::to_value(p).unwrap()).unwrap();
                h.update(&(b.len() as u64).to_le_bytes());
                h.update(&b);
                for m in [&p.expenses_by_category, &p.commissions_by_category] {
                    h.update(&(m.len() as u64).to_le_bytes());
                    for (k, v) in m {
                        h.update(&(k.len() as u64).to_le_bytes());
                        h.update(k.as_bytes());
                        h.update(&v.to_bits().to_le_bytes());
                    }
                }
            }
        }
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn test_batch_fingerprints_and_cycle_parity() {
        // Re-pinned to clean-room synthetic Makeham fixtures (see training-data/decisions/plan1-flexible-engine-synthetic-pins.json).
        const FLAT_PIN: &str = "6945c01bb466321e464038620d1685260306237adb8157a37ec6561a3226370a";
        const BANDED_PIN: &str = "47988ef8fed79c149f25f047bbbafed635f8700ae8896a97b1ca371b7d90a73e";
        let (engine, lib, reg, ar) = load_batch_fixtures();
        let d = NaiveDate::from_ymd_opt(2025, 3, 1).unwrap();
        let (la, ib) = (
            Some(DeathBenefitOption::LevelA),
            Some(DeathBenefitOption::IncreasingB),
        );
        #[rustfmt::skip]
        #[expect(clippy::type_complexity)]
        let specs: [(u64, u32, f64, f64, &str, &str, u32, Option<DeathBenefitOption>, Option<f64>); 12] = [
            (101, 30, 250_000.0, 2_500.0, "M", "NS", 1, None, Some(2_800.0)),
            (205, 45, 750_000.0, 9_000.0, "F", "NS", 12, ib, Some(10_500.0)),
            (309, 55, 1_500_000.0, 24_000.0, "M", "SM", 1, la, Some(20_000.0)),
            (412, 38, 500_000.0, 5_000.0, "F", "SM", 1, None, None),
            (518, 62, 100_000.0, 3_600.0, "M", "NS", 12, ib, Some(4_200.0)),
            (624, 28, 2_000_000.0, 18_000.0, "F", "NS", 1, la, Some(19_500.0)),
            (730, 50, 400_000.0, 6_000.0, "M", "NS", 12, None, Some(5_000.0)),
            (841, 41, 1_000_000.0, 12_000.0, "F", "NS", 1, la, Some(12_000.0)),
            (952, 35, 600_000.0, 7_200.0, "M", "SM", 12, None, Some(8_400.0)),
            (1063, 58, 300_000.0, 5_400.0, "F", "SM", 1, ib, Some(6_000.0)),
            (1174, 33, 850_000.0, 8_500.0, "M", "NS", 1, None, Some(9_000.0)),
            (1285, 47, 1_250_000.0, 15_000.0, "F", "NS", 12, la, Some(16_000.0)),
        ];
        let pols: Vec<BatchPolicy> = specs
            .into_iter()
            .map(|s| BatchPolicy {
                policy_id: s.0,
                inputs: PolicyInputs {
                    issue_age: s.1,
                    face_amount: s.2,
                    target_premium: s.3,
                    db_option: s.7,
                    premium_mode: Some(s.6),
                    characteristics: HashMap::from([
                        ("Gender".into(), s.4.into()),
                        ("Risk_Class".into(), s.5.into()),
                    ]),
                },
                annual_premium: s.8,
            })
            .collect();
        let seq_cfg = BatchConfig {
            outer_credited_rate: 0.045,
            max_months: 120,
            issue_date: d,
            parallel_threshold: usize::MAX,
            ..Default::default()
        };
        let par_cfg = BatchConfig {
            parallel_threshold: 1,
            ..seq_cfg.clone()
        };
        let parity_pol = pols[1].clone();
        let ov = PolicyOverrides {
            face_amount: 750_000.0,
            annual_premium: 10_500.0,
            premium_mode: Some(12),
            minimum_monthly_premium: None,
        };
        let products_dir = crate::test_fixtures::products_dir();
        for (label, file, pin) in [
            ("flat", "ul_standard.toml", FLAT_PIN),
            ("banded", "ul_banded.toml", BANDED_PIN),
        ] {
            let mut prod = ProductConfigFile::from_file(products_dir.join(file)).unwrap();
            prod.hydrate_with_library(&lib).unwrap();
            let (seq, s1) = run_batch(&pols, &seq_cfg, &engine, &prod, &reg, Some(&ar)).unwrap();
            let (par, s2) = run_batch(&pols, &par_cfg, &engine, &prod, &reg, Some(&ar)).unwrap();
            assert_eq!(
                (s1.succeeded, s1.failed, s2.succeeded, s2.failed),
                (12, 0, 12, 0)
            );
            assert_eq!(
                (fp(&seq).as_str(), fp(&par).as_str()),
                (pin, pin),
                "{label} pin"
            );
            let p0 = &seq[1].result.as_ref().unwrap().periods[0];
            assert!(!p0.expenses_by_category.is_empty() && !p0.commissions_by_category.is_empty());
            let jv = serde_json::to_value(p0).unwrap();
            for (field, map) in [
                ("expenses_by_category", &p0.expenses_by_category),
                ("commissions_by_category", &p0.commissions_by_category),
            ] {
                let plain: std::collections::BTreeMap<String, f64> = map
                    .iter()
                    .map(|(k, &v)| (k.as_ref().to_owned(), v))
                    .collect();
                assert_eq!(
                    serde_json::to_string(&jv[field]).unwrap(),
                    serde_json::to_string(&plain).unwrap()
                );
            }

            let built = prod
                .build_with_registry(parity_pol.inputs.clone(), &reg)
                .unwrap();
            let b = prod
                .valuation_bases
                .iter()
                .find(|b| b.name == "best_estimate")
                .unwrap();
            let asm = AssumptionResolver::new(None)
                .resolve_from_bundle(
                    ar.resolve_bundle(b.assumption_set_name(), d).unwrap(),
                    &parity_pol.inputs.characteristics,
                    &reg,
                )
                .unwrap();
            let coi = reg
                .resolve_with_characteristics(
                    built
                        .resolved_table("coi", ProjectionBasis::Current)
                        .unwrap(),
                    &parity_pol.inputs.characteristics,
                )
                .unwrap();
            let mut fa = to_flexible_assumptions(&asm, Some(coi))
                .with_projection_basis(ProjectionBasis::Current)
                .with_max_months(120);
            fa.credited_rate_monthly =
                actuarial_math::policy_month::conventions::monthly_rate(0.045);
            let mut s_on = crate::state::PolicyState::from_ul_product_with_face(
                &built,
                ov.annual_premium,
                ov.face_amount,
            );
            let mut s_off = s_on.clone();
            let mut saw_frac = false;
            for (i, bp) in seq[1]
                .result
                .as_ref()
                .unwrap()
                .periods
                .iter()
                .take(24)
                .enumerate()
            {
                fa.alm_month = i as u32;
                let cp = engine
                    .run_cycle_with_overrides_with_categories(
                        &mut s_on,
                        &built,
                        &ov,
                        &fa,
                        ov.annual_premium / 12.0,
                        true,
                    )
                    .unwrap();
                let off = engine
                    .run_cycle_with_overrides_with_categories(
                        &mut s_off,
                        &built,
                        &ov,
                        &fa,
                        ov.annual_premium / 12.0,
                        false,
                    )
                    .unwrap();
                saw_frac |= bp.eom_inforce > 0.0 && bp.eom_inforce < 1.0;
                assert_eq!(
                    (
                        cp.acquisition_expense.to_bits(),
                        cp.maintenance_expense.to_bits(),
                        cp.eom_account_value.to_bits(),
                        cp.eom_inforce.to_bits()
                    ),
                    (
                        bp.acquisition_expense.to_bits(),
                        bp.maintenance_expense.to_bits(),
                        bp.eom_account_value.to_bits(),
                        bp.eom_inforce.to_bits()
                    )
                );
                assert_eq!(
                    (&cp.expenses_by_category, &cp.commissions_by_category),
                    (&bp.expenses_by_category, &bp.commissions_by_category)
                );
                assert_eq!(
                    (
                        off.acquisition_expense.to_bits(),
                        off.maintenance_expense.to_bits()
                    ),
                    (
                        cp.acquisition_expense.to_bits(),
                        cp.maintenance_expense.to_bits()
                    )
                );
                assert!(
                    off.expenses_by_category.is_empty() && off.commissions_by_category.is_empty()
                );
            }
            assert!(saw_frac);
            if label == "flat" {
                fa.alm_month = 0; // policy_month 13 != calendar_month 1
                let mut w1 = crate::state::PolicyState::with_details(50_000.0, ov.face_amount, 45);
                w1.policy_month = 13;
                w1.attained_age_months = 46 * 12;
                w1.inforce = 0.85;
                w1.withdrawal_state = Some(crate::loans::WithdrawalState {
                    free_remaining_this_year: 2_500.0,
                    cumulative_withdrawals: 2_500.0,
                    cumulative_face_reduction: 0.0,
                });
                let mut w2 = w1.clone();
                let pw = engine
                    .run_cycle_with_overrides_with_categories(
                        &mut w1, &built, &ov, &fa, 400.0, true,
                    )
                    .unwrap();
                let po = engine
                    .run_cycle_with_overrides_with_categories(
                        &mut w2, &built, &ov, &fa, 400.0, false,
                    )
                    .unwrap();
                assert_eq!(
                    (
                        pw.acquisition_expense.to_bits(),
                        pw.maintenance_expense.to_bits()
                    ),
                    (
                        po.acquisition_expense.to_bits(),
                        po.maintenance_expense.to_bits()
                    )
                );
                assert!(!pw.expenses_by_category.is_empty() && po.expenses_by_category.is_empty());
                let ie = crate::assumptions::resolved::ResolvedExpenses::new(
                    "ie".into(),
                    crate::assumption_bundle::InflationConfig {
                        mode: crate::assumption_bundle::InflationMode::Flat,
                        rate: Some(0.10),
                        base_date: None,
                        vector: None,
                        vector_frequency: Default::default(),
                        scenario_index: None,
                        real_rate: None,
                        margin: None,
                        rationale: String::new(),
                    },
                    vec![crate::expense_category::ExpenseCategory {
                        name: "ic".into(),
                        columns: crate::expense_category::ColumnSpecs {
                            per_policy: crate::expense_category::ColumnSpec {
                                inflate: true,
                                anchor: crate::expense_category::InflationAnchor::Issue,
                                stated: None,
                            },
                            ..Default::default()
                        },
                        durations: vec![crate::expense_category::DurationRow {
                            from: 1,
                            per_policy: 120.0,
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                );
                assert!(ie.has_issue_inflation());
                let mut si = crate::state::PolicyState::with_details(50_000.0, ov.face_amount, 45);
                si.policy_month = 13;
                si.attained_age_months = 46 * 12;
                let pi = engine
                    .run_cycle_with_overrides_with_categories(
                        &mut si,
                        &built,
                        &ov,
                        &fa.clone().with_expenses(&ie),
                        400.0,
                        true,
                    )
                    .unwrap();
                assert!(
                    (pi.expenses_by_category["ic"] - 10.0 * ie.inflation_factor_at(13).unwrap())
                        .abs()
                        < 1e-12
                );
            }
        }
    }
}
