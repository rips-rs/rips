//! **Phase 9.7** — Aux mortality / discount-rate resolution for
//! recipe-driven dispatch.
//!
//! When a `[[valuation_bases]]` entry references a recipe that needs
//! supplementary assumption sets (alt-min for the deficiency overlay,
//! prescribed for the NPR floor), the assumption-loading layer can use
//! these helpers to look up the named bases from the same assumption
//! file and produce the per-call inputs that
//! `InnerLoopValuation::with_alt_min_assumptions` /
//! `with_prescribed_assumptions` need.
//!
//! This module is shared between `batch.rs::run_batch` (the production
//! per-policy projection path) and the integrated assumption-resolution
//! test in `valuation_assumptions.rs` so both consume the same
//! resolution semantics.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::NaiveDate;

use crate::assumption_bundle::{AssumptionBundle, build_mortality_from_bundle};
use crate::assumptions::AssumptionResolver;
use crate::product_config::{InnerLoopBasis, ValuationBasisConfig};
use crate::reserve_recipe::{FloorKind, ReserveRecipe};
use crate::valuation_assumptions::ValuationAssumptionRegistry;
use actuarial_math::common::RateTableRegistry;
use actuarial_math::error::{ActuarialError, ActuarialResult};
use actuarial_math::mortality::MortalityAssumptionSet;

/// Per-basis aux assumption inputs auto-resolved from the assumption
/// set when the basis's recipe declares them.
///
/// `alt_min` is `Some` when the recipe's deficiency slot is
/// `AltMinBasis { assumption_set }`; `prescribed` is `Some` when the recipe's
/// floor stack contains a `NetPremiumReserve { config: NprConfig {
/// prescribed_basis } }` floor. Each tuple is
/// `(mortality, credited_rate, discount_rate)` — enough state for the
/// per-work-item closure to construct a `FlexibleAssumptions` borrowing
/// the aux mortality.
pub struct InnerBasisAux {
    pub alt_min: Option<(Arc<MortalityAssumptionSet>, f64, f64)>,
    pub prescribed: Option<(Arc<MortalityAssumptionSet>, f64, f64)>,
}

/// Find the prescribed-basis name from the recipe's floor stack when a
/// `NetPremiumReserve` floor is present. Returns the first such name;
/// recipes with multiple NPR floors (rare) take the first.
pub fn extract_prescribed_basis_name(recipe: &ReserveRecipe) -> Option<&str> {
    recipe.floors.stack.iter().find_map(|f| match f {
        FloorKind::NetPremiumReserve { config } => Some(config.prescribed_basis.as_str()),
        _ => None,
    })
}

/// Resolve an aux basis name (e.g. `"alt_min_1980_cso"`) to an
/// `&AssumptionBundle` via the product-side bundle binding.
fn resolve_aux_bundle<'a>(
    basis_id: &str,
    all_bases: &[ValuationBasisConfig],
    issue_date: NaiveDate,
    assumption_registry: &'a ValuationAssumptionRegistry,
) -> Option<&'a AssumptionBundle> {
    let entry = all_bases.iter().find(|b| b.name == basis_id)?;
    assumption_registry.resolve_bundle(entry.assumption_set_name(), issue_date)
}

/// Resolve the alt_min and prescribed aux mortalities for a basis.
///
/// Each aux basis name is resolved via the product-side binding: a
/// `[[valuation_bases]]` entry whose `name` matches the aux basis name
/// and whose `assumption_set` names the aux bundle.
///
/// Errors clearly when a recipe declares an aux basis name but the
/// product carries no `[[valuation_bases]]` entry binding it — the error
/// lists the recipe slot and the missing basis name.
#[expect(clippy::too_many_arguments)]
pub fn resolve_basis_aux(
    basis_cfg: &ValuationBasisConfig,
    all_bases: &[ValuationBasisConfig],
    issue_date: NaiveDate,
    assumption_registry: &ValuationAssumptionRegistry,
    registry: &RateTableRegistry,
    characteristics: &HashMap<String, String>,
    outer_credited_rate: f64,
    guaranteed_interest_rate: f64,
    alt_min_basis_id: Option<&str>,
    prescribed_basis_id: Option<&str>,
) -> ActuarialResult<InnerBasisAux> {
    let resolve_one = |basis_id: &str,
                       slot_label: &str|
     -> ActuarialResult<(Arc<MortalityAssumptionSet>, f64, f64)> {
        let bundle = resolve_aux_bundle(basis_id, all_bases, issue_date, assumption_registry)
            .ok_or_else(|| {
                ActuarialError::FlexibleProduct(format!(
                    "Basis '{}' references {} = '{}' but no assumptions could \
                         be resolved for it. To fix: add a [[valuation_bases]] \
                         entry with name = '{}' on the product TOML naming an \
                         assumption_set (bundle id).",
                    basis_cfg.name, slot_label, basis_id, basis_id
                ))
            })?;
        let mort = Arc::new(build_mortality_from_bundle(
            bundle,
            registry,
            characteristics,
        )?);
        let cr = match basis_cfg.projection_basis_resolved() {
            InnerLoopBasis::Guaranteed => guaranteed_interest_rate,
            InnerLoopBasis::Current => outer_credited_rate,
        };
        Ok((mort, cr, bundle.discount_rate()))
    };

    let alt_min = alt_min_basis_id
        .map(|id| resolve_one(id, "deficiency.assumption_set"))
        .transpose()?;
    let prescribed = prescribed_basis_id
        .map(|id| resolve_one(id, "floors.NetPremiumReserve.prescribed_basis"))
        .transpose()?;

    Ok(InnerBasisAux {
        alt_min,
        prescribed,
    })
}

/// Convenience: resolve aux for a basis by inspecting its recipe to
/// determine which (if any) aux bases need resolution. Returns
/// `InnerBasisAux` with `alt_min` and `prescribed` fields populated as
/// appropriate.
#[expect(clippy::too_many_arguments)] // dropped by Step-6 PR2 signature edit; restored
pub fn resolve_basis_aux_from_recipe(
    basis_cfg: &ValuationBasisConfig,
    all_bases: &[ValuationBasisConfig],
    issue_date: NaiveDate,
    assumption_registry: &ValuationAssumptionRegistry,
    registry: &RateTableRegistry,
    characteristics: &HashMap<String, String>,
    outer_credited_rate: f64,
    guaranteed_interest_rate: f64,
) -> ActuarialResult<InnerBasisAux> {
    let recipe = basis_cfg.recipe.as_ref();
    let alt_min_basis_id = recipe
        .and_then(|r| r.requires_alt_min_basis())
        .map(|s| s.to_string());
    let prescribed_basis_id = recipe
        .and_then(extract_prescribed_basis_name)
        .map(|s| s.to_string());
    resolve_basis_aux(
        basis_cfg,
        all_bases,
        issue_date,
        assumption_registry,
        registry,
        characteristics,
        outer_credited_rate,
        guaranteed_interest_rate,
        alt_min_basis_id.as_deref(),
        prescribed_basis_id.as_deref(),
    )
}

/// Cached variant of [`resolve_basis_aux_from_recipe`] that resolves aux
/// mortalities through a shared [`AssumptionResolver`], avoiding rebuilding
/// identical mortality tables across demographic variants and warm runs.
#[expect(clippy::too_many_arguments)]
pub fn resolve_basis_aux_from_recipe_with_resolver(
    basis_cfg: &ValuationBasisConfig,
    all_bases: &[ValuationBasisConfig],
    issue_date: NaiveDate,
    assumption_registry: &ValuationAssumptionRegistry,
    resolver: &mut AssumptionResolver,
    registry: &RateTableRegistry,
    characteristics: &HashMap<String, String>,
    outer_credited_rate: f64,
    guaranteed_interest_rate: f64,
) -> ActuarialResult<InnerBasisAux> {
    let recipe = basis_cfg.recipe.as_ref();
    let alt_min_basis_id = recipe.and_then(|r| r.requires_alt_min_basis());
    let prescribed_basis_id = recipe.and_then(extract_prescribed_basis_name);

    let mut resolve_one = |basis_id: &str,
                           slot_label: &str|
     -> ActuarialResult<(Arc<MortalityAssumptionSet>, f64, f64)> {
        let bundle = resolve_aux_bundle(basis_id, all_bases, issue_date, assumption_registry)
            .ok_or_else(|| {
                ActuarialError::FlexibleProduct(format!(
                    "Basis '{}' references {} = '{}' but no assumptions could \
                         be resolved for it. To fix: add a [[valuation_bases]] \
                         entry with name = '{}' on the product TOML naming an \
                         assumption_set (bundle id).",
                    basis_cfg.name, slot_label, basis_id, basis_id
                ))
            })?;
        // Share the resolver's cached `Arc<MortalityAssumptionSet>` directly
        // instead of deep-cloning the underlying mortality table.
        let mort = resolver.resolve_mortality_set(bundle, characteristics, registry)?;
        let cr = match basis_cfg.projection_basis_resolved() {
            InnerLoopBasis::Guaranteed => guaranteed_interest_rate,
            InnerLoopBasis::Current => outer_credited_rate,
        };
        Ok((mort, cr, bundle.discount_rate()))
    };

    let alt_min = alt_min_basis_id
        .map(|id| resolve_one(id, "deficiency.assumption_set"))
        .transpose()?;
    let prescribed = prescribed_basis_id
        .map(|id| resolve_one(id, "floors.NetPremiumReserve.prescribed_basis"))
        .transpose()?;

    Ok(InnerBasisAux {
        alt_min,
        prescribed,
    })
}
