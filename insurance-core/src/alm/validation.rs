//! Pre-run validation for ALM projections.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use flexible_engine::{FlexibleAssumptions, InnerLoopConfig};

use super::{
    AlmRunConfig, AlmRunValidation, AlmValidationError, AlmValidationWarning, AssetModel,
    BlockProduct, BlockState, CreditedRateStrategy, InnerLoopInitializer,
};

/// Validate all ALM run inputs before the monthly loop starts.
///
/// Returns a validated summary on success, or a list of fatal errors.
/// Non-fatal issues are captured as warnings in the summary.
#[expect(clippy::too_many_arguments)]
pub fn validate_alm_run<'a>(
    blocks: &[BlockState],
    config: &AlmRunConfig,
    asset_models: &HashMap<String, Box<dyn AssetModel>>,
    credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
    products: &HashMap<String, Arc<BlockProduct>>,
    assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
    inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
    inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
) -> Result<AlmRunValidation, Vec<AlmValidationError>> {
    validate_alm_run_with_decrement_mode(
        blocks,
        config,
        asset_models,
        credited_rate_strategies,
        products,
        assumptions_by_product,
        inner_loop_configs,
        inner_loop_initializers,
        actuarial_math::policy_month::DecrementMode::ExpectedFractional,
    )
}

/// Validate all ALM run inputs before the monthly loop starts, enforcing strict
/// binary initial `inforce ∈ {0.0, 1.0}` across every policy (including `NaN`)
/// when `decrement_mode` is [`actuarial_math::policy_month::DecrementMode::DiscreteStochastic`].
#[expect(clippy::too_many_arguments)]
pub fn validate_alm_run_with_decrement_mode<'a>(
    blocks: &[BlockState],
    config: &AlmRunConfig,
    asset_models: &HashMap<String, Box<dyn AssetModel>>,
    credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
    products: &HashMap<String, Arc<BlockProduct>>,
    assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
    inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
    _inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
    decrement_mode: actuarial_math::policy_month::DecrementMode,
) -> Result<AlmRunValidation, Vec<AlmValidationError>> {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    // --- Config-level checks ---

    let seed = config.seed_credited_rate;
    if !seed.is_finite() || !(-0.5..=1.0).contains(&seed) {
        errors.push(AlmValidationError::InvalidSeedRate { value: seed });
    }

    if config.projection_months == 0 {
        errors.push(AlmValidationError::ZeroProjectionMonths);
    }

    let scenario_months = config.economic_scenario.len();
    let scenario_truncated = scenario_months < config.projection_months as usize;
    if scenario_truncated {
        warnings.push(AlmValidationWarning::ScenarioShorterThanHorizon {
            scenario_months,
            projection_months: config.projection_months,
        });
    }

    // --- Block-level checks ---

    let mut total_inforce: usize = 0;
    let mut active_product_keys = HashSet::new();

    for (index, block) in blocks.iter().enumerate() {
        if block.block_id.is_empty() {
            warnings.push(AlmValidationWarning::EmptyBlockId { index });
        }

        if !block.earned_rate_history.is_empty() || !block.credited_rate_history.is_empty() {
            warnings.push(AlmValidationWarning::NonEmptyRateHistory {
                block_id: block.block_id.clone(),
            });
        }

        if !asset_models.contains_key(&block.block_id) {
            errors.push(AlmValidationError::MissingAssetModel {
                block_id: block.block_id.clone(),
            });
        }

        if !credited_rate_strategies.contains_key(&block.block_id) {
            errors.push(AlmValidationError::MissingCreditedRateStrategy {
                block_id: block.block_id.clone(),
            });
        }

        // Policy-level checks. Under DiscreteStochastic, scan every policy
        // BEFORE `!entry.state.is_inforce()` so `NaN` (where `NaN >= floor` is
        // false) is never silently skipped (`REQ-302`).
        let require_binary = matches!(
            decrement_mode,
            actuarial_math::policy_month::DecrementMode::DiscreteStochastic { .. }
        );
        for entry in &block.policies {
            if require_binary && entry.state.inforce != 0.0 && entry.state.inforce != 1.0 {
                errors.push(AlmValidationError::NonBinaryInitialInforce {
                    block_id: block.block_id.clone(),
                    policy_id: entry.policy_id.clone(),
                    inforce: entry.state.inforce,
                });
            }
            if !entry.state.is_inforce() {
                continue;
            }
            total_inforce += 1;
            active_product_keys.insert(entry.product_key.clone());

            if !products.contains_key(&entry.product_key) {
                errors.push(AlmValidationError::MissingProduct {
                    block_id: block.block_id.clone(),
                    policy_id: entry.policy_id.clone(),
                    product_key: entry.product_key.clone(),
                });
            }

            // A generational mortality table needs the policy's issue year
            // (spec/generational-mortality-improvement D-2): refuse here,
            // before any month runs, rather than in the lookup.
            if let Some(fa) = assumptions_by_product.get(&entry.product_key)
                && let Err(e) = fa.mortality.require_issue_year(entry.state.issue_year)
            {
                errors.push(AlmValidationError::ImprovementWithoutIssueYear {
                    block_id: block.block_id.clone(),
                    policy_id: entry.policy_id.clone(),
                    product_key: entry.product_key.clone(),
                    detail: e.to_string(),
                });
            }
        }
    }

    // Check assumptions for all active product keys
    for product_key in &active_product_keys {
        if !assumptions_by_product.contains_key(product_key) {
            errors.push(AlmValidationError::MissingAssumptions {
                product_key: product_key.clone(),
            });
        }

        // Check inner-loop configs if provided
        // A fixed product has no inner loop by design (issue #133); its
        // reserve comes from a schedule, so the warning would be noise.
        let is_fixed = products
            .get(product_key)
            .is_some_and(|p| p.as_universal_life().is_none());
        if let Some(configs) = inner_loop_configs
            && !configs.contains_key(product_key)
            && !is_fixed
        {
            warnings.push(AlmValidationWarning::MissingInnerLoopConfig {
                product_key: product_key.clone(),
            });
        }
    }

    errors.extend(maturity_past_mortality_table(
        products,
        assumptions_by_product,
        inner_loop_configs,
    ));

    if total_inforce == 0 {
        warnings.push(AlmValidationWarning::NoInforcePolicies);
    }

    if errors.is_empty() {
        Ok(AlmRunValidation {
            total_inforce,
            active_product_keys,
            scenario_truncated,
            scenario_months,
            warnings,
        })
    } else {
        Err(errors)
    }
}

/// Every UL product key that matures past the end of a mortality table it is
/// run on: the outer table, and each valuation basis's with its prescribed
/// and alt-min tables (actuary, 2026-10-13). `validate_alm_run` refuses
/// these; the engine binary checks first so the run fails at load.
pub fn maturity_past_mortality_table<'a>(
    products: &HashMap<String, Arc<BlockProduct>>,
    assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
    inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
) -> Vec<AlmValidationError> {
    let mut keys: Vec<&String> = assumptions_by_product.keys().collect();
    keys.sort();
    let mut errors = Vec::new();
    for key in keys {
        let Some(product) = products.get(key).and_then(|p| p.as_universal_life()) else {
            continue;
        };
        let mut tables = vec![("outer".to_string(), &assumptions_by_product[key])];
        if let Some(config) = inner_loop_configs.and_then(|c| c.get(key)) {
            for v in &config.valuations {
                tables.push((v.basis_name.clone(), &v.assumptions));
                if let Some(a) = &v.prescribed_assumptions {
                    tables.push((format!("{} prescribed", v.basis_name), a));
                }
                if let Some(a) = &v.alt_min_assumptions {
                    tables.push((format!("{} alt-min", v.basis_name), a));
                }
            }
        }
        for (basis, assumptions) in tables {
            if let Err(e) = product.check_mortality_covers_maturity(assumptions.mortality) {
                errors.push(AlmValidationError::MaturityPastMortalityTable {
                    product_key: key.clone(),
                    basis,
                    detail: e.to_string(),
                });
            }
        }
    }
    errors
}
