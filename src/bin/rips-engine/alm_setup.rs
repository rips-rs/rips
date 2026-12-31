//! ALM setup — build block states, products, assumptions, economic scenarios,
//! and inner loop configurations for the projection engine.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Datelike, NaiveDate};

use actuarial_math::ProjectionBasis;
use actuarial_math::common::RateTableRegistry;
use actuarial_math::common::manifest::ResolvedBundleRef;
use actuarial_math::interest::{DiscountSource, SpotCurve};
use actuarial_math::mortality::MortalityAssumptionSet;
use actuarial_math::scenario::{AirgConfig, AirgReader, DerivedKey, GeneratedScenario};
use flexible_engine::assumption_bundle::AssumptionBundle;
use flexible_engine::assumption_bundle::INDEX_SERIES_MONTHS;
use flexible_engine::assumptions::{
    AssembledAssumptions, AssumptionResolver, bridge::to_flexible_assumptions,
};
use flexible_engine::aux_resolver::resolve_basis_aux_from_recipe_with_resolver;
use flexible_engine::discount_spec::DiscountSpec;
use flexible_engine::earned_rate_spec::{EarnedRateSpec, validate_earned_rate_requirement};
use flexible_engine::fund_bucket::{BucketedAccountValue, IndexAssumptions};
use flexible_engine::prescribed_vm20_registry::{
    recipe_references_prescribed_vm20, register_prescribed_vm20_sets,
};
use flexible_engine::product_config::{ProductConfigFile, ValuationBasisConfig};
use flexible_engine::reserve_recipe::ReserveRecipe;
use flexible_engine::scenario_registry::ScenarioRegistry;
use flexible_engine::valuation_assumptions::{
    ValuationAssumptionRegistry, resolve_basis_set, resolve_outer_loop_set,
};
use flexible_engine::{
    FlexibleAssumptions, GoesBlend, InnerLoopConfig, InnerLoopFrequency, NlgType, PolicyOverrides,
    PolicyState, StochasticInnerConfig, UniversalLifeProduct,
};

use insurance_core::alm::{
    AssetPortfolio, BlockProduct, BlockState, EconomicScenario, MonthlyEconomicData,
    PolicyStateEntry, YieldCurve, next_monthiversary_index,
};
use rips::engine::{InnerLoopScenarioSources, NamedScenarioSource, RunConfig, ScenarioSourceKind};

use super::affinity::{
    AffinityGroup, ContractRef, DeferredAnnuityDecl, FixedProductDecl, IswlProductDecl,
    MortalityKey, ParWlProductDecl,
};
use crate::product_catalog::{ProductCatalog, ProductDeclaration};

/// The calendar year a policy was issued in, for a generational mortality
/// table (`spec/generational-mortality-improvement`). Negative years do not
/// occur on an inforce file; `u32` matches the mortality lookup.
pub(crate) fn issue_year_of(issue_date: NaiveDate) -> u32 {
    use chrono::Datelike;
    issue_date.year().max(0) as u32
}

/// T-311 — initial `(policy_month, attained_age_months)` for a policy aged from
/// its issue date to the projection start.
///
/// `policy_month` is the next monthiversary on/after the projection start
/// (`next_monthiversary_index`), clamped to `>= 1`: new business (issue on or
/// after the start) is month 1, byte-identical to the constructor default.
/// Attained age advances in lockstep with duration, preserving the constructor
/// invariant `attained_age_months = issue_age*12 + (policy_month - 1)` (so month
/// 1 is exactly the issue age).
pub(crate) fn initial_aging(
    issue_date: NaiveDate,
    projection_date: NaiveDate,
    issue_age: u32,
) -> (u32, u32) {
    let policy_month = next_monthiversary_index(issue_date, projection_date).max(1);
    let attained_age_months = issue_age * 12 + (policy_month - 1);
    (policy_month, attained_age_months)
}

/// Per-policy VUL separate-account allocation: `(total value, allocation by
/// asset class)`. Built from the inforce `SeparateAccount` buckets.
pub(crate) type VulAllocMap = HashMap<u64, (f64, HashMap<flexible_engine::AssetClass, f64>)>;

/// Parse a contract's `issue_date` (`YYYY-MM-DD`). An omitted/blank
/// `issue_date` (used by legacy CSV rows and new-business defaults) resolves to
/// `default_date` (`projection_date`), whereas any non-empty malformed string
/// fails loudly instead of silently substituting `projection_date` or dropping
/// the contract from mortality-improvement cohorts.
pub(crate) fn parse_contract_issue_date(
    policy_id: u64,
    raw: &str,
    default_date: NaiveDate,
) -> anyhow::Result<NaiveDate> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(default_date);
    }
    NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").map_err(|e| {
        anyhow::anyhow!("policy {policy_id}: invalid issue_date '{raw}' (expected YYYY-MM-DD): {e}")
    })
}

/// Load fund buckets, splitting them into the IUL/fixed `BucketedAccountValue`
/// map and the VUL `SeparateAccount` allocation map. Single source of truth for
/// both the main projection path (`projection.rs`) and the scenario-runner path
/// (`scenarios.rs`). Returns empty maps when `buckets_path` is `None`, and
/// propagates CSV load and per-policy bucket validation errors loudly instead
/// of silently falling back to `$0` account value.
#[cfg(test)]
pub(crate) fn load_bucket_maps(
    buckets_path: Option<&Path>,
) -> anyhow::Result<(HashMap<u64, BucketedAccountValue>, VulAllocMap)> {
    let Some(path) = buckets_path else {
        return Ok((HashMap::new(), HashMap::new()));
    };
    let bytes = std::fs::read(path)
        .map_err(|e| anyhow::anyhow!("failed to read buckets_file {}: {e}", path.display()))?;
    load_bucket_maps_from_bytes(path, &bytes)
}

pub(crate) fn load_bucket_maps_from_bytes(
    path: &Path,
    bytes: &[u8],
) -> anyhow::Result<(HashMap<u64, BucketedAccountValue>, VulAllocMap)> {
    use flexible_engine::fund_bucket::ChargeDeductionStrategy;
    use flexible_engine::inforce::{
        build_bucketed_av, load_buckets_csv_bytes, separate_account_allocation,
    };

    let buckets = load_buckets_csv_bytes(bytes)
        .map_err(|e| anyhow::anyhow!("failed to load buckets_file {}: {e}", path.display()))?;
    let mut by_policy: HashMap<u64, Vec<_>> = HashMap::new();
    for b in &buckets {
        by_policy.entry(b.policy_id).or_default().push(b.clone());
    }
    let mut bucket_map = HashMap::with_capacity(by_policy.len());
    let mut vul_map: VulAllocMap = HashMap::new();
    let mut policy_ids: Vec<u64> = by_policy.keys().copied().collect();
    policy_ids.sort_unstable();
    for pid in policy_ids {
        let pb = &by_policy[&pid];
        if let Some((total, alloc)) = separate_account_allocation(pb) {
            vul_map.insert(pid, (total, alloc));
        } else {
            let av =
                build_bucketed_av(pb, ChargeDeductionStrategy::ProRata, None).map_err(|e| {
                    anyhow::anyhow!(
                        "invalid fund buckets for policy {pid} in {}: {e}",
                        path.display()
                    )
                })?;
            bucket_map.insert(pid, av);
        }
    }
    Ok((bucket_map, vul_map))
}

// ── ALM setup struct ─────────────────────────────────────────────

pub(crate) struct AlmSetup<'a> {
    pub blocks: Vec<BlockState>,
    pub products: HashMap<String, Arc<BlockProduct>>,
    pub assumptions_by_product: HashMap<String, FlexibleAssumptions<'a>>,
    pub setup_degradations: std::collections::BTreeMap<String, usize>,
}

// ── Build ALM setup from affinity groups ─────────────────────────

// ── Block assembly (issue #101) ──────────────────────────────────

/// Add one affinity group's policies to the block named by `block_id`,
/// creating the block if this is the first group to name it.
///
/// A block is an ASSET-LIABILITY BOUNDARY: one portfolio, one asset model, and
/// one credited rate PER PRODUCT. An affinity group is a computational device
/// for avoiding redundant product builds.
///
/// `blocks` is a Vec with a side index rather than a map because BLOCK ORDER
/// reaches rayon and the output; insertion order has to survive.
///
/// `credited_rate` is recorded against each PRODUCT the group brings, not
/// against the block. Phase 1a took the opening group's rate and said so was a
/// placeholder; this is the replacement. A second group joining a block keeps
/// its own product's rate instead of inheriting the rate of whoever got there
/// first, which is the only answer that does not re-credit a product because of
/// the company it keeps (#101 phase 2).
pub(crate) fn add_group_to_block(
    blocks: &mut Vec<BlockState>,
    block_index: &mut HashMap<String, usize>,
    block_id: String,
    policies: Vec<PolicyStateEntry>,
    credited_rate: Option<f64>,
) {
    // Only collect distinct product IDs when `credited_rate` is `Some`; fixed
    // products pass `None` and skip all per-policy String cloning + sorting.
    let products: Vec<String> = if credited_rate.is_some() {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut p: Vec<String> = Vec::new();
        for e in &policies {
            if seen.insert(e.product_id.as_str()) {
                p.push(e.product_id.clone());
            }
        }
        p
    } else {
        Vec::new()
    };

    let i = match block_index.get(&block_id) {
        Some(&i) => {
            blocks[i].policies.extend(policies);
            i
        }
        None => {
            block_index.insert(block_id.clone(), blocks.len());
            blocks.push(BlockState {
                block_id,
                // Seeded by `seed_block_portfolios` once the block is whole.
                asset_portfolio: AssetPortfolio::new(0.0),
                policies,
                credited_rates: std::collections::BTreeMap::new(),
                earned_rate_history: Vec::new(),
                credited_rate_history: Vec::new(),
                credited_rate_histories: std::collections::BTreeMap::new(),
                dividend_scales: Default::default(),
                month_results: Vec::new(),
            });
            blocks.len() - 1
        }
    };

    // `None` for a product that does not credit — a fixed product has no
    // account value, so seeding it a rate would only put a number on the
    // inception row that nothing was credited at.
    if let Some(credited_rate) = credited_rate {
        for product_id in products {
            blocks[i].credited_rates.insert(product_id, credited_rate);
        }
    }
}

/// Seed each block's par WL scale books (`spec/par-wl` D-10, REQ-108): one
/// per par WL product the block holds, from the run's `par_wl_opening` entry
/// and the dividend bundle's spreads. A par WL product with no opening entry
/// is refused: there is no default scale, and an empty book would leave its
/// policies with nothing to step on.
pub(crate) fn seed_dividend_scales(
    blocks: &mut [BlockState],
    spreads: &HashMap<String, flexible_engine::assumption_bundle::DividendConfig>,
    opening: &HashMap<String, insurance_core::alm::DividendScaleOpening>,
) -> anyhow::Result<()> {
    for block in blocks {
        for product in block.products_present() {
            let Some(s) = spreads.get(&product) else {
                continue;
            };
            let o = opening.get(&product).ok_or_else(|| {
                anyhow::anyhow!(
                    "par WL product '{product}' has no par_wl_opening entry in the run config: \
                     its dividend scale at the valuation date must be stated"
                )
            })?;
            block.dividend_scales.insert(
                product,
                insurance_core::alm::DividendScaleBook::open(
                    o,
                    s.interest_spread,
                    s.accumulation_spread,
                ),
            );
        }
    }
    Ok(())
}

/// Seed each block's asset portfolio at 105% of its opening account value.
///
/// Separate from `add_group_to_block` because seeding is a decision about a
/// WHOLE block, and a block is not whole until every group has been added. The
/// 105% is unchanged from the per-group seeding it replaces; what changes, once
/// blocks hold more than one group, is which policies the sum runs over.
/// Attach both guarantees' tables to a group's outer assumptions: the
/// enhanced guarantee's required-premium schedule, then the basic
/// guarantee's Minimum Monthly Premium rate table.
pub(crate) fn with_guarantee_tables<'a>(
    assumptions: FlexibleAssumptions<'a>,
    ul: &UniversalLifeProduct,
    registry: &'a RateTableRegistry,
    warned: &mut HashSet<String>,
) -> anyhow::Result<FlexibleAssumptions<'a>> {
    let assumptions = with_guarantee_schedule(assumptions, ul, registry, warned)?;
    with_basic_guarantee_table(assumptions, ul, registry)
}

/// Attach the basic guarantee's Minimum Monthly Premium rate table (per
/// $1,000 by issue age), selected by the group's characteristics
/// (Gender / Risk_Class) when the table is a categorical set, as the COI
/// rate manual is. A new provision with no legacy data behind it, so
/// a named table that is missing, or has no rate for the group's issue age,
/// refuses rather than silently leaving the policies without one.
fn with_basic_guarantee_table<'a>(
    assumptions: FlexibleAssumptions<'a>,
    ul: &UniversalLifeProduct,
    registry: &'a RateTableRegistry,
) -> anyhow::Result<FlexibleAssumptions<'a>> {
    let Some(name) = ul
        .basic_nlg
        .as_ref()
        .and_then(|b| b.rate_table_name.as_deref())
    else {
        return Ok(assumptions);
    };
    let table = registry
        .resolve_with_characteristics(name, &ul.characteristics)
        .map_err(|e| anyhow::anyhow!("product '{}': basic guarantee table: {e}", ul.product_id))?;
    if table.get(&[ul.issue_age]).is_none() {
        return Err(anyhow::anyhow!(
            "product '{}': Minimum Monthly Premium table '{name}' has no rate for issue age {}",
            ul.product_id,
            ul.issue_age
        ));
    }
    Ok(assumptions.with_basic_nlg_mmp_table(table))
}

/// Engage the product's enhanced no-lapse guarantee on a policy at setup.
///
/// A policy in force at time 0 is taken to have met its guarantee's
/// conditions to date (actuary, 2026-09-28). The inforce carries no premium
/// history, so a policy opening after its first month starts its
/// premium-funding accumulation at the cumulative requirement for its
/// current policy year. Otherwise a guarantee that disallows catch-up
/// would fail its first test and latch off for good.
pub(crate) fn engage_enhanced_guarantee(
    ul: &UniversalLifeProduct,
    state: &mut PolicyState,
    schedule: Option<&actuarial_math::common::RateTable>,
) {
    if state.policy_month > 1
        && let Some(required) = schedule.and_then(|t| {
            let policy_year = (state.policy_month - 1) / 12 + 1;
            t.get(&[ul.issue_age, policy_year])
        })
    {
        state.nlg_accumulated_value = state.nlg_accumulated_value.max(required);
    }
    state.engage_enhanced_nlg(ul.nlg.as_ref());
}

/// The basic guarantee's test state for one inforce policy: its own stated
/// Minimum Monthly Premium, else the product table at its own face.
/// `start_month` is the policy's month at the projection start (after
/// `initial_aging`), so a policy already past its period is unprotected
/// from its first check.
pub(crate) fn basic_guarantee_state(
    ul: &UniversalLifeProduct,
    cref: &ContractRef,
    mmp_table: Option<&actuarial_math::common::RateTable>,
    start_month: u32,
) -> anyhow::Result<Option<flexible_engine::BasicNlgState>> {
    flexible_engine::BasicNlgState::for_policy(
        ul.basic_nlg.as_ref(),
        ul.issue_age,
        cref.face_amount,
        cref.minimum_monthly_premium,
        mmp_table,
        // The loan as owed, accrued interest included, as `protects` compares
        // it each month (`spec/ul-loans` O-4).
        cref.loan_balance + cref.loan_accrued_interest,
        start_month,
    )
    .map_err(|e| anyhow::anyhow!("policy {}: {e}", cref.policy_id))
}

/// Attach a premium-funding guarantee's required-premium schedule to a
/// group's outer assumptions.
///
/// A product that names a schedule the registry lacks gets a warning (once
/// per product, via `warned`) and runs without one, so its required premium
/// is 0 — the behaviour every run had before this was wired, now said out
/// loud until the table data exists. A schedule that IS bound must cover
/// every policy year the premium-funding test runs for this issue age;
/// otherwise the lookup past its end would pass the test for free.
pub(crate) fn with_guarantee_schedule<'a>(
    assumptions: FlexibleAssumptions<'a>,
    ul: &UniversalLifeProduct,
    registry: &'a RateTableRegistry,
    warned: &mut HashSet<String>,
) -> anyhow::Result<FlexibleAssumptions<'a>> {
    let Some(nlg) = ul.nlg.as_ref().filter(|n| n.enabled) else {
        return Ok(assumptions);
    };
    let tested_years = match nlg.nlg_type {
        NlgType::ShadowAccount => return Ok(assumptions),
        NlgType::PremiumFunding => u32::MAX,
        NlgType::Hybrid { early_years } => early_years,
    };
    let Some(name) = ul.resolved_table("nlg_schedule", ProjectionBasis::Current) else {
        return Ok(assumptions);
    };
    let Ok(table) = registry.resolve_single(name) else {
        if warned.insert(ul.product_id.clone()) {
            tracing::warn!(
                product = %ul.product_id,
                table = name,
                "guarantee schedule table not found: the premium-funding test \
                 requires no premium, so the guarantee holds unconditionally"
            );
        }
        return Ok(assumptions);
    };
    let period_years = match nlg.guarantee_months {
        Some(months) => months.div_ceil(12),
        None => ul.maturity_age.saturating_sub(ul.issue_age),
    };
    for year in 1..=period_years.min(tested_years) {
        if table.get(&[ul.issue_age, year]).is_none() {
            return Err(anyhow::anyhow!(
                "product '{}': guarantee schedule '{name}' has no required premium for \
                 issue age {} policy year {year}, inside the guarantee period",
                ul.product_id,
                ul.issue_age
            ));
        }
    }
    Ok(assumptions.with_nlg_schedule(table))
}

pub(crate) fn seed_block_portfolios(blocks: &mut [BlockState]) {
    for block in blocks.iter_mut() {
        let initial_av: f64 = block.policies.iter().map(|p| p.state.fund()).sum();
        block.asset_portfolio = AssetPortfolio::new(initial_av * 1.05);
    }
}

pub(crate) fn build_economic_scenario(months: u32, with_yield_curve: bool) -> EconomicScenario {
    let base_tenors: Vec<(u32, f64)> = vec![
        (3, 0.0357),
        (12, 0.0331),
        (24, 0.03475),
        (60, 0.03677),
        (120, 0.04163),
        (360, 0.0475),
    ];

    let data: Vec<MonthlyEconomicData> = (0..months)
        .map(|m| {
            let drift = (m as f64) * 0.00005;
            let yield_curve = if with_yield_curve {
                let shifted: Vec<(u32, f64)> =
                    base_tenors.iter().map(|&(t, r)| (t, r + drift)).collect();
                Some(YieldCurve::new(shifted))
            } else {
                None
            };
            MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.035 + drift,
                credit_spread: 0.01,
                yield_curve,
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            }
        })
        .collect();
    EconomicScenario { months: data }
}

// ── Inner loop configuration builders ────────────────────────────

pub(crate) type AuxMortalityMap =
    HashMap<String, HashMap<MortalityKey, (Arc<MortalityAssumptionSet>, f64, f64)>>;

/// Pre-resolved aux mortalities for inner-loop bases.
///
/// Carries the `alt_min` and `prescribed` mortalities for each basis whose
/// recipe declares them. This struct owns the `MortalityAssumptionSet`
/// values so `FlexibleAssumptions<'a>` can borrow from it for lifetime `'a`.
/// Built once at the call site before constructing `InnerLoopConfig`s.
pub(crate) struct AuxMortalities {
    /// key = basis_name → (gender, risk_class) → (alt_min_mortality, alt_min_cr, alt_min_dr)
    pub alt_min: AuxMortalityMap,
    /// key = basis_name → (gender, risk_class) → (prescribed_mortality, prescribed_cr, prescribed_dr)
    pub prescribed: AuxMortalityMap,
}

impl AuxMortalities {
    pub fn empty() -> Self {
        Self {
            alt_min: HashMap::new(),
            prescribed: HashMap::new(),
        }
    }
}

/// Spot curves pre-loaded by the engine binary (where `data_dir` is available)
/// for the file-based discount modes, keyed by inner-loop basis name.
#[derive(Default)]
pub(crate) struct PreloadedDiscountCurves {
    /// Mode 1b (`ConstantCurveFile`): one constant curve per basis.
    pub constant: HashMap<String, SpotCurve>,
    /// Mode 2 (`CurvesPerStep`): per-ALM-valuation-month curves per basis.
    pub per_step: HashMap<String, Arc<HashMap<u32, SpotCurve>>>,
}

/// One product's resolved inner-loop assumption inputs (per-product-assumptions
/// Phase 1). Built from the product's own `[[valuation_bases]]` /
/// `assumption_set` declarations — never another product's. Mortalities and
/// aux assumptions are attached after affinity grouping
/// ([`attach_variant_assumptions`]) since they resolve per
/// (gender, risk_class) variant.
pub(crate) struct ProductBases<'a> {
    /// The product's inner-loop basis declarations, in TOML order.
    pub declared: Vec<&'a ValuationBasisConfig>,
    /// The product's full `[[valuation_bases]]` list (aux-basis resolution
    /// routes through it).
    pub valuation_bases: &'a [ValuationBasisConfig],
    /// basis_name → resolved assumptions. REQ-020: every declared basis
    /// resolves or the run fails validation — no silent gaps.
    pub basis_data: HashMap<String, &'a AssumptionBundle>,
    /// File-based discount curves for this product's bases (Modes 1b/2 + S1).
    pub discount_curves: PreloadedDiscountCurves,
    /// basis_name → resolved `[earned_rate]` spec (only bases whose recipe
    /// requires one; validated at resolution).
    pub earned_rates: HashMap<String, EarnedRateSpec>,
    /// basis_name → the bundle's `[index_returns]` series, for an IUL
    /// product's current-basis inner loops only (spec/iul-indexed-crediting
    /// FR-6/FR-7).
    pub index_returns: HashMap<String, HashMap<String, Arc<Vec<f64>>>>,
    /// Alt-min / prescribed aux mortalities (keyed by basis name within).
    pub aux: AuxMortalities,
}

/// product_id → resolved bases. BTree-ordered so every observable side effect
/// (diagnostics, manifest entries) iterates deterministically (REQ-003).
pub(crate) type PerProductAssumptions<'a> = BTreeMap<String, ProductBases<'a>>;

/// Manifest bundle provenance: product id → basis name → resolved ref
/// (REQ-040).
pub(crate) type ProductBundleRefs = BTreeMap<String, BTreeMap<String, ResolvedBundleRef>>;

/// One product's resolved OUTER-loop assumptions (per-product-assumptions
/// Phase 2, REQ-050/051): the bundle its own `[[valuation_bases]]`
/// declarations select (explicit run-config override → best_estimate →
/// statutory), plus every derived outer input the march consumes — effective
/// credited rate (run override already applied), outer lapse, per-variant
/// valuation mortalities (multiplier applied), and the `[earned_rate]` spec.
pub(crate) struct OuterProductAssumptions {
    /// The resolved assumption-set (bundle) id — the composable resolver
    /// re-resolves per group against this.
    pub set: String,
    /// Outer basis name ("best_estimate" by convention unless overridden).
    pub basis_name: String,
    /// Effective outer credited rate: `credited_rate_override` (global
    /// explicit knob, REQ-052) else the basis's credited/discount fallback.
    pub credited_rate: f64,
    /// Resolved outer `[earned_rate]` spec (Phase-6 substitution).
    pub earned_rate: Option<EarnedRateSpec>,
    /// The bundle's `[behavior.withdrawals].utilization`
    /// (`spec/variable-annuity` FR-7): the share of a variable annuity's
    /// free-withdrawal allowance taken each month; 0 when the section is
    /// absent. Read by the VA step only.
    pub withdrawal_utilization: f64,
    /// The bundle's `[behavior.loans].utilization` (`spec/policy-loans`
    /// REQ-504): the share of the loan value a loaned whole-life policy
    /// borrows; 0 when the section is absent. Read by the whole-life
    /// families only.
    pub loan_utilization: f64,
    /// Manifest provenance ref (carries the `OuterLoopSource`).
    pub bundle_ref: Option<ResolvedBundleRef>,
}

/// product id → resolved outer assumptions, BTree-ordered (REQ-003).
pub(crate) type PerProductOuter = BTreeMap<String, OuterProductAssumptions>;

/// Run-config knobs applied uniformly across products during outer
/// resolution (all global explicit overrides by design).
pub(crate) struct OuterResolutionParams<'r> {
    pub explicit_bundle_id: Option<&'r str>,
    pub projection_date: NaiveDate,
    pub credited_rate_override: Option<f64>,
}

/// Resolve the outer loop per product (per-product-assumptions Phase 2,
/// REQ-050/051/060): `resolve_outer_loop_set` precedence per product
/// (explicit override → best_estimate → statutory → error), then the derived
/// outer inputs. Collect-all errors.
pub(crate) fn resolve_per_product_outer(
    catalog: &ProductCatalog,
    assumption_registry: &ValuationAssumptionRegistry,
    params: &OuterResolutionParams<'_>,
) -> Result<PerProductOuter, Vec<String>> {
    let mut out: PerProductOuter = BTreeMap::new();
    let mut errors: Vec<String> = Vec::new();

    for (pid, decl) in &catalog.declarations {
        let choice = match resolve_outer_loop_set(
            params.explicit_bundle_id,
            decl.valuation_bases(),
            assumption_registry,
            params.projection_date,
        ) {
            Ok(c) => c,
            Err(e) => {
                errors.push(format!(
                    "product '{pid}': outer-loop resolution failed: {e}"
                ));
                continue;
            }
        };
        let Some(bundle) =
            assumption_registry.resolve_bundle(&choice.assumption_set, params.projection_date)
        else {
            errors.push(format!(
                "product '{pid}': no '{}' basis in assumption set '{}' at {}",
                choice.basis_name, choice.assumption_set, params.projection_date
            ));
            continue;
        };

        // Manifest provenance (REQ-061): the ref carries the per-product
        // selection source.
        let bundle_ref = flexible_engine::manifest_inputs::resolved_bundle_ref_from_registry(
            &choice.assumption_set,
            params.projection_date,
            assumption_registry,
        )
        .map(|r| r.with_outer_loop_source(choice.source));

        // Outer [earned_rate] spec (Phase-6 substitution; None/FromAssets
        // leaves the asset model in place).
        let earned_rate: Option<EarnedRateSpec> = bundle.earned_rate.clone();

        // spec/variable-annuity FR-7: the elective-withdrawal utilization,
        // read by the VA step only; every other product ignores it.
        let withdrawal_utilization = bundle
            .behavior
            .withdrawals
            .as_ref()
            .map(|w| w.utilization)
            .unwrap_or(0.0);
        // spec/policy-loans REQ-504: the loan utilization, read by the
        // whole-life families only.
        let loan_utilization = bundle
            .behavior
            .loans
            .as_ref()
            .map(|l| l.utilization)
            .unwrap_or(0.0);

        // Effective credited rate: global explicit override wins (REQ-052).
        let credited_rate = params
            .credited_rate_override
            .unwrap_or_else(|| bundle.discount_rate());

        // spec/iul-indexed-crediting FR-5: warn once if an IUL product's
        // strategy index has no `[index_returns]` series in its outer bundle.
        if let Some(ic) = decl.as_ul().and_then(|c| c.indexed_crediting.as_ref()) {
            let series = bundle.index_monthly(INDEX_SERIES_MONTHS);
            warn_missing_index_series(pid, &choice.assumption_set, ic, &series);
        }

        out.insert(
            pid.clone(),
            OuterProductAssumptions {
                set: choice.assumption_set,
                basis_name: choice.basis_name,
                credited_rate,
                earned_rate,
                withdrawal_utilization,
                loan_utilization,
                bundle_ref,
            },
        );
    }

    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

/// One warning per strategy index the bundle has no `[index_returns]`
/// series for (spec/iul-indexed-crediting FR-5): the segments on that
/// index credit their floor.
fn warn_missing_index_series(
    product_id: &str,
    assumption_set: &str,
    ic: &flexible_engine::product_config::IndexedCreditingConfig,
    series: &HashMap<String, Arc<Vec<f64>>>,
) {
    let mut seen = HashSet::new();
    for st in &ic.strategies {
        if !series.contains_key(&st.index) && seen.insert(st.index.as_str()) {
            tracing::warn!(
                product = %product_id,
                assumption_set = %assumption_set,
                index = %st.index,
                "no [index_returns] series for this index; its segments credit their floor"
            );
        }
    }
}

/// The ladder's index assumptions from a bundle's series (the legacy
/// per-maturity-month map stays empty; the monthly series wins).
fn index_assumptions_from<'a>(series: &HashMap<String, Arc<Vec<f64>>>) -> IndexAssumptions<'a> {
    IndexAssumptions {
        returns_by_index: HashMap::new(),
        monthly_by_index: series.clone(),
    }
}

/// Stage 1 of per-product assumption resolution (REQ-001/002/003/020/022):
/// resolve every product's declared inner-loop bases against the assumption
/// registry, pre-load file-based discount curves, resolve required
/// earned-rate specs, and capture per-product manifest bundle refs.
/// Collect-all: every failing (product, basis) pair is reported, not just the
/// first.
pub(crate) fn resolve_per_product_bases<'a>(
    product_configs: &'a HashMap<String, ProductConfigFile>,
    basis_overrides: &BTreeMap<String, String>,
    projection_date: NaiveDate,
    assumption_registry: &'a ValuationAssumptionRegistry,
    data_dir: &Path,
    recorded_inputs: &mut crate::replay::RecordedInputDependencies,
) -> Result<(PerProductAssumptions<'a>, ProductBundleRefs), Vec<String>> {
    let mut per_product: PerProductAssumptions<'a> = BTreeMap::new();
    let mut bundle_refs: ProductBundleRefs = BTreeMap::new();
    let mut errors: Vec<String> = Vec::new();

    let mut product_ids: Vec<&String> = product_configs.keys().collect();
    product_ids.sort();

    for pid in product_ids {
        let pcfg = &product_configs[pid];
        let mut pb = ProductBases {
            declared: pcfg.inner_loop_bases().collect(),
            valuation_bases: &pcfg.valuation_bases,
            basis_data: HashMap::new(),
            discount_curves: PreloadedDiscountCurves::default(),
            earned_rates: HashMap::new(),
            index_returns: HashMap::new(),
            aux: AuxMortalities::empty(),
        };
        for basis_cfg in &pb.declared {
            let set = resolve_basis_set(&basis_cfg.name, basis_overrides, &pcfg.valuation_bases);
            let Some(bundle) = assumption_registry.resolve_bundle(set, projection_date) else {
                errors.push(format!(
                    "product '{pid}' basis '{}': assumption set '{set}' does not resolve at {}",
                    basis_cfg.name, projection_date
                ));
                continue;
            };
            pb.basis_data.insert(basis_cfg.name.clone(), bundle);
            if let Err(e) = preload_discount_curves(
                &mut pb.discount_curves,
                &basis_cfg.name,
                bundle,
                data_dir,
                recorded_inputs,
            ) {
                errors.push(format!("product '{pid}' basis '{}': {e}", basis_cfg.name));
            }
            // Capture for the run manifest (REQ-111 / REQ-040).
            if let Some(r) = flexible_engine::manifest_inputs::resolved_bundle_ref_from_registry(
                set,
                projection_date,
                assumption_registry,
            ) {
                bundle_refs
                    .entry(pid.clone())
                    .or_default()
                    .insert(basis_cfg.name.clone(), r);
            }
            // spec/iul-indexed-crediting FR-6/FR-7: an IUL product's
            // current-basis inner loop credits its segments on the bundle's
            // series; a guaranteed basis gets none and credits floors.
            if pcfg.indexed_crediting.is_some()
                && matches!(
                    basis_cfg.projection_basis_resolved(),
                    flexible_engine::product_config::InnerLoopBasis::Current
                )
            {
                let series = bundle.index_monthly(INDEX_SERIES_MONTHS);
                pb.index_returns.insert(basis_cfg.name.clone(), series);
            }
            // Earned-rate feature: a recipe that requires an earned rate must
            // have an [earned_rate] section on its basis bundle (no silent
            // fallback).
            if basis_cfg
                .recipe
                .as_ref()
                .is_some_and(|r| r.requires_earned_rate)
            {
                let spec = bundle.earned_rate.clone();
                match validate_earned_rate_requirement(true, &basis_cfg.name, set, spec.as_ref()) {
                    Err(e) => errors.push(format!("product '{pid}': {e}")),
                    Ok(()) => {
                        if let Some(s) = spec {
                            pb.earned_rates.insert(basis_cfg.name.clone(), s);
                        }
                    }
                }
            }
        }
        per_product.insert(pid.clone(), pb);
    }

    if errors.is_empty() {
        Ok((per_product, bundle_refs))
    } else {
        Err(errors)
    }
}

/// Discount-curve preload for one basis (Mode 1b `ConstantCurveFile`, Mode 2
/// `CurvesPerStep`, S1 parametric fits). Hard error on a bad/missing file
/// rather than silently discounting flat.
fn read_and_record_discount_curve(
    curve_file: &str,
    data_dir: &Path,
    recorded_inputs: &mut crate::replay::RecordedInputDependencies,
) -> anyhow::Result<(std::path::PathBuf, Vec<u8>)> {
    let resolved = crate::util::resolve_relative(data_dir, curve_file);
    let bytes = std::fs::read(&resolved)
        .map_err(|e| anyhow::anyhow!("cannot read discount curve file {resolved:?}: {e}"))?;
    let logical_path =
        crate::replay::logical_path_for_input(&resolved, data_dir, "discount_curves");
    let artifact_id = format!("discount_curve:{logical_path}");
    if !recorded_inputs.has_artifact_id(&artifact_id) {
        recorded_inputs.record_logical_bytes(
            artifact_id,
            actuarial_math::common::ArtifactRole::MarketData,
            logical_path,
            &[],
            bytes.clone(),
            "content-addressed copy of discount curve file",
        );
    }
    Ok((resolved, bytes))
}

fn preload_discount_curves(
    curves: &mut PreloadedDiscountCurves,
    basis_name: &str,
    ba: &AssumptionBundle,
    data_dir: &Path,
    recorded_inputs: &mut crate::replay::RecordedInputDependencies,
) -> anyhow::Result<()> {
    match &ba.discount {
        DiscountSpec::ConstantCurveFile { curve_file } => {
            let (resolved, bytes) =
                read_and_record_discount_curve(curve_file, data_dir, recorded_inputs)?;
            let curve = crate::assets::load_spot_curve_from_bytes(&resolved, &bytes)
                .map_err(|e| anyhow::anyhow!("discount curve_file: {e}"))?;
            curves.constant.insert(basis_name.to_string(), curve);
        }
        DiscountSpec::CurvesPerStep { curves_file } => {
            let (resolved, bytes) =
                read_and_record_discount_curve(curves_file, data_dir, recorded_inputs)?;
            let map = crate::assets::load_curves_per_step_from_bytes(&resolved, &bytes)
                .map_err(|e| anyhow::anyhow!("discount curves_file: {e}"))?;
            curves
                .per_step
                .insert(basis_name.to_string(), Arc::new(map));
        }
        // esg-curve-construction S1: Smith-Wilson / NS / NSS resolve to a
        // single SpotCurve at load (same downstream path as ConstantCurveFile).
        DiscountSpec::SmithWilson {
            curve_file,
            ufr,
            last_liquid_point_months,
            convergence_period_months,
            alpha,
        } => {
            let (resolved, bytes) =
                read_and_record_discount_curve(curve_file, data_dir, recorded_inputs)?;
            let curve = crate::assets::load_smith_wilson_curve_from_bytes(
                &resolved,
                &bytes,
                *ufr,
                *last_liquid_point_months,
                *convergence_period_months,
                *alpha,
            )
            .map_err(|e| anyhow::anyhow!("discount smith_wilson curve_file: {e}"))?;
            curves.constant.insert(basis_name.to_string(), curve);
        }
        DiscountSpec::NelsonSiegel { curve_file }
        | DiscountSpec::NelsonSiegelSvensson { curve_file } => {
            let svensson = matches!(&ba.discount, DiscountSpec::NelsonSiegelSvensson { .. });
            let (resolved, bytes) =
                read_and_record_discount_curve(curve_file, data_dir, recorded_inputs)?;
            let curve =
                crate::assets::load_nelson_siegel_curve_from_bytes(&resolved, &bytes, svensson)
                    .map_err(|e| anyhow::anyhow!("discount nelson_siegel curve_file: {e}"))?;
            curves.constant.insert(basis_name.to_string(), curve);
        }
        _ => {}
    }
    Ok(())
}

/// Stage 2 of per-product assumption resolution: attach per-(gender,
/// risk_class) valuation mortalities and recipe-declared aux mortalities
/// (alt-min, prescribed) to each product's bases, using only the mortality
/// variants that product's affinity groups actually contain.
///
/// `strict_mortality` gates REQ-021: the legacy (non-composable) builder
/// consumes these mortalities, so a build failure there fails the run; the
/// composable path carries mortality inside its assembled assumptions and
/// keeps the pre-existing warn-and-skip semantics.
#[expect(clippy::too_many_arguments)]
pub(crate) fn attach_variant_assumptions(
    per_product: &mut PerProductAssumptions<'_>,
    groups: &[AffinityGroup],
    registry: &RateTableRegistry,
    assumption_registry: &ValuationAssumptionRegistry,
    resolver: &mut AssumptionResolver,
    projection_date: NaiveDate,
    credited_rate_override: f64,
    _strict_mortality: bool,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    for (pid, pb) in per_product.iter_mut() {
        // Variants present in THIS product's groups (BTreeMap-deduped for
        // deterministic ordering, mirroring distinct_mortality_variants).
        let variant_map: BTreeMap<MortalityKey, &HashMap<String, String>> = groups
            .iter()
            .filter(|g| g.key.valuation_config_key() == *pid)
            .map(|g| (g.key.mortality_key(), g.product.characteristics()))
            .collect();
        let variants: Vec<(MortalityKey, &HashMap<String, String>)> =
            variant_map.into_iter().collect();
        if variants.is_empty() {
            continue; // product loaded but no contracts reference it
        }

        let declared = pb.declared.clone();
        for basis_cfg in &declared {
            // Aux mortalities (alt-min, prescribed) for recipe-driven dispatch
            // (T-5b.3). Resolution routes through THIS product's
            // `[[valuation_bases]]` entries and shares `resolver`'s mortality
            // cache. Recipes that declare no aux return `Ok(None, None)`; an
            // explicit `Err` indicates a missing/invalid declared aux basis and
            // must fail loudly instead of silently skipping.
            for (mort_key, characteristics) in &variants {
                match resolve_basis_aux_from_recipe_with_resolver(
                    basis_cfg,
                    pb.valuation_bases,
                    projection_date,
                    assumption_registry,
                    resolver,
                    registry,
                    characteristics,
                    credited_rate_override,
                    0.0,
                ) {
                    Ok(aux) => {
                        if let Some(alt_min) = aux.alt_min {
                            pb.aux
                                .alt_min
                                .entry(basis_cfg.name.clone())
                                .or_default()
                                .insert(mort_key.clone(), alt_min);
                        }
                        if let Some(prescribed) = aux.prescribed {
                            pb.aux
                                .prescribed
                                .entry(basis_cfg.name.clone())
                                .or_default()
                                .insert(mort_key.clone(), prescribed);
                        }
                    }
                    Err(e) => {
                        errors.push(format!(
                            "product '{pid}' basis '{}' ({:?}): {e}",
                            basis_cfg.name, mort_key
                        ));
                    }
                }
            }
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(())
}

/// Build the run-scoped inner-loop `ScenarioRegistry` from the configured sources
/// (engine-scenario-registry PR-2/PR-3). Populated **only** with the scenario sets
/// the `recipes` actually reference — the prescribed VM-20 sets (`scenario_12` /
/// `vm20_set_16`) and any general AIRG/CIR named sets (`scenario_set` /
/// `baseline_set` fan-out). Returns `Ok(None)` when no recipe references any set
/// (byte-identical to pre-feature, NFR-001). Returns `Err(msg)` when a recipe
/// references a set with no configured source (REQ-030 — surfaced as a
/// pre-projection validation error).
/// Collect the scenario-derived blends referenced by the active inner-loop bases
/// (derived-assumptions T-012). A `scenario_blend` earned rate yields a
/// `DerivedKey::EarnedRate` blend; a `scenario_blend`/`scenario_composite`
/// discount yields a `DerivedKey::DiscountSpread` blend (the composite stamps
/// only its `spread_leg` — its risk-free leg is read off the curve at
/// consumption). These are stamped onto procured-GOES scenarios at load.
///
/// One blend per `DerivedKey`: if two bases reference the same key with
/// *different* blends they would need different stamps on a shared scenario set,
/// which is rejected.
pub(crate) fn collect_derived_blends(
    inner_earned_rates: &HashMap<String, EarnedRateSpec>,
    inner_discounts: &HashMap<String, &DiscountSpec>,
) -> anyhow::Result<Vec<(DerivedKey, GoesBlend)>> {
    let mut by_key: HashMap<DerivedKey, GoesBlend> = HashMap::new();
    let mut insert = |key: DerivedKey, blend: GoesBlend, basis: &str| -> anyhow::Result<()> {
        if let Some(existing) = by_key.get(&key) {
            if existing != &blend {
                return Err(anyhow::anyhow!(
                    "basis '{basis}' references a {key:?} scenario blend that conflicts with \
                     another basis's blend for the same key; a shared scenario set can carry \
                     only one blend per key"
                ));
            }
        } else {
            by_key.insert(key, blend);
        }
        Ok(())
    };

    for (basis, spec) in inner_earned_rates {
        if let EarnedRateSpec::ScenarioBlend { blend } = spec {
            insert(DerivedKey::EarnedRate, blend.clone(), basis)?;
        }
    }
    for (basis, disc) in inner_discounts {
        match disc {
            DiscountSpec::ScenarioBlend { blend } => {
                insert(DerivedKey::DiscountSpread, blend.clone(), basis)?;
            }
            DiscountSpec::ScenarioComposite { spread_leg, .. } => {
                insert(DerivedKey::DiscountSpread, spread_leg.clone(), basis)?;
            }
            DiscountSpec::ModulatedPath { signal, .. } => {
                insert(DerivedKey::DiscountSpread, signal.clone(), basis)?;
            }
            _ => {}
        }
    }
    Ok(by_key.into_iter().collect())
}

pub(crate) fn build_inner_loop_scenario_registry(
    recipes: &[&ReserveRecipe],
    sources: Option<&InnerLoopScenarioSources>,
    data_dir: &Path,
    derived_blends: &[(DerivedKey, GoesBlend)],
    recorded_inputs: &mut crate::replay::RecordedInputDependencies,
) -> anyhow::Result<Option<ScenarioRegistry>> {
    build_inner_loop_scenario_registry_with_sert_loader(
        recipes,
        sources,
        data_dir,
        derived_blends,
        recorded_inputs,
        crate::scenario_clickhouse::load_dated_sert_from_clickhouse,
    )
}

pub(crate) fn build_inner_loop_scenario_registry_with_sert_loader<F>(
    recipes: &[&ReserveRecipe],
    sources: Option<&InnerLoopScenarioSources>,
    data_dir: &Path,
    derived_blends: &[(DerivedKey, GoesBlend)],
    recorded_inputs: &mut crate::replay::RecordedInputDependencies,
    mut sert_loader: F,
) -> anyhow::Result<Option<ScenarioRegistry>>
where
    F: FnMut(
        &crate::scenario_clickhouse::DatedSertClickhouseConfig,
    ) -> anyhow::Result<
        Option<(
            Vec<GeneratedScenario>,
            actuarial_math::scenario::prescribed_vm20::SertSetSource,
        )>,
    >,
{
    let any_prescribed = recipes.iter().any(|r| recipe_references_prescribed_vm20(r));
    // Union of general scenario-set names referenced across all inner bases.
    let referenced: HashSet<String> = recipes
        .iter()
        .flat_map(|r| r.referenced_scenario_sets())
        .collect();

    // derived-assumptions T-013: a scenario_blend / scenario_composite assumption
    // is only stamped onto procured-GOES (clickhouse) scenarios. If blends were
    // collected but no referenced source is clickhouse, nothing carries the resolved
    // value at consumption — reject at config time rather than silently fall back.
    if !derived_blends.is_empty() {
        let has_goes = sources.is_some_and(|s| {
            s.sets.iter().any(|ns| {
                referenced.contains(&ns.name)
                    && matches!(
                        ns.source,
                        ScenarioSourceKind::Clickhouse { .. } | ScenarioSourceKind::GoesSert { .. }
                    )
            })
        });
        if !has_goes {
            anyhow::bail!(
                "a scenario_blend / scenario_composite assumption is configured but no \
                 referenced procured-GOES (clickhouse) inner-loop scenario source exists to stamp \
                 it; scenario-derived assumptions require a GOES source"
            );
        }
    }

    // Nothing referenced → no registry (byte-identical, NFR-001).
    if !any_prescribed && referenced.is_empty() {
        return Ok(None);
    }

    let mut registry = ScenarioRegistry::new();

    // Prescribed VM-20 sets, gated per recipe on its own references.
    if any_prescribed {
        let path = sources
            .and_then(|s| s.prescribed_vm20.as_deref())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "inner-loop recipe references prescribed VM-20 scenarios (scenario_12 / \
                     vm20_set_16) but inner_loop.inner_loop_scenarios.prescribed_vm20 is not configured"
                )
            })?;
        let resolved = resolve_data_path(path, data_dir);
        let raw_bytes = std::fs::read(&resolved).map_err(|e| {
            anyhow::anyhow!("failed to read prescribed_vm20 {}: {e}", resolved.display())
        })?;
        let text = std::str::from_utf8(&raw_bytes).map_err(|e| {
            anyhow::anyhow!(
                "prescribed_vm20 {} is not valid UTF-8: {e}",
                resolved.display()
            )
        })?;
        let cfg =
            actuarial_math::scenario::prescribed_vm20::parse_config(text, &format!("{resolved:?}"))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        recorded_inputs.record_bytes(
            "inner_loop_prescribed_vm20",
            actuarial_math::common::ArtifactRole::InnerLoopScenario,
            &["inner_loop", "inner_loop_scenarios", "prescribed_vm20"],
            "scenarios",
            resolved,
            raw_bytes,
            "content-addressed copy for inner_loop_prescribed_vm20",
        );
        for recipe in recipes {
            register_prescribed_vm20_sets(&mut registry, recipe, &cfg)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        }
    }

    // General AIRG/CIR/GOES named sets the recipes reference. Register each referenced
    // set once (the prescribed branch may already have registered `vm20_set_16`).
    if let Some(src) = sources {
        for (idx, ns) in src.sets.iter().enumerate() {
            if referenced.contains(&ns.name) && registry.get(&format!("{}_001", ns.name)).is_none()
            {
                let (scenarios, sert_source) = load_named_set(
                    ns,
                    idx,
                    data_dir,
                    derived_blends,
                    recorded_inputs,
                    &mut sert_loader,
                )?;
                registry
                    .register_generated_set(&ns.name, scenarios)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                if let Some(sert_src) = sert_source {
                    registry.register_sert_source(&ns.name, sert_src);
                }
            }
        }
    }

    // Pre-projection validation (REQ-030): every referenced set must now resolve.
    for set in &referenced {
        let resolved = registry.get(&format!("{set}_001")).is_some() || registry.get(set).is_some();
        if !resolved {
            return Err(anyhow::anyhow!(
                "inner-loop recipe references scenario set '{set}' but the run config provides \
                 no source for it (inner_loop.inner_loop_scenarios.sets)"
            ));
        }
    }

    Ok(Some(registry))
}

/// Load the scenarios for one general named set (engine-scenario-registry PR-3),
/// returning an optional [`SertSetSource`] tag when loaded via [`ScenarioSourceKind::GoesSert`].
fn load_named_set<F>(
    ns: &NamedScenarioSource,
    idx: usize,
    data_dir: &Path,
    derived_blends: &[(DerivedKey, GoesBlend)],
    recorded_inputs: &mut crate::replay::RecordedInputDependencies,
    sert_loader: F,
) -> anyhow::Result<(
    Vec<GeneratedScenario>,
    Option<actuarial_math::scenario::prescribed_vm20::SertSetSource>,
)>
where
    F: FnOnce(
        &crate::scenario_clickhouse::DatedSertClickhouseConfig,
    ) -> anyhow::Result<
        Option<(
            Vec<GeneratedScenario>,
            actuarial_math::scenario::prescribed_vm20::SertSetSource,
        )>,
    >,
{
    match &ns.source {
        ScenarioSourceKind::Airg { dir } => {
            let resolved_dir = resolve_data_path(dir, data_dir);
            let cfg = AirgConfig {
                directory: resolved_dir.clone(),
                credit_spread: 0.0,
                tenor_files: AirgConfig::standard_tenor_files(),
                equity_file: None,
                max_scenarios: None,
            };
            let (scenarios, raw_files) =
                AirgReader::load_with_raw_files(&cfg).map_err(|e| anyhow::anyhow!("{e}"))?;
            for (filename, bytes) in raw_files {
                recorded_inputs.record_logical_bytes(
                    format!("inner_loop_set:{}:{filename}", ns.name),
                    actuarial_math::common::ArtifactRole::InnerLoopScenario,
                    format!("inner_loop_sets/{}/{filename}", ns.name),
                    &[],
                    bytes,
                    format!("content-addressed copy for inner_loop_set:{}", ns.name),
                );
            }
            Ok((scenarios, None))
        }
        ScenarioSourceKind::Cir { config } => {
            let resolved_cfg = resolve_data_path(config, data_dir);
            let raw_bytes = std::fs::read(&resolved_cfg).map_err(|e| {
                anyhow::anyhow!(
                    "failed to read CIR scenario config {}: {e}",
                    resolved_cfg.display()
                )
            })?;
            let text = std::str::from_utf8(&raw_bytes).map_err(|e| {
                anyhow::anyhow!(
                    "CIR scenario config {} is not valid UTF-8: {e}",
                    resolved_cfg.display()
                )
            })?;
            let scenarios = actuarial_math::scenario::generator::parse_cir_set(
                text,
                &format!("{resolved_cfg:?}"),
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let idx_s = idx.to_string();
            recorded_inputs.record_bytes(
                format!("inner_loop_set:{}:cir", ns.name),
                actuarial_math::common::ArtifactRole::InnerLoopScenario,
                &[
                    "inner_loop",
                    "inner_loop_scenarios",
                    "sets",
                    &idx_s,
                    "source",
                    "config",
                ],
                "scenarios",
                resolved_cfg,
                raw_bytes,
                format!("content-addressed copy for inner_loop_set:{}:cir", ns.name),
            );
            Ok((scenarios, None))
        }
        // Procured-GOES ClickHouse source: read the table and map rows verbatim
        // into scenarios (goes-scenario-source PR-2). The connection comes from the
        // environment; the registry/dispatch downstream are unchanged.
        ScenarioSourceKind::Clickhouse {
            table,
            filter_column,
            filter_value,
            max_scenarios,
            credit_spread,
            asset_classes,
        } => {
            let cfg = crate::scenario_clickhouse::GoesClickhouseConfig {
                table,
                filter_column: filter_column.as_deref(),
                filter_value: filter_value.as_deref(),
                max_scenarios: *max_scenarios,
                credit_spread: credit_spread.unwrap_or(0.0),
                mapping: crate::scenario_clickhouse::resolve_asset_mapping(asset_classes),
                // Blends referenced by the active bundle's scenario_blend /
                // scenario_composite sections (derived-assumptions T-012),
                // collected in projection.rs. Empty for a plain procured-GOES load.
                blends: derived_blends.to_vec(),
            };
            crate::scenario_clickhouse::load_goes_scenarios_from_clickhouse(&cfg)
                .map(|scenarios| (scenarios, None))
        }
        ScenarioSourceKind::GoesSert { .. } => {
            resolve_goes_sert_with_loader(&ns.source, derived_blends, sert_loader)
                .map(|(scenarios, sert_src)| (scenarios, Some(sert_src)))
        }
    }
}

pub(crate) fn resolve_goes_sert_with_loader<F>(
    source: &ScenarioSourceKind,
    derived_blends: &[(DerivedKey, GoesBlend)],
    loader: F,
) -> anyhow::Result<(
    Vec<GeneratedScenario>,
    actuarial_math::scenario::prescribed_vm20::SertSetSource,
)>
where
    F: FnOnce(
        &crate::scenario_clickhouse::DatedSertClickhouseConfig,
    ) -> anyhow::Result<
        Option<(
            Vec<GeneratedScenario>,
            actuarial_math::scenario::prescribed_vm20::SertSetSource,
        )>,
    >,
{
    use actuarial_math::scenario::prescribed_vm20::{GoesSertConfig, PrescribedVm20Generator};

    let ScenarioSourceKind::GoesSert {
        table,
        valuation_date,
        on_missing_published_set,
        observable_curve,
        projection_months,
        tenors,
        credit_spread,
        asset_classes,
    } = source
    else {
        anyhow::bail!("resolve_goes_sert_with_loader expects ScenarioSourceKind::GoesSert");
    };

    let policy = on_missing_published_set.trim();
    if policy != "generate" && policy != "error" {
        return Err(anyhow::anyhow!(
            "invalid on_missing_published_set '{policy}' on goes_sert source \
             (expected \"generate\" or \"error\")"
        ));
    }

    let spread = credit_spread.unwrap_or(0.0);
    let ch_cfg = crate::scenario_clickhouse::DatedSertClickhouseConfig {
        table,
        valuation_date: *valuation_date,
        credit_spread: spread,
        mapping: crate::scenario_clickhouse::resolve_asset_mapping(asset_classes),
        blends: derived_blends.to_vec(),
    };

    if let Some(published) = loader(&ch_cfg)? {
        return Ok(published);
    }

    if policy == "error" {
        return Err(anyhow::anyhow!(
            "no published GOES SERT set in '{}' within 12 months up to {} \
             (on_missing_published_set = \"error\")",
            if table.is_empty() {
                crate::scenario_clickhouse::DEFAULT_GOES_SERT_TABLE
            } else {
                table.as_str()
            },
            valuation_date
        ));
    }

    if !derived_blends.is_empty() {
        anyhow::bail!(
            "goes_sert fell back to generated SERT scenarios (no published ClickHouse set in the \
             12-month window), which cannot stamp scenario_blend / scenario_composite assumptions"
        );
    }

    let gen_cfg = GoesSertConfig {
        observable_curve: observable_curve.clone(),
        tenors: tenors.clone(),
        projection_months: projection_months.unwrap_or(360),
        credit_spread: spread,
    };
    PrescribedVm20Generator::goes_sert_16(&gen_cfg).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Resolve a config path: absolute paths pass through; relative paths join
/// `data_dir`.
fn resolve_data_path(path: &str, data_dir: &Path) -> PathBuf {
    crate::util::resolve_relative(data_dir, path)
}

/// stochastic-liability-duration REQ-301: the block's local invariants plus
/// the cross-check the config cannot do alone — `max_scenarios` must not
/// exceed the run's inner-loop `num_scenarios`, because the pass consumes a
/// prefix of the scenario set already generated for the reserve and never
/// regenerates. A run with no stochastic inner loop has no set to consume,
/// so the block is rejected rather than left silently inert.
pub(crate) fn check_stochastic_duration(
    cfg: &insurance_core::alm::StochasticDurationConfig,
    inner: Option<&StochasticInnerConfig>,
) -> anyhow::Result<()> {
    const CTX: &str = "reinvestment.dynamic.duration_targeting.stochastic";
    cfg.validate().map_err(|e| anyhow::anyhow!("{CTX}: {e}"))?;
    let Some(inner) = inner else {
        return Err(anyhow::anyhow!(
            "{CTX} requires a stochastic inner-loop config (inner_loop.stochastic): the pass \
             consumes the generated scenario set"
        ));
    };
    if cfg.max_scenarios > inner.num_scenarios {
        return Err(anyhow::anyhow!(
            "{CTX}: max_scenarios ({}) exceeds the inner-loop num_scenarios ({})",
            cfg.max_scenarios,
            inner.num_scenarios
        ));
    }
    Ok(())
}

/// recipe-path-gpvad PR-2 (design D-1, D-4): the `inner_loop.gpvad` block's
/// local invariants plus the cross-checks the config cannot do alone — a
/// basis may have only one scenario source (a `cte` fan-out recipe under a
/// `stochastic` firing is rejected, not resolved silently), a
/// `deterministic_reserve_basis` must be a basis of every product that has an
/// eligible basis, and an outer-firing template must carry a tenor at or
/// bracketing 12 months so the §7.H.4 one-year point can be read.
pub(crate) fn check_gpvad_config(
    cfg: &insurance_core::alm::GpvadReserveConfig,
    inner_configs: &HashMap<String, InnerLoopConfig<'_>>,
    stochastic: Option<&StochasticInnerConfig>,
) -> anyhow::Result<()> {
    use insurance_core::alm::{recipe_gpvad_fan_out_set, recipe_is_gpvad_shaped};
    const CTX: &str = "inner_loop.gpvad";
    cfg.validate().map_err(|e| anyhow::anyhow!("{CTX}: {e}"))?;
    if !cfg.enabled {
        return Ok(());
    }
    // The outer-firing source is opt-in (D-10); without it a stochastic
    // firing is not a second scenario source for a fan-out basis.
    let stochastic = stochastic.filter(|_| cfg.outer_firing);
    for (product_key, config) in inner_configs {
        let mut any_eligible = false;
        for v in &config.valuations {
            let fan_out = v
                .recipe
                .as_ref()
                .and_then(recipe_gpvad_fan_out_set)
                .filter(|_| v.scenario_registry.is_some());
            let shaped = v.recipe.as_ref().is_none_or(recipe_is_gpvad_shaped);
            if let Some(set) = fan_out
                && stochastic.is_some()
            {
                return Err(anyhow::anyhow!(
                    "{CTX}: basis '{}' of product '{product_key}' fans out over scenario_set \
                     '{set}' AND the product fires inner_loop.stochastic — a basis has one \
                     scenario source; drop one (design D-1)",
                    v.basis_name
                ));
            }
            any_eligible |= fan_out.is_some() || (shaped && stochastic.is_some());
        }
        if any_eligible
            && let Some(dr) = cfg.deterministic_reserve_basis.as_deref()
            && !config.valuations.iter().any(|v| v.basis_name == dr)
        {
            return Err(anyhow::anyhow!(
                "{CTX}: deterministic_reserve_basis '{dr}' is not a basis of product \
                 '{product_key}'"
            ));
        }
    }
    if let Some(s) = stochastic {
        let tenors = &s.scenario_template.tenors;
        let has_short = tenors.iter().any(|&t| t <= 12);
        let has_long = tenors.iter().any(|&t| t >= 12);
        if !(has_short && has_long) {
            return Err(anyhow::anyhow!(
                "{CTX}: the stochastic template's tenors {tenors:?} do not bracket 12 months; \
                 the VM-20 §7.H.4 one-year discount point cannot be read (design D-4)"
            ));
        }
    }
    Ok(())
}

/// Build the stochastic inner-loop config from the run config (VUL/VM-21 reserves).
/// Loads the `ScenarioConfig` TOML template referenced by
/// `inner_loop.stochastic.scenario_template_file`. `Ok(None)` when the run
/// declares no stochastic inner loop (deterministic, byte-identical). `Err` when
/// the template is missing or malformed (surfaced as a validation error).
pub(crate) fn build_stochastic_inner_config(
    run_config: &RunConfig,
    data_dir: &Path,
    recorded_inputs: &mut crate::replay::RecordedInputDependencies,
) -> anyhow::Result<Option<StochasticInnerConfig>> {
    let Some(sc) = run_config
        .inner_loop
        .as_ref()
        .and_then(|il| il.stochastic.as_ref())
    else {
        return Ok(None);
    };
    let path = crate::util::resolve_relative(data_dir, &sc.scenario_template_file);
    let raw_bytes = std::fs::read(&path).map_err(|e| {
        anyhow::anyhow!("inner_loop.stochastic: cannot read scenario template {path:?}: {e}")
    })?;
    let text = std::str::from_utf8(&raw_bytes).map_err(|e| {
        anyhow::anyhow!("inner_loop.stochastic: scenario template {path:?} is not valid UTF-8: {e}")
    })?;
    let template =
        actuarial_math::scenario::generator::parse_scenario_config(text, &format!("{path:?}"))
            .map_err(|e| {
                anyhow::anyhow!("inner_loop.stochastic: bad scenario template {path:?}: {e}")
            })?;
    recorded_inputs.record_bytes(
        "inner_loop_scenario_template",
        actuarial_math::common::ArtifactRole::InnerLoopScenario,
        &["inner_loop", "stochastic", "scenario_template_file"],
        "scenarios",
        path,
        raw_bytes,
        "content-addressed copy for inner_loop_scenario_template",
    );
    Ok(Some(StochasticInnerConfig {
        num_scenarios: sc.num_scenarios,
        seed: sc.seed,
        cte_level: sc.cte_level,
        scenario_template: template,
    }))
}

/// VR-6 wiring: give the synthetic (deterministic) outer scenario the CIR
/// factor state the stochastic inner loop needs to fire, tied to the outer
/// economy.
///
/// The ALM stochastic gate requires `MonthlyEconomicData.factor_values` — the
/// outer loop's "current factor state" that seeds inner-loop generation. A
/// `ScenarioRunner` outer loop carries real evolving CIR factors; the plain
/// `run` subcommand's synthetic scenario has none, which left a configured
/// `inner_loop.stochastic` silently on the deterministic path.
///
/// Each month's state is the template's `initial_factors` decomposition
/// scaled so the generator's short rate reproduces that month's outer annual
/// `risk_free_rate` — the inner scenarios at each firing start FROM the outer
/// economy at that month, then mean-revert toward the template's long-term
/// `theta`s (current state → ultimate assumption, the same semantic as the
/// ScenarioRunner path). The short-rate functional depends on the template's
/// curve construction: `Independent` annualizes `exp(Σ factors) − 1`, so the
/// continuous-sum target is `ln(1 + rf)`; `FactorLoadings` reads `r0 + r1`
/// directly. A non-positive template sum or an outer rate the positive-factor
/// CIR state can't represent (rf ≤ 0) falls back to the template verbatim.
/// No stochastic config ⇒ untouched (byte-identical).
pub(crate) fn apply_stochastic_factor_state(
    scenario: &mut EconomicScenario,
    stochastic: Option<&StochasticInnerConfig>,
) {
    use actuarial_math::scenario::config::CurveConstruction;

    let Some(stochastic) = stochastic else { return };
    let template = stochastic.scenario_template.initial_factors;
    let loaded = matches!(
        stochastic.scenario_template.curve_construction,
        CurveConstruction::FactorLoadings { .. }
    );
    let base = if loaded {
        template[0] + template[1]
    } else {
        template[0] + template[1] + template[2]
    };
    for month in &mut scenario.months {
        let target = if loaded {
            month.risk_free_rate
        } else {
            actuarial_math::common::det_math::ln(1.0 + month.risk_free_rate)
        };
        let factors = if base > 0.0 && target > 0.0 {
            let s = target / base;
            [template[0] * s, template[1] * s, template[2] * s]
        } else {
            template
        };
        month.factor_values = Some(factors);
    }
}

/// Build inner loop configs using composable assembled assumptions.
///
/// T-5b.3 (composable path): accepts `aux` for pre-resolved alt-min and prescribed
/// mortalities, mirroring the non-composable `build_inner_loop_configs` fix. Without
/// this, recipes that declare `deficiency.kind = "alt_min_basis"` (e.g., `ul_crvm_basic`)
/// error at dispatch time when invoked via the composable assumption path, producing
/// `ReserveCalculationFailed` diagnostics and leaving `policy_reserve_breakdown` empty.
pub(crate) fn build_inner_loop_configs_composable<'a>(
    groups: &[AffinityGroup],
    per_product: &'a PerProductAssumptions<'a>,
    inner_assembled: &'a HashMap<(String, String), AssembledAssumptions>,
    registry: &'a RateTableRegistry,
    frequency: InnerLoopFrequency,
    // engine-scenario-registry PR-1: optional run-scoped scenario registry for
    // recipes that declare `scenario_set` fan-out (VM-20 SR) or a SET gate. `None`
    // (the default) leaves `InnerLoopValuation.scenario_registry` unset —
    // byte-identical to pre-feature behavior (NFR-001).
    scenario_registry: Option<&'a ScenarioRegistry>,
    // VUL/VM-21 stochastic inner loop. `None` (default) keeps inner loops
    // deterministic — byte-identical. Cloned onto each product's InnerLoopConfig.
    stochastic: Option<&StochasticInnerConfig>,
) -> Result<HashMap<String, InnerLoopConfig<'a>>, Vec<String>> {
    let mut configs = HashMap::new();
    let mut errors: Vec<String> = Vec::new();

    for group in groups {
        let product_key = group.key.product_key();
        let mort_key = group.key.mortality_key();
        // A fixed product has no inner loop in PR-2 of issue #133; the run's
        // validation records `MissingInnerLoopConfig` for it (REQ-305).
        let Some(ul) = group.product.as_universal_life() else {
            continue;
        };
        let vkey = group.key.valuation_config_key();
        let Some(pb) = per_product.get(&vkey) else {
            errors.push(format!(
                "affinity group '{product_key}' (product '{}') has no resolved product \
                 assumptions",
                group.key.product_id
            ));
            continue;
        };

        let guaranteed_coi = match ul
            .resolved_table("coi", ProjectionBasis::Guaranteed)
            .or_else(|| ul.resolved_table("coi", ProjectionBasis::Current))
        {
            Some(name) => match registry.resolve_with_characteristics(name, &ul.characteristics) {
                Ok(t) => Some(t),
                Err(e) => {
                    errors.push(format!(
                        "product '{product_key}': declared guaranteed COI table '{name}' failed to resolve: {e}"
                    ));
                    continue;
                }
            },
            None => registry
                .resolve_with_characteristics("coi", &ul.characteristics)
                .ok(),
        };
        let current_coi = match ul.resolved_table("coi", ProjectionBasis::Current) {
            Some(name) => match registry.resolve_with_characteristics(name, &ul.characteristics) {
                Ok(t) => Some(t),
                Err(e) => {
                    errors.push(format!(
                        "product '{product_key}': declared current COI table '{name}' failed to resolve: {e}"
                    ));
                    continue;
                }
            },
            None => registry
                .resolve_with_characteristics("coi", &ul.characteristics)
                .ok(),
        };

        let mut valuations = Vec::with_capacity(pb.declared.len());
        for basis_cfg in &pb.declared {
            let key = (product_key.clone(), basis_cfg.name.clone());
            let Some(assembled) = inner_assembled.get(&key) else {
                // Backstop: composable resolution failures are collected as
                // validation errors before this builder runs (REQ-020).
                errors.push(format!(
                    "product '{product_key}' basis '{}': no assembled assumptions at build time",
                    basis_cfg.name
                ));
                continue;
            };

            let proj_basis = match basis_cfg.projection_basis_resolved() {
                flexible_engine::product_config::InnerLoopBasis::Guaranteed => {
                    ProjectionBasis::Guaranteed
                }
                flexible_engine::product_config::InnerLoopBasis::Current => {
                    ProjectionBasis::Current
                }
            };

            let mut assumptions = to_flexible_assumptions(assembled, None)
                .with_max_months(assembled.max_months.unwrap_or(360))
                .with_projection_basis(proj_basis);

            // Mode 1b: a pre-loaded ConstantCurveFile curve overrides the
            // (None) discount_source for file-mode bases. Inline ConstantCurve
            // already flows via `to_flexible_assumptions` (assembled.discount_source).
            if let Some(curve) = pb.discount_curves.constant.get(&basis_cfg.name) {
                assumptions =
                    assumptions.with_discount_source(DiscountSource::Curve(curve.clone()));
            }
            // Mode 2: per-valuation-step curve map (selected per firing in the loop).
            if let Some(map) = pb.discount_curves.per_step.get(&basis_cfg.name) {
                assumptions = assumptions.with_discount_curves_per_step(map.clone());
            }

            match proj_basis {
                ProjectionBasis::Guaranteed => {
                    if let Some(coi) = guaranteed_coi {
                        assumptions = assumptions.with_coi_table(coi);
                    }
                }
                ProjectionBasis::Current => {
                    if let Some(coi) = current_coi {
                        assumptions = assumptions.with_coi_table(coi);
                    }
                }
            }
            // Reserves honour no-lapse guarantees (actuary, 2026-09-29): the
            // projections that start from the policy's carried state see the
            // same guarantee tables as the outer march. The outer setup has
            // already warned about a missing schedule, so don't repeat it.
            let mut already_warned = HashSet::from([ul.product_id.clone()]);
            assumptions =
                match with_guarantee_tables(assumptions, ul, registry, &mut already_warned) {
                    Ok(a) => a,
                    Err(e) => {
                        errors.push(format!("affinity group '{product_key}': {e}"));
                        continue;
                    }
                };
            // spec/iul-indexed-crediting FR-6: the ladder's index series
            // (present only for an IUL product's current-basis inner loops).
            if let Some(series) = pb.index_returns.get(&basis_cfg.name) {
                assumptions = assumptions.with_index_assumptions(index_assumptions_from(series));
            }

            // T-5b.3 (composable path) — attach aux assumptions (alt-min, prescribed)
            // when pre-resolved. Composable assumptions cover the outer projection basis;
            // alt-min and prescribed are resolved from the TOML assumption file (same
            // source as the non-composable path) and stored per product. Without this, a
            // recipe declaring `deficiency.kind = "alt_min_basis"` fails at dispatch time.
            let Some(mut valuation) = basis_cfg.to_inner_loop_valuation(assumptions) else {
                tracing::warn!(
                    product = %product_key,
                    basis = %basis_cfg.name,
                    "basis has no resolvable reserve formula; skipped"
                );
                continue;
            };
            // Earned-rate feature: carry the basis's earned-rate spec (same
            // as the non-composable path) for per-firing NAER resolution.
            if let Some(spec) = pb.earned_rates.get(&basis_cfg.name) {
                valuation.assumptions.earned_rate_spec = Some(spec.clone());
            }
            // deficient-premium golden fix (2026-07-15): aux (alt-min /
            // prescribed) assumptions must carry the SAME COI table as the
            // basic basis — the batch path (Phase 9.7, batch.rs) always
            // attached it, but this ALM wiring (T-5b.3) built them bare, so
            // the alt-min REPROJECTION fell back to mortality-derived COI
            // (~10× the table rate), collapsed its fund path, and
            // degenerated the alt-min r-ratio to 1 (GMF ≤ 0 arm) — wildly
            // overstating the deficiency addition once the gate could fire.
            let aux_coi = match proj_basis {
                ProjectionBasis::Guaranteed => guaranteed_coi,
                ProjectionBasis::Current => current_coi,
            };
            if let Some((alt_mort, alt_cr, alt_dr)) = pb
                .aux
                .alt_min
                .get(&basis_cfg.name)
                .and_then(|by_class| by_class.get(&mort_key))
            {
                let mut alt_min_assumptions = FlexibleAssumptions::new(alt_mort, *alt_cr)
                    .with_max_months(360)
                    .with_projection_basis(proj_basis)
                    .with_discount_rate(*alt_dr);
                if let Some(coi) = aux_coi {
                    alt_min_assumptions = alt_min_assumptions.with_coi_table(coi);
                }
                valuation = valuation.with_alt_min_assumptions(alt_min_assumptions);
            }
            if let Some((presc_mort, presc_cr, presc_dr)) = pb
                .aux
                .prescribed
                .get(&basis_cfg.name)
                .and_then(|by_class| by_class.get(&mort_key))
            {
                let mut prescribed_assumptions = FlexibleAssumptions::new(presc_mort, *presc_cr)
                    .with_max_months(360)
                    .with_projection_basis(proj_basis)
                    .with_discount_rate(*presc_dr);
                if let Some(coi) = aux_coi {
                    prescribed_assumptions = prescribed_assumptions.with_coi_table(coi);
                }
                valuation = valuation.with_prescribed_assumptions(prescribed_assumptions);
            }
            // engine-scenario-registry PR-1: bind the run-scoped registry when
            // present (None ⇒ unchanged, NFR-001).
            if let Some(reg) = scenario_registry {
                valuation = valuation.with_scenario_registry(reg);
            }
            valuations.push(valuation);
        }

        if !valuations.is_empty() {
            configs.insert(
                product_key,
                InnerLoopConfig {
                    valuations,
                    frequency: frequency.clone(),
                    stochastic: stochastic.cloned(),
                },
            );
        }
    }

    if errors.is_empty() {
        Ok(configs)
    } else {
        Err(errors)
    }
}

/// Derive the default VA stochastic basis name from `cte_level` (e.g. `0.70` ->
/// `"ag43_cte70"`, `0.95` -> `"ag43_cte95"`) so non-70% runs are never mislabeled
/// as `ag43_cte70` (B9).
pub(crate) fn default_va_stochastic_basis_name(cte_level: f64) -> String {
    let pct = (cte_level * 100.0).round().clamp(0.0, 100.0) as u32;
    format!("ag43_cte{pct}")
}

/// Attach AG 43 / VM-21 stochastic inner-loop configs for Variable Annuity
/// (`DeferredAnnuityTemplate::Variable`) affinity groups (`spec/va-nested-stochastic`, Phase 2).
///
/// Resolves per-basis assumptions from `inner_assembled[(product_key, basis_name)]`
/// when configured (via `basis_overrides` / declared `valuation_bases`), falling
/// back to the group's outer `assembled_assumptions` only when a requested basis
/// has no dedicated assumption set (logging explicitly when inherited; B9).
///
/// No-op when `stochastic` is `None` (preserves 100% bit-identity for all
/// non-stochastic VA runs).
pub(crate) fn attach_va_stochastic_inner_loop_configs<'a>(
    groups: &[AffinityGroup],
    assembled_assumptions: &'a HashMap<String, AssembledAssumptions>,
    inner_assembled: &'a HashMap<(String, String), AssembledAssumptions>,
    requested_bases: &[String],
    frequency: &InnerLoopFrequency,
    stochastic: Option<&StochasticInnerConfig>,
    configs: &mut HashMap<String, InnerLoopConfig<'a>>,
) {
    let Some(stoch) = stochastic else {
        return;
    };
    let basis_names: Vec<String> = if requested_bases.is_empty() {
        vec![default_va_stochastic_basis_name(stoch.cte_level)]
    } else {
        requested_bases.to_vec()
    };

    for group in groups {
        let is_va = group
            .product
            .as_deferred_annuity()
            .is_some_and(|a| a.template.as_variable().is_some());
        if !is_va {
            continue;
        }
        let product_key = group.key.product_key();
        let outer_fallback = assembled_assumptions.get(&product_key);
        let mut valuations: Vec<flexible_engine::InnerLoopValuation<'a>> =
            Vec::with_capacity(basis_names.len());
        for basis_name in &basis_names {
            let assembled = if let Some(per_basis) =
                inner_assembled.get(&(product_key.clone(), basis_name.clone()))
            {
                per_basis
            } else if let Some(outer) = outer_fallback {
                tracing::info!(
                    product = %product_key,
                    basis = %basis_name,
                    "VA stochastic basis has no dedicated basis_override; inheriting outer assumptions"
                );
                outer
            } else {
                continue;
            };
            valuations.push(flexible_engine::InnerLoopValuation {
                basis_name: basis_name.clone(),
                assumptions: to_flexible_assumptions(assembled, None)
                    .with_max_months(assembled.max_months.unwrap_or(360)),
                reserve_fn: Arc::new(|_| 0.0),
                premium_per_payment: None,
                floor_at_zero: true,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            });
        }
        if valuations.is_empty() {
            continue;
        }
        configs.insert(
            product_key,
            InnerLoopConfig {
                valuations,
                frequency: frequency.clone(),
                stochastic: Some(stoch.clone()),
            },
        );
    }
}

// ── Shared multi-product, composable-assumption, and holdings setup ──────────
//
// Shared between `projection.rs` (`run`) and `scenarios.rs` (`run-scenarios` /
// `run-dirsa`) so both paths resolve multiple products, composable company
// expenses, `RunConfig` assumption overrides (`lapse_scale`,
// `mortality_multiplier`, `credited_rate_override`), and `HoldingsFile`
// portfolios identically (#301 / ENG-3).

/// Where the run's `product_mappings` file is: the path as given if absolute,
/// else relative to `data_dir`. Fails loudly when `run_config.product_mappings`
/// is explicitly set to a missing file. When `run_config.product_mappings` is
/// unset, falls back to `<data_dir>/../config/product_mappings.toml` if that
/// file exists.
pub(crate) fn resolve_product_mappings_path(
    run_config: &RunConfig,
    data_dir: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    if let Some(rel) = run_config.product_mappings.as_ref() {
        let resolved = crate::util::resolve_relative(data_dir, rel);
        if !resolved.is_file() {
            anyhow::bail!(
                "Configured product_mappings {} does not exist",
                resolved.display()
            );
        }
        return Ok(Some(resolved));
    }
    Ok(data_dir
        .parent()
        .map(|parent| parent.join("config/product_mappings.toml"))
        .filter(|p| p.is_file()))
}

pub(crate) type LoadedAssumptionRegistry = (
    ValuationAssumptionRegistry,
    flexible_engine::assumptions::registry::LoadedFileBytes,
    flexible_engine::valuation_assumptions::LoadedBundleBytes,
);

/// Load `assumption-components/`, `assumptions/`, and `assumptions-local/` and
/// return the exact open-time bytes read for every component and assumption bundle.
pub(crate) fn load_valuation_assumption_registry_with_bytes(
    data_dir: &Path,
) -> anyhow::Result<LoadedAssumptionRegistry> {
    use flexible_engine::assumptions::ComponentRegistry;

    let assumptions_dir = data_dir.join("assumptions");
    let assumptions_local_dir = data_dir.join("assumptions-local");
    let (components, component_files) =
        ComponentRegistry::from_directory_with_bytes(&data_dir.join("assumption-components"))
            .map_err(|e| anyhow::anyhow!("Failed to load assumption components: {e}"))?;
    let (registry, assumption_files) = ValuationAssumptionRegistry::new()
        .with_components(components)
        .load_from_directories_with_bytes(assumptions_dir, assumptions_local_dir)
        .map_err(|e| anyhow::anyhow!("Failed to load assumptions: {e}"))?;
    Ok((registry, component_files, assumption_files))
}

/// Load all products required by `run_config` (or referenced by `contracts` when
/// `run_config.products` is empty), hydrating UL TOMLs against `method_library`
/// and resolving fixed / deferred-annuity / ISWL / par-WL sections from
/// `product_mappings` into a unified [`ProductCatalog`] (`REQ-101`).
#[cfg(test)]
pub(crate) fn load_run_products(
    run_config: &RunConfig,
    contracts: &[crate::contracts::Contract],
    data_dir: &Path,
    method_library: &flexible_engine::valuation_method::ValuationMethodLibrary,
) -> anyhow::Result<ProductCatalog> {
    use actuarial_math::product::ProductMappingConfig;

    let mut product_files = crate::engine_cache::ProductFileSnapshot::new();
    let products_dir = data_dir.join("products");
    if products_dir.is_dir() {
        for entry in std::fs::read_dir(&products_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "toml") {
                let file_name = entry.file_name().to_string_lossy().to_string();
                let bytes = std::fs::read(&path)?;
                product_files.insert(file_name, (path, bytes));
            }
        }
    }
    let mapping_config = match resolve_product_mappings_path(run_config, data_dir)? {
        Some(path) => Some(ProductMappingConfig::load_from_file(&path).map_err(|e| {
            anyhow::anyhow!("Cannot load product_mappings {}: {e}", path.display())
        })?),
        None => None,
    };
    load_run_products_from_snapshot(
        run_config,
        contracts,
        data_dir,
        &product_files,
        mapping_config.as_ref(),
        method_library,
    )
}

/// Load all products required by `run_config` (or referenced by `contracts` when
/// `run_config.products` is empty) strictly from open-time in-memory snapshots
/// of `products/*.toml` and `product_mappings.toml`.
pub(crate) fn load_run_products_from_snapshot(
    run_config: &RunConfig,
    contracts: &[crate::contracts::Contract],
    data_dir: &Path,
    product_files: &crate::engine_cache::ProductFileSnapshot,
    mapping_sections: Option<&actuarial_math::product::ProductMappingConfig>,
    method_library: &flexible_engine::valuation_method::ValuationMethodLibrary,
) -> anyhow::Result<ProductCatalog> {
    use actuarial_math::fixed::FixedProductTemplate;
    use actuarial_math::policy_month::iswl_template::IswlTemplate;
    use actuarial_math::policy_month::par_wl_template::ParWlTemplate;

    let products_dir = data_dir.join("products");
    let mut catalog = ProductCatalog::default();

    let load_product_toml = |toml_path: &Path,
                             raw_bytes: &[u8]|
     -> anyhow::Result<ProductConfigFile> {
        let raw_str = std::str::from_utf8(raw_bytes)
            .map_err(|e| anyhow::anyhow!("Failed to load product TOML {:?}: {}", toml_path, e))?;
        let mut cfg = ProductConfigFile::from_toml(raw_str)
            .map_err(|e| anyhow::anyhow!("Failed to load product TOML {:?}: {}", toml_path, e))?;
        cfg.hydrate_with_library(method_library).map_err(|e| {
            anyhow::anyhow!(
                "Failed to resolve valuation methods for {:?}: {}",
                toml_path,
                e
            )
        })?;
        Ok(cfg)
    };

    let mut wanted: Vec<String> = if run_config.products.is_empty() {
        let ids: HashSet<&str> = contracts.iter().map(|c| c.product_id.as_str()).collect();
        ids.into_iter().map(str::to_string).collect()
    } else {
        run_config.products.clone()
    };
    wanted.sort();
    wanted.dedup();

    for pid in &wanted {
        let file_name = format!("{pid}.toml");
        if let Some((toml_path, raw_bytes)) = product_files.get(&file_name) {
            if let Some(sec) = mapping_sections.and_then(|c| c.products.get(pid))
                && !sec.kind.is_empty()
                && sec.kind != "universal_life"
            {
                anyhow::bail!(
                    "duplicate product_id '{pid}': declared both as UL TOML {toml_path:?} and \
                     as [products.{pid}] (kind = '{}') in product_mappings",
                    sec.kind
                );
            }
            let p = load_product_toml(toml_path, raw_bytes)?;
            catalog.insert_unique(pid.clone(), ProductDeclaration::UniversalLife(Box::new(p)))?;
            continue;
        }
        let toml_path = products_dir.join(&file_name);
        if mapping_sections.is_none() {
            return Err(anyhow::anyhow!(
                "Product TOML not found: {toml_path:?}, and the run names no \
                 product_mappings file that could declare '{pid}' as a fixed product"
            ));
        }
        let map_bases = |section: &actuarial_math::product::ProductSection| {
            section
                .valuation_bases
                .iter()
                .map(|b| ValuationBasisConfig {
                    name: b.name.clone(),
                    method: None,
                    edition: None,
                    assumption_set: Some(b.assumption_set.clone()),
                    tax_multiplier: None,
                    derived_from: None,
                    company_expense: None,
                    hydrated: false,
                    recipe: None,
                })
                .collect::<Vec<_>>()
        };

        let section = mapping_sections.and_then(|c| c.products.get(pid));
        match section.map(|sec| FixedProductTemplate::from_section(pid, sec)) {
            Some(Ok(Some(template))) => {
                let sec = section.expect("matched Some");
                catalog.insert_unique(
                    pid.clone(),
                    ProductDeclaration::Fixed(FixedProductDecl {
                        template,
                        valuation_bases: map_bases(sec),
                        valuation_rules: sec.valuation_rules.clone(),
                    }),
                )?;
            }
            Some(Err(e)) => return Err(anyhow::anyhow!("fixed product '{pid}': {e}")),
            Some(Ok(None)) | None => {
                match section.map(|sec| {
                    actuarial_math::annuity::DeferredAnnuityTemplate::from_section(pid, sec)
                }) {
                    Some(Ok(Some(template))) => {
                        let sec = section.expect("matched Some");
                        catalog.insert_unique(
                            pid.clone(),
                            ProductDeclaration::DeferredAnnuity(DeferredAnnuityDecl {
                                template,
                                valuation_bases: map_bases(sec),
                                valuation_rules: sec.valuation_rules.clone(),
                            }),
                        )?;
                    }
                    Some(Err(e)) => return Err(anyhow::anyhow!("deferred annuity '{pid}': {e}")),
                    Some(Ok(None)) | None => match section
                        .map(|sec| IswlTemplate::from_section(pid, sec))
                    {
                        Some(Ok(Some(template))) => {
                            let sec = section.expect("matched Some");
                            catalog.insert_unique(
                                pid.clone(),
                                ProductDeclaration::Iswl(IswlProductDecl {
                                    template,
                                    valuation_bases: map_bases(sec),
                                    valuation_rules: sec.valuation_rules.clone(),
                                }),
                            )?;
                        }
                        Some(Err(e)) => return Err(anyhow::anyhow!("ISWL product '{pid}': {e}")),
                        Some(Ok(None)) | None => {
                            match section.map(|sec| ParWlTemplate::from_section(pid, sec)) {
                                Some(Ok(Some(template))) => {
                                    let sec = section.expect("matched Some");
                                    catalog.insert_unique(
                                        pid.clone(),
                                        ProductDeclaration::ParWl(ParWlProductDecl {
                                            template,
                                            valuation_bases: map_bases(sec),
                                            valuation_rules: sec.valuation_rules.clone(),
                                        }),
                                    )?;
                                }
                                Some(Err(e)) => {
                                    return Err(anyhow::anyhow!("par WL product '{pid}': {e}"));
                                }
                                Some(Ok(None)) | None => {
                                    return Err(anyhow::anyhow!(
                                        "Product TOML not found: {toml_path:?}, and \
                                         [products.{pid}] in the product_mappings file is \
                                         not a fixed kind (term_life, whole_life), a \
                                         deferred annuity (variable_annuity, fixed_annuity, rila), \
                                         iswl or par_wl"
                                    ));
                                }
                            }
                        }
                    },
                }
            }
        }
    }

    crate::contracts::validate_database_contract_products(
        &run_config.contract_source,
        contracts,
        |pid| {
            catalog
                .declarations
                .get(pid)
                .and_then(ProductDeclaration::db_contract_kind)
        },
    )?;

    Ok(catalog)
}

/// Apply `RunConfig` outer-loop assumption overrides (`mortality_multiplier`,
/// `credited_rate_override`, `lapse_scale`) into composable `AssembledAssumptions`.
pub(crate) fn apply_outer_assumption_overrides(
    assembled: &mut HashMap<String, AssembledAssumptions>,
    run_config: &RunConfig,
) {
    use flexible_engine::assumptions::resolved::{ResolvedLapse, ResolvedMortality};

    if run_config.mortality_multiplier.is_none()
        && run_config.credited_rate_override.is_none()
        && run_config.lapse_scale.is_none()
    {
        return;
    }

    for a in assembled.values_mut() {
        if let Some(mult) = run_config.mortality_multiplier {
            let scaled = a.mortality.mortality_set.with_overall_factor(mult);
            a.mortality = Arc::new(ResolvedMortality {
                name: a.mortality.name.clone(),
                mortality_set: scaled,
            });
            tracing::info!(
                multiplier = mult,
                "Applying mortality multiplier (composable)"
            );
        }
        if let Some(rate) = run_config.credited_rate_override_decimal() {
            a.credited_rate = rate;
        }
        if let Some(scale) = run_config.lapse_scale
            && let Some(lapse) = a.lapse.as_ref()
            && let Some(baked) = crate::projection::scale_lapse_table(&lapse.lapse_table, scale)
        {
            a.lapse = Some(Arc::new(ResolvedLapse {
                name: lapse.name.clone(),
                lapse_table: baked,
                multiplier: lapse.multiplier * scale,
            }));
            tracing::info!(scale = scale, "Applying lapse scale (composable)");
        }
    }
}

/// Precomputed statutory reserve schedules for fixed, ISWL, and par-WL products.
pub(crate) struct LoadedReserveSchedules {
    pub fixed: HashMap<String, Arc<insurance_core::alm::FixedReserveSchedule>>,
    pub iswl: HashMap<String, Arc<insurance_core::alm::IswlReserveSchedule>>,
    pub par_wl: HashMap<String, Arc<insurance_core::alm::ParWlReserveSchedule>>,
    pub par_wl_spreads: HashMap<String, flexible_engine::assumption_bundle::DividendConfig>,
    pub cross_form_checks: Vec<actuarial_math::common::CrossFormCheckRecord>,
    pub inapplicable_comparisons: Vec<actuarial_math::common::InapplicableComparisonRecord>,
    pub cross_form_violations: Vec<String>,
}

/// Compute statutory reserve schedules for fixed, ISWL, and par-WL groups.
pub(crate) fn build_loaded_reserve_schedules(
    groups: &[AffinityGroup],
    catalog: &ProductCatalog,
    assumption_registry: &ValuationAssumptionRegistry,
    resolver: &mut AssumptionResolver,
    registry: &RateTableRegistry,
    projection_date: NaiveDate,
    writer: &rips::engine::ProgressWriter,
) -> anyhow::Result<LoadedReserveSchedules> {
    use actuarial_math::fixed::{crvm_whole_life_reserves, net_level_premium_reserves};
    use insurance_core::alm::transaction_generator::BOOKED_RESERVE_BASIS;
    use insurance_core::alm::{
        FixedReserveSchedule, IswlReserveSchedule, ParWlReserveSchedule, fixed_reserve_schedule_key,
    };

    let mut fixed_reserve_schedules: HashMap<String, Arc<FixedReserveSchedule>> = HashMap::new();
    let mut iswl_reserve_schedules: HashMap<String, Arc<IswlReserveSchedule>> = HashMap::new();
    let mut cross_form_checks: Vec<actuarial_math::common::CrossFormCheckRecord> = Vec::new();
    let mut inapplicable_comparisons: Vec<actuarial_math::common::InapplicableComparisonRecord> =
        Vec::new();
    let mut cross_form_violations: Vec<String> = Vec::new();
    let mut no_statutory_basis: HashSet<&str> = HashSet::new();

    for group in groups {
        let pid = group.key.product_id.as_str();
        let vkey = group.key.valuation_config_key();
        let (valuation_bases, kind) = match &group.product {
            BlockProduct::Fixed(_) => (catalog.bases_for_key(pid, &vkey), "fixed product"),
            BlockProduct::Iswl(_) => (catalog.bases_for_key(pid, &vkey), "ISWL product"),
            BlockProduct::UniversalLife(_)
            | BlockProduct::DeferredAnnuity(_)
            | BlockProduct::ParWl(_) => continue,
        };
        let Some(basis_cfg) = valuation_bases
            .iter()
            .find(|b| b.name == BOOKED_RESERVE_BASIS)
        else {
            if no_statutory_basis.insert(pid) {
                writer.phase(
                    "loading_data",
                    &format!(
                        "{kind} '{pid}' declares no '{BOOKED_RESERVE_BASIS}' basis; it \
                         carries no reserve"
                    ),
                );
            }
            continue;
        };
        let set = basis_cfg.assumption_set_name();
        let Some(bundle) = assumption_registry.resolve_bundle(set, projection_date) else {
            return Err(anyhow::anyhow!(
                "{kind} '{pid}': '{BOOKED_RESERVE_BASIS}' assumption set '{set}' does not \
                 resolve at {projection_date}"
            ));
        };
        let key = group.key.product_key();
        let mortality = resolver
            .resolve_mortality_set(bundle, group.product.characteristics(), registry)
            .map_err(|e| {
                anyhow::anyhow!("{kind} '{pid}': '{BOOKED_RESERVE_BASIS}' mortality: {e}")
            })?;

        let cohorts: Vec<Option<u32>> = if bundle.mortality.improvement.is_some() {
            let mut years: Vec<u32> = group
                .contracts
                .iter()
                .map(|c| {
                    parse_contract_issue_date(c.policy_id, &c.issue_date, projection_date)
                        .map(issue_year_of)
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            years.sort_unstable();
            years.dedup();
            years.into_iter().map(Some).collect()
        } else {
            vec![None]
        };

        for cohort in cohorts {
            let sched_key = fixed_reserve_schedule_key(&key, cohort);
            let is_new = !fixed_reserve_schedules.contains_key(&sched_key)
                && !iswl_reserve_schedules.contains_key(&sched_key);
            let built = match &group.product {
                BlockProduct::Fixed(fixed) => net_level_premium_reserves(
                    &fixed.spec_for(1.0, 0.0, cohort),
                    &mortality,
                    bundle.discount_rate(),
                )
                .map(|reserves| {
                    fixed_reserve_schedules.insert(
                        fixed_reserve_schedule_key(&key, cohort),
                        Arc::new(FixedReserveSchedule {
                            basis: BOOKED_RESERVE_BASIS.to_string(),
                            reserves,
                        }),
                    );
                }),
                BlockProduct::Iswl(iswl) => crvm_whole_life_reserves(
                    iswl.issue_age,
                    cohort,
                    iswl.template.premium_years,
                    &mortality,
                    bundle.discount_rate(),
                )
                .map(|crvm| {
                    iswl_reserve_schedules.insert(
                        fixed_reserve_schedule_key(&key, cohort),
                        Arc::new(IswlReserveSchedule {
                            basis: BOOKED_RESERVE_BASIS.to_string(),
                            crvm_terminal: crvm.terminal,
                            cash_value_factors: iswl.template.cash_value_factors.clone(),
                        }),
                    );
                }),
                _ => unreachable!("only fixed and ISWL groups reach here"),
            };
            built.map_err(|e| {
                anyhow::anyhow!(
                    "{kind} '{pid}' (issue age {}): reserve schedule: {e}",
                    group.key.issue_age
                )
            })?;
            if is_new {
                match &group.product {
                    BlockProduct::Fixed(fixed) => {
                        match actuarial_math::fixed::verify_net_level_cross_forms(
                            &sched_key,
                            &fixed.spec_for(1.0, 0.0, cohort),
                            &mortality,
                            bundle.discount_rate(),
                            1e-9,
                        ) {
                            Ok(rec) => cross_form_checks.push(rec),
                            Err(err) => cross_form_violations.push(format!("VAL-03: {err}")),
                        }
                    }
                    BlockProduct::Iswl(_) => inapplicable_comparisons.push(
                        actuarial_math::common::InapplicableComparisonRecord {
                            scope: sched_key,
                            comparison: "prospective_vs_retrospective".into(),
                            reason: actuarial_math::common::InapplicableComparisonReason::ModifiedCrvmAllowanceWithoutRetroAsset,
                            explanation: "ISWL CRVM modifies year-1 net premium without booking a separate retrospective expense-allowance asset".into(),
                        },
                    ),
                    _ => {}
                }
            }
        }
    }

    let mut par_wl_reserve_schedules: HashMap<String, Arc<ParWlReserveSchedule>> = HashMap::new();
    let mut par_wl_spreads: HashMap<String, flexible_engine::assumption_bundle::DividendConfig> =
        HashMap::new();

    for group in groups {
        let BlockProduct::ParWl(par) = &group.product else {
            continue;
        };
        let pid = group.key.product_id.as_str();
        let vkey = group.key.valuation_config_key();
        let key = group.key.product_key();
        let ProductDeclaration::ParWl(base_par) = &catalog.declarations[pid] else {
            unreachable!("ParWl group belongs to ParWl declaration");
        };
        let cohort_decl;
        let par_decl = if let Some(cohort_bases) = catalog.cohort_non_ul_bases.get(&vkey) {
            cohort_decl = ParWlProductDecl {
                template: base_par.template.clone(),
                valuation_bases: cohort_bases.clone(),
                valuation_rules: base_par.valuation_rules.clone(),
            };
            &cohort_decl
        } else {
            base_par
        };
        let bases = crate::par_wl_setup::resolve_par_wl_bases(
            pid,
            par_decl,
            &key,
            group.product.characteristics(),
            assumption_registry,
            resolver,
            registry,
            projection_date,
        )?;
        par_wl_spreads.insert(pid.to_string(), bases.spreads);
        let cohorts: Vec<Option<u32>> = if bases.improves() {
            let mut years: Vec<u32> = group
                .contracts
                .iter()
                .map(|c| {
                    parse_contract_issue_date(c.policy_id, &c.issue_date, projection_date)
                        .map(issue_year_of)
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            years.sort_unstable();
            years.dedup();
            years.into_iter().map(Some).collect()
        } else {
            vec![None]
        };
        for cohort in cohorts {
            let sched_key = fixed_reserve_schedule_key(&key, cohort);
            let is_new = !par_wl_reserve_schedules.contains_key(&sched_key);
            let schedule = crate::par_wl_setup::par_wl_schedule(
                &bases,
                par.issue_age,
                cohort,
                par.template.premium_years,
                &par.template.cash_value_factors,
                BOOKED_RESERVE_BASIS,
            )
            .map_err(|e| {
                anyhow::anyhow!(
                    "par WL product '{pid}' (issue age {}): {e}",
                    group.key.issue_age
                )
            })?;
            if is_new {
                inapplicable_comparisons.push(
                    actuarial_math::common::InapplicableComparisonRecord {
                        scope: sched_key.clone(),
                        comparison: "prospective_vs_retrospective".into(),
                        reason: actuarial_math::common::InapplicableComparisonReason::PathDependentDynamicCashFlows,
                        explanation: "participating whole life reserves interact with dynamic dividend scale and PUA/deposit state".into(),
                    },
                );
            }
            par_wl_reserve_schedules.insert(sched_key, Arc::new(schedule));
        }
    }

    if !par_wl_reserve_schedules.is_empty() {
        writer.phase(
            "loading_data",
            &format!(
                "Computed {} par WL reserve schedules and dividend cells",
                par_wl_reserve_schedules.len()
            ),
        );
    }
    if !fixed_reserve_schedules.is_empty() {
        writer.phase(
            "loading_data",
            &format!(
                "Computed {} fixed-product reserve schedules on the '{BOOKED_RESERVE_BASIS}' basis",
                fixed_reserve_schedules.len()
            ),
        );
    }
    if !iswl_reserve_schedules.is_empty() {
        writer.phase(
            "loading_data",
            &format!(
                "Computed {} ISWL CRVM reserve schedules on the '{BOOKED_RESERVE_BASIS}' basis",
                iswl_reserve_schedules.len()
            ),
        );
    }

    cross_form_checks.sort_by(|a, b| a.scope.cmp(&b.scope));
    inapplicable_comparisons
        .sort_by(|a, b| (&a.scope, &a.comparison).cmp(&(&b.scope, &b.comparison)));
    cross_form_violations.sort();

    Ok(LoadedReserveSchedules {
        fixed: fixed_reserve_schedules,
        iswl: iswl_reserve_schedules,
        par_wl: par_wl_reserve_schedules,
        par_wl_spreads,
        cross_form_checks,
        inapplicable_comparisons,
        cross_form_violations,
    })
}

/// Months between `issue_date` and `maturity_date` (positive integer months),
/// used to convert a per-policy `inforce_va.maturity_date` into a 1-indexed
/// contract `maturity_month`.
fn va_maturity_months(issue_date: NaiveDate, maturity_date: NaiveDate) -> Option<u32> {
    let months = (maturity_date.year() - issue_date.year()) * 12
        + (maturity_date.month() as i32 - issue_date.month() as i32);
    if months > 0 {
        Some(months as u32)
    } else {
        None
    }
}

/// Counts of in-force VA contracts where opening rider state was missing or
/// invalid and fell back to a default (audit items C1 & C5).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VaBaseFallbackCounts {
    pub gmdb: usize,
    pub glwb: usize,
    pub gmab: usize,
    pub gmmb: usize,
    pub gmib: usize,
    /// Finite-balance GMWB contracts where `gmwb_balance` was `NULL`/blank and
    /// defaulted to `gwb` instead of silently zeroing the guarantee (C1).
    pub gmwb_balance_null: usize,
    /// Contracts with a maturity-event rider where `maturity_date` was missing
    /// or `<= issue_date` and fell back to `default_term_years * 12` (C1).
    pub maturity_date_defaulted: usize,
    /// Seasoned in-force contracts (`policy_month > 1`) with no original
    /// `annual_premium`, forcing `initial_*_base` to fall back to the
    /// valuation-date guarantee base (C5).
    pub initial_base_from_valuation: usize,
    /// In-force lifetime GLWB contracts with prior withdrawals or already-depleted
    /// AV that lacked an explicit `gmwb_withdrawal_rate` override and fell back
    /// to `gawa_pct_at(attained_age_years)` at the valuation date (#495).
    pub glwb_gawa_rate_defaulted: usize,
}

impl VaBaseFallbackCounts {
    pub(crate) fn base_total(&self) -> usize {
        self.gmdb + self.glwb + self.gmab + self.gmmb + self.gmib
    }

    pub(crate) fn total(&self) -> usize {
        self.base_total()
            + self.gmwb_balance_null
            + self.maturity_date_defaulted
            + self.initial_base_from_valuation
            + self.glwb_gawa_rate_defaulted
    }

    pub(crate) fn add_assign(&mut self, other: Self) {
        self.gmdb += other.gmdb;
        self.glwb += other.glwb;
        self.gmab += other.gmab;
        self.gmmb += other.gmmb;
        self.gmib += other.gmib;
        self.gmwb_balance_null += other.gmwb_balance_null;
        self.maturity_date_defaulted += other.maturity_date_defaulted;
        self.initial_base_from_valuation += other.initial_base_from_valuation;
        self.glwb_gawa_rate_defaulted += other.glwb_gawa_rate_defaulted;
    }
}

/// Seed a Variable Annuity contract's opening `DeferredAnnuityState` and
/// optional opening account value from its separate-account bucket and/or VA
/// in-force detail (from PostgreSQL or CSV).
///
/// Tracks all silent-fallback degradations in [`VaBaseFallbackCounts`] (C1/C5):
/// missing/non-positive rider bases, `NULL` finite `gmwb_balance` (defaulted to
/// `gwb` rather than `0.0`), missing/invalid `maturity_date`, and missing
/// original single premium (`initial_*_base`). Also propagates
/// `cumulative_withdrawals > 0.0` into `has_withdrawn` (C5).
pub(crate) fn seed_va_opening_state(
    v: &actuarial_math::annuity::VaProductTemplate,
    bucket: Option<&(f64, HashMap<flexible_engine::AssetClass, f64>)>,
    va_inforce: Option<crate::contracts::VaInforceDetail>,
    attained_age_years: u32,
    issue_date: NaiveDate,
    original_premium: f64,
    initial_policy_month: u32,
) -> (
    Option<f64>,
    actuarial_math::policy_month::deferred_annuity::DeferredAnnuityState,
    VaBaseFallbackCounts,
) {
    use actuarial_math::policy_month::deferred_annuity::{CreditState, DeferredAnnuityState};
    let is_finite_gmwb = v.glwb.as_ref().is_some_and(|g| g.finite_balance);
    let has_maturity_rider =
        v.gmab.is_some() || v.gmmb.is_some() || v.gmib.is_some() || is_finite_gmwb;
    let mut fallbacks = VaBaseFallbackCounts::default();
    let resolve_base =
        |elected: bool, explicit: Option<f64>, fallback: f64, counter: &mut usize| -> f64 {
            if !elected {
                return 0.0;
            }
            if let Some(val) = explicit.filter(|val| *val > 0.0) {
                val
            } else {
                if fallback > 0.0 {
                    *counter += 1;
                }
                fallback
            }
        };
    // C1: Distinguish `NULL` `gmwb_balance` (default to `gwb` and record fallback)
    // from an explicitly exhausted `Some(0.0)` pool.
    let mut resolve_gmwb_bal = |fallback_gwb: f64| -> f64 {
        if !is_finite_gmwb {
            return 0.0;
        }
        match va_inforce {
            Some(d) => match d.gmwb_balance {
                Some(bal) => bal,
                None => {
                    if fallback_gwb > 0.0 {
                        fallbacks.gmwb_balance_null += 1;
                    }
                    fallback_gwb
                }
            },
            None => fallback_gwb,
        }
    };
    let per_policy_rollup_rate = va_inforce.and_then(|d| d.rollup_rate);
    let per_policy_wb_rate = va_inforce.and_then(|d| d.gmwb_withdrawal_rate);
    // C5: Propagate historical cumulative withdrawals into `has_withdrawn` so
    // `stop_on_withdrawal` roll-ups behave truthfully for seasoned in-force contracts.
    let prior_withdrawn = va_inforce.is_some_and(|d| d.cumulative_withdrawals > 0.0);
    // H1 (#495): When a lifetime GLWB contract already has `prior_withdrawn == true`,
    // seed `gawa_pct`, `gawa`, and `gawa_remaining` from `per_policy_wb_rate` if
    // provided, else from the contract's attained-age band (recording the fallback
    // because the contractual rate was locked at first withdrawal, potentially at
    // a younger age band).
    let seed_prior_lifetime_glwb = |gwb: f64, gawa_rate_fallbacks: &mut usize| -> (f64, f64, f64) {
        if !prior_withdrawn || gwb <= 0.0 {
            return (0.0, 0.0, 0.0);
        }
        let Some(glwb) = &v.glwb else {
            return (0.0, 0.0, 0.0);
        };
        if glwb.finite_balance {
            return (0.0, 0.0, 0.0);
        }
        let pct = if let Some(r) = per_policy_wb_rate.filter(|r| *r > 0.0) {
            r
        } else {
            let defaulted = glwb.gawa_pct_at(attained_age_years);
            if defaulted > 0.0 {
                *gawa_rate_fallbacks += 1;
            }
            defaulted
        };
        if pct > 0.0 {
            let gawa = pct * gwb;
            (pct, gawa, gawa)
        } else {
            (0.0, 0.0, 0.0)
        }
    };
    let (maturity_month, rider_term_months) = match va_inforce
        .and_then(|d| d.maturity_date)
        .and_then(|mat| va_maturity_months(issue_date, mat))
    {
        Some(m) => (Some(m), m),
        None => {
            if has_maturity_rider
                && (va_inforce.is_some_and(|d| d.maturity_date.is_some())
                    || (initial_policy_month > 1 && va_inforce.is_some()))
            {
                fallbacks.maturity_date_defaulted += 1;
            }
            if let Some(g) = &v.gmab {
                let m = g.default_term_years * 12;
                (Some(m), m)
            } else if let Some(g) = &v.gmmb {
                let m = g.default_term_years * 12;
                (Some(m), m)
            } else if let Some(g) = &v.gmib {
                let m = g.default_term_years * 12;
                (Some(m), m)
            } else {
                (None, 0)
            }
        }
    };
    // C5: Seed `initial_*_base` from original issue premium when known so
    // `cap_multiple` caps apply to the original base rather than an already
    // rolled-up valuation-date base. Record fallback when absent on seasoned
    // in-force contracts with elected riders.
    let has_any_rider = v.gmdb.is_some()
        || v.glwb.is_some()
        || v.gmab.is_some()
        || v.gmmb.is_some()
        || v.gmib.is_some();
    if initial_policy_month > 1 && has_any_rider && original_premium <= 0.0 {
        fallbacks.initial_base_from_valuation += 1;
    }
    let init_base_for = |elected: bool, val_base: f64| -> f64 {
        if !elected {
            0.0
        } else if original_premium > 0.0 {
            original_premium
        } else {
            val_base
        }
    };

    match bucket {
        Some((total, alloc)) => {
            let gmdb_base = resolve_base(
                v.gmdb.is_some(),
                va_inforce.map(|d| d.gmdb_base),
                *total,
                &mut fallbacks.gmdb,
            );
            let gwb = resolve_base(
                v.glwb.is_some(),
                va_inforce.map(|d| d.gmwb_base),
                *total,
                &mut fallbacks.glwb,
            );
            let gmab_base = resolve_base(
                v.gmab.is_some(),
                va_inforce.map(|d| d.gmab_base),
                *total,
                &mut fallbacks.gmab,
            );
            let gmmb_base = resolve_base(
                v.gmmb.is_some(),
                va_inforce.map(|d| d.gmmb_base),
                *total,
                &mut fallbacks.gmmb,
            );
            let gmib_base = resolve_base(
                v.gmib.is_some(),
                va_inforce.map(|d| d.gmib_base),
                *total,
                &mut fallbacks.gmib,
            );
            let gmwb_balance = resolve_gmwb_bal(gwb);
            let (gawa_pct, gawa, gawa_remaining) =
                seed_prior_lifetime_glwb(gwb, &mut fallbacks.glwb_gawa_rate_defaulted);
            (
                Some(*total),
                DeferredAnnuityState {
                    account_value: *total,
                    gmdb_base,
                    free_wd_base: *total,
                    free_wd_remaining: v.free_withdrawal_pct * *total,
                    gwb,
                    gmwb_balance,
                    initial_gmdb_base: init_base_for(v.gmdb.is_some(), gmdb_base),
                    initial_gwb_base: init_base_for(v.glwb.is_some(), gwb),
                    per_policy_rollup_rate,
                    per_policy_wb_rate,
                    gmab_base,
                    gmmb_base,
                    gmib_base,
                    initial_gmab_base: init_base_for(v.gmab.is_some(), gmab_base),
                    initial_gmmb_base: init_base_for(v.gmmb.is_some(), gmmb_base),
                    initial_gmib_base: init_base_for(v.gmib.is_some(), gmib_base),
                    maturity_month,
                    rider_term_months,
                    gawa_pct,
                    gawa,
                    gawa_remaining,
                    has_withdrawn: prior_withdrawn,
                    credit: CreditState::SeparateAccount {
                        subaccounts: opening_split(v.rebalancing, &v.options, alloc, *total),
                    },
                    ..Default::default()
                },
                fallbacks,
            )
        }
        None => match va_inforce {
            Some(detail) if detail.contract_value > 0.0 => {
                let total = detail.contract_value;
                let gmdb_base = resolve_base(
                    v.gmdb.is_some(),
                    Some(detail.gmdb_base),
                    total,
                    &mut fallbacks.gmdb,
                );
                let gwb = resolve_base(
                    v.glwb.is_some(),
                    Some(detail.gmwb_base),
                    total,
                    &mut fallbacks.glwb,
                );
                let gmab_base = resolve_base(
                    v.gmab.is_some(),
                    Some(detail.gmab_base),
                    total,
                    &mut fallbacks.gmab,
                );
                let gmmb_base = resolve_base(
                    v.gmmb.is_some(),
                    Some(detail.gmmb_base),
                    total,
                    &mut fallbacks.gmmb,
                );
                let gmib_base = resolve_base(
                    v.gmib.is_some(),
                    Some(detail.gmib_base),
                    total,
                    &mut fallbacks.gmib,
                );
                let gmwb_balance = resolve_gmwb_bal(gwb);
                let (gawa_pct, gawa, gawa_remaining) =
                    seed_prior_lifetime_glwb(gwb, &mut fallbacks.glwb_gawa_rate_defaulted);
                (
                    Some(total),
                    DeferredAnnuityState {
                        account_value: total,
                        gmdb_base,
                        free_wd_base: total,
                        free_wd_remaining: v.free_withdrawal_pct * total,
                        gwb,
                        gmwb_balance,
                        initial_gmdb_base: init_base_for(v.gmdb.is_some(), gmdb_base),
                        initial_gwb_base: init_base_for(v.glwb.is_some(), gwb),
                        per_policy_rollup_rate,
                        per_policy_wb_rate,
                        gmab_base,
                        gmmb_base,
                        gmib_base,
                        initial_gmab_base: init_base_for(v.gmab.is_some(), gmab_base),
                        initial_gmmb_base: init_base_for(v.gmmb.is_some(), gmmb_base),
                        initial_gmib_base: init_base_for(v.gmib.is_some(), gmib_base),
                        maturity_month,
                        rider_term_months,
                        gawa_pct,
                        gawa,
                        gawa_remaining,
                        has_withdrawn: prior_withdrawn,
                        credit: CreditState::SeparateAccount {
                            subaccounts: opening_split(
                                v.rebalancing,
                                &v.options,
                                &v.default_allocation,
                                total,
                            ),
                        },
                        ..Default::default()
                    },
                    fallbacks,
                )
            }
            Some(detail) => {
                // Already-depleted (or already-exhausted) in-force VA contract:
                // initialize GLWB/GMWB payout stream if a guarantee remains.
                let gmdb_base = resolve_base(
                    v.gmdb.is_some(),
                    Some(detail.gmdb_base),
                    0.0,
                    &mut fallbacks.gmdb,
                );
                let gwb = resolve_base(
                    v.glwb.is_some(),
                    Some(detail.gmwb_base),
                    0.0,
                    &mut fallbacks.glwb,
                );
                let gmab_base = resolve_base(
                    v.gmab.is_some(),
                    Some(detail.gmab_base),
                    0.0,
                    &mut fallbacks.gmab,
                );
                let gmmb_base = resolve_base(
                    v.gmmb.is_some(),
                    Some(detail.gmmb_base),
                    0.0,
                    &mut fallbacks.gmmb,
                );
                let gmib_base = resolve_base(
                    v.gmib.is_some(),
                    Some(detail.gmib_base),
                    0.0,
                    &mut fallbacks.gmib,
                );
                let gmwb_balance = resolve_gmwb_bal(gwb);
                let (depleted, has_withdrawn, gawa_pct, gawa) = match &v.glwb {
                    Some(glwb) if glwb.finite_balance && gmwb_balance > 1e-3 && gwb > 0.0 => {
                        let pct = per_policy_wb_rate
                            .filter(|r| *r > 0.0)
                            .unwrap_or_else(|| glwb.gawa_pct_at(attained_age_years));
                        (true, true, pct, pct * gwb)
                    }
                    Some(glwb) if !glwb.finite_balance && gwb > 0.0 => {
                        let pct = if let Some(r) = per_policy_wb_rate.filter(|r| *r > 0.0) {
                            r
                        } else {
                            let defaulted = glwb.gawa_pct_at(attained_age_years);
                            if defaulted > 0.0 {
                                fallbacks.glwb_gawa_rate_defaulted += 1;
                            }
                            defaulted
                        };
                        (true, true, pct, pct * gwb)
                    }
                    _ => (
                        detail.gmdb_base <= 0.0
                            && detail.gmab_base <= 0.0
                            && detail.gmmb_base <= 0.0
                            && detail.gmib_base <= 0.0,
                        prior_withdrawn,
                        0.0,
                        0.0,
                    ),
                };
                (
                    Some(0.0),
                    DeferredAnnuityState {
                        account_value: 0.0,
                        gmdb_base,
                        gwb,
                        gmwb_balance,
                        initial_gmdb_base: init_base_for(v.gmdb.is_some(), gmdb_base),
                        initial_gwb_base: init_base_for(v.glwb.is_some(), gwb),
                        per_policy_rollup_rate,
                        per_policy_wb_rate,
                        gmab_base,
                        gmmb_base,
                        gmib_base,
                        initial_gmab_base: init_base_for(v.gmab.is_some(), gmab_base),
                        initial_gmmb_base: init_base_for(v.gmmb.is_some(), gmmb_base),
                        initial_gmib_base: init_base_for(v.gmib.is_some(), gmib_base),
                        maturity_month,
                        rider_term_months,
                        gawa_pct,
                        gawa,
                        gawa_remaining: gawa,
                        has_withdrawn,
                        depleted,
                        credit: CreditState::SeparateAccount {
                            subaccounts: opening_split(
                                v.rebalancing,
                                &v.options,
                                &v.default_allocation,
                                0.0,
                            ),
                        },
                        ..Default::default()
                    },
                    fallbacks,
                )
            }
            None => (
                None,
                DeferredAnnuityState {
                    maturity_month,
                    rider_term_months,
                    credit: CreditState::SeparateAccount {
                        subaccounts: opening_split(
                            v.rebalancing,
                            &v.options,
                            &v.default_allocation,
                            0.0,
                        ),
                    },
                    ..Default::default()
                },
                fallbacks,
            ),
        },
    }
}

/// Opening per-subaccount split for a VA policy (`spec/separate-account-rebalancing` D-5).
pub(crate) fn opening_split(
    cadence: actuarial_math::annuity::RebalancingCadence,
    options: &[actuarial_math::annuity::SeparateAccountOption],
    allocation: &HashMap<actuarial_math::scenario::AssetClass, f64>,
    total: f64,
) -> Vec<f64> {
    use actuarial_math::annuity::RebalancingCadence as C;
    if cadence == C::Monthly {
        return Vec::new();
    }
    options
        .iter()
        .map(|o| allocation.get(&o.class).copied().unwrap_or(0.0) * total)
        .collect()
}

/// Build `AlmSetup` from composable `AssembledAssumptions` (carrying projected
/// company expenses via `to_flexible_assumptions` and supporting fixed, VA,
/// ISWL, par-WL, and UL products). Returns `(AlmSetup, admin_mismatches)`.
#[expect(clippy::too_many_arguments)]
pub(crate) fn build_alm_setup_composable<'a>(
    groups: &[AffinityGroup],
    assembled_assumptions: &'a HashMap<String, AssembledAssumptions>,
    per_outer: &PerProductOuter,
    registry: &'a RateTableRegistry,
    run_config: &RunConfig,
    bucket_map: &HashMap<u64, BucketedAccountValue>,
    vul_alloc_map: &VulAllocMap,
    withdrawals: &crate::fixed_annuity_setup::Withdrawals,
    par_wl_reserve_schedules: &HashMap<String, Arc<insurance_core::alm::ParWlReserveSchedule>>,
    par_wl_spreads: &HashMap<String, flexible_engine::assumption_bundle::DividendConfig>,
) -> anyhow::Result<(AlmSetup<'a>, Vec<String>)> {
    use insurance_core::alm::{ContractState, par_wl_opening_liabilities};

    let mut products = HashMap::new();
    let mut assumptions_by_product = HashMap::new();
    let mut blocks: Vec<BlockState> = Vec::new();
    let mut block_index: HashMap<String, usize> = HashMap::new();
    let mut admin_mismatches: Vec<String> = Vec::new();
    let mut warned_schedules = HashSet::new();
    let mut va_base_fallbacks: std::collections::BTreeMap<
        String,
        (VaBaseFallbackCounts, Vec<u64>),
    > = std::collections::BTreeMap::new();
    let mut rila_term_index_fallbacks: usize = 0;
    let mut rila_ag54_mvr_fallbacks: usize = 0;

    for group in groups {
        let product_key = group.key.product_key();
        let assembled = &assembled_assumptions[&product_key];

        let Some(ul) = group.product.as_universal_life() else {
            let mut fa = to_flexible_assumptions(assembled, None)
                .with_projection_basis(ProjectionBasis::Current);
            let annuity = group.product.as_deferred_annuity();
            let va = annuity.and_then(|a| a.template.as_variable());
            if annuity.is_some() {
                fa = fa.with_withdrawal_utilization(
                    per_outer
                        .get(&group.key.product_id)
                        .map_or(0.0, |po| po.withdrawal_utilization),
                );
            }
            if let BlockProduct::ParWl(_) = &group.product {
                let e = fa.expenses.ok_or_else(|| {
                    anyhow::anyhow!(
                        "par WL product '{}': the projection basis states no [expenses]; \
                         the dividend's expense component needs the actual expense",
                        group.key.product_id
                    )
                })?;
                crate::par_wl_setup::check_inflation(&group.key.product_id, "projection basis", e)?;
            }
            let product = group.product.clone().with_loan_utilization(
                per_outer
                    .get(&group.key.product_id)
                    .map_or(0.0, |po| po.loan_utilization),
            );
            products.insert(product_key.clone(), Arc::new(product));
            assumptions_by_product.insert(product_key.clone(), fa);

            let fixed = annuity.and_then(|a| a.template.as_fixed().map(|t| (t, a.spec())));
            let rila = annuity.and_then(|a| a.template.as_rila().map(|t| (t, a.spec())));
            let policies: anyhow::Result<Vec<PolicyStateEntry>> = group
                .contracts
                .iter()
                .map(|cref| {
                    let mut state =
                        PolicyState::with_details(0.0, cref.face_amount, group.key.issue_age);
                    let issue_date = parse_contract_issue_date(
                        cref.policy_id,
                        &cref.issue_date,
                        run_config.projection_date,
                    )?;
                    state.issue_year = Some(issue_year_of(issue_date));
                    let (initial_policy_month, initial_attained_age_months) =
                        initial_aging(issue_date, run_config.projection_date, group.key.issue_age);
                    state.policy_month = initial_policy_month;
                    state.attained_age_months = initial_attained_age_months;
                    let mut va_state = None;
                    let vul_returns = va.map(|v| {
                        let (opening_av, opened, fb) = seed_va_opening_state(
                            v,
                            vul_alloc_map.get(&cref.policy_id),
                            cref.va_inforce,
                            initial_attained_age_months / 12,
                            issue_date,
                            cref.annual_premium,
                            initial_policy_month,
                        );
                        if fb.total() > 0 {
                            let entry = va_base_fallbacks
                                .entry(group.key.product_id.clone())
                                .or_default();
                            entry.0.add_assign(fb);
                            if entry.1.len() < 5 {
                                entry.1.push(cref.policy_id);
                            }
                        }
                        if let Some(total) = opening_av {
                            state.account_value = total;
                            state.cumulative_premiums = 0.0;
                            state.tax_basis = 0.0;
                        }
                        va_state = Some(opened);
                        flexible_engine::VulReturnAssumption::Deterministic {
                            allocations: v.default_allocation.clone(),
                            returns: v.gross_returns_by_class(),
                        }
                    });
                    if let Some((template, spec)) = &fixed {
                        if vul_alloc_map.contains_key(&cref.policy_id) {
                            return Err(anyhow::anyhow!(
                                "policy {}: fixed annuity '{}' carries a SeparateAccount \
                                 bucket; a fixed annuity has no separate account",
                                cref.policy_id,
                                group.key.product_id
                            ));
                        }
                        let opened = crate::fixed_annuity_setup::opening(
                            template,
                            spec,
                            &crate::fixed_annuity_setup::Policy {
                                policy_id: cref.policy_id,
                                premium: cref.annual_premium,
                                issue_date,
                                policy_month: initial_policy_month,
                                account_value: bucket_map
                                    .get(&cref.policy_id)
                                    .map(|b| b.total_value()),
                                columns: cref.fixed_annuity.as_ref(),
                                withdrawals: withdrawals
                                    .get(&cref.policy_id)
                                    .map_or(&[], Vec::as_slice),
                            },
                            run_config.projection_date,
                        )?;
                        if opened.state.account_value > 0.0 {
                            state.account_value = opened.state.account_value;
                            state.cumulative_premiums = 0.0;
                            state.tax_basis = 0.0;
                        }
                        admin_mismatches.extend(opened.mismatches);
                        va_state = Some(opened.state);
                    }
                    if let Some((_template, spec)) = &rila {
                        if vul_alloc_map.contains_key(&cref.policy_id) {
                            return Err(anyhow::anyhow!(
                                "policy {}: RILA '{}' carries a SeparateAccount bucket; \
                                 a RILA has no separate account",
                                cref.policy_id,
                                group.key.product_id
                            ));
                        }
                        use actuarial_math::annuity::Crediting;
                        use actuarial_math::policy_month::deferred_annuity::{
                            CreditState, DeferredAnnuityState, mgsv_after,
                        };
                        let mut opened = DeferredAnnuityState {
                            credit: CreditState::new_business(spec),
                            ..Default::default()
                        };
                        if let Some(av) = bucket_map.get(&cref.policy_id).map(|b| b.total_value())
                            && av > 0.0
                        {
                            opened.account_value = av;
                            opened.free_wd_base = av;
                            opened.free_wd_remaining = spec.free_withdrawal_pct * av;
                            let orig_prem = if cref.annual_premium > 0.0 {
                                cref.annual_premium
                            } else {
                                av
                            };
                            if let CreditState::IndexLinked {
                                term_start_av,
                                term_start_level,
                                current_index_level,
                                term_elapsed_months,
                                term_index,
                                initial_beta,
                                term_start_mvr,
                                rop_base,
                                nonforfeiture_rate_monthly,
                            } = &mut opened.credit
                            {
                                *term_start_av = av;
                                if let Crediting::IndexLinked(r) = &spec.crediting {
                                    if r.rop_death && spec.issue_age <= r.rop_max_age {
                                        *rop_base = orig_prem;
                                    }
                                    if initial_policy_month > 1 {
                                        // C5/C7: Preserve mid-term elapsed months and term index
                                        // for seasoned in-force RILAs instead of restarting term 0.
                                        let prior_months = initial_policy_month - 1;
                                        let tm = r.term_months().max(1);
                                        *term_index = prior_months / tm;
                                        *term_elapsed_months = prior_months % tm;
                                        let ri = cref.rila_inforce;
                                        if let Some(lvl) = ri.and_then(|d| d.term_start_level)
                                            && lvl > 0.0
                                        {
                                            *term_start_level = lvl;
                                        }
                                        if let Some(cur) = ri.and_then(|d| d.current_index_level)
                                            && cur > 0.0
                                        {
                                            *current_index_level = cur;
                                        }
                                        if *term_elapsed_months > 0
                                            && !(ri
                                                .and_then(|d| d.term_start_level)
                                                .is_some_and(|v| v > 0.0)
                                                && ri
                                                    .and_then(|d| d.current_index_level)
                                                    .is_some_and(|v| v > 0.0))
                                        {
                                            rila_term_index_fallbacks += 1;
                                        }
                                        if let Some(ag54) = r.ag54 {
                                            if let Some(mvr0) = ri.and_then(|d| d.term_start_mvr) {
                                                *term_start_mvr = Some(mvr0);
                                                let (beta, _) =
                                                    actuarial_math::annuity::rila::derivative_proxy(
                                                        r.strategy,
                                                        *term_start_level,
                                                        *term_start_level,
                                                        f64::from(r.term_years),
                                                        actuarial_math::annuity::rila::Ag54Params {
                                                            mvr: mvr0,
                                                            ..ag54
                                                        },
                                                    );
                                                *initial_beta = beta;
                                            } else if *term_elapsed_months > 0 {
                                                rila_ag54_mvr_fallbacks += 1;
                                            }
                                        }
                                    }
                                    if spec.floor.is_some()
                                        && r.ag54.is_none()
                                        && initial_policy_month > 1
                                    {
                                        opened.mgsv = mgsv_after(
                                            orig_prem,
                                            *nonforfeiture_rate_monthly,
                                            initial_policy_month - 1,
                                            &[],
                                        );
                                    }
                                }
                            }
                            state.account_value = av;
                            state.cumulative_premiums = 0.0;
                            state.tax_basis = 0.0;
                        }
                        va_state = Some(opened);
                    }
                    if let Some(inf) = cref.inforce {
                        state.inforce = inf;
                    }
                    Ok(PolicyStateEntry {
                        policy_id: cref.policy_id.to_string(),
                        state,
                        product_key: product_key.clone(),
                        product_id: group.key.product_id.clone(),
                        overrides: PolicyOverrides {
                            face_amount: cref.face_amount,
                            annual_premium: cref.annual_premium,
                            premium_mode: cref.premium_mode,
                            minimum_monthly_premium: cref.minimum_monthly_premium,
                        },
                        issue_date,
                        vul_returns,
                        contract: match va_state {
                            Some(state) => ContractState::DeferredAnnuity { state },
                            None => crate::affinity::opening_contract(&group.product, cref),
                        },
                    })
                })
                .collect();

            add_group_to_block(
                &mut blocks,
                &mut block_index,
                group.block_id.clone(),
                policies?,
                None,
            );
            continue;
        };

        let coi_table = match ul.resolved_table("coi", ProjectionBasis::Current) {
            Some(name) => Some(
                registry
                    .resolve_with_characteristics(name, &ul.characteristics)
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "product '{product_key}': declared COI table '{name}' failed to resolve: {e}"
                        )
                    })?,
            ),
            None => registry
                .resolve_with_characteristics("coi", &ul.characteristics)
                .ok(),
        };

        let mut fa = to_flexible_assumptions(assembled, coi_table)
            .with_projection_basis(ProjectionBasis::Current);

        if ul.tax_qualification.is_some() {
            if let Some(name) = ul.resolved_table("cvat_nsp", ProjectionBasis::Current) {
                let table = registry.resolve_single(name).map_err(|e| {
                    anyhow::anyhow!(
                        "product '{product_key}': declared §7702 cvat_nsp table '{name}' failed to resolve: {e}"
                    )
                })?;
                fa = fa.with_cvat_nsp_table(table);
            }
            if let Some(name) = ul.resolved_table("gpt_gsp", ProjectionBasis::Current) {
                let table = registry.resolve_single(name).map_err(|e| {
                    anyhow::anyhow!(
                        "product '{product_key}': declared §7702 gpt_gsp table '{name}' failed to resolve: {e}"
                    )
                })?;
                fa = fa.with_gpt_gsp_table(table);
            }
            if let Some(name) = ul.resolved_table("gpt_glp", ProjectionBasis::Current) {
                let table = registry.resolve_single(name).map_err(|e| {
                    anyhow::anyhow!(
                        "product '{product_key}': declared §7702 gpt_glp table '{name}' failed to resolve: {e}"
                    )
                })?;
                fa = fa.with_gpt_glp_table(table);
            }
        }

        let fa = with_guarantee_tables(fa, ul, registry, &mut warned_schedules)?;

        products.insert(product_key.clone(), Arc::new(group.product.clone()));
        let mmp_table = fa.basic_nlg_mmp_table;
        let nlg_schedule = fa.nlg_schedule;
        for cref in &group.contracts {
            basic_guarantee_state(ul, cref, mmp_table, 1)?;
        }
        assumptions_by_product.insert(product_key.clone(), fa);

        let policies: anyhow::Result<Vec<PolicyStateEntry>> = group
            .contracts
            .iter()
            .map(|cref| {
                let annual_premium = if cref.annual_premium > 0.0 {
                    cref.annual_premium
                } else {
                    cref.face_amount * run_config.premium_factor
                };
                let premium_mode = cref.premium_mode.unwrap_or(ul.premium_mode).max(1);
                let monthly_premium = annual_premium / premium_mode as f64;

                let mut state = if let Some((total, _alloc)) = vul_alloc_map.get(&cref.policy_id) {
                    PolicyState::with_details(*total, cref.face_amount, group.key.issue_age)
                } else if let Some(buckets) = bucket_map.get(&cref.policy_id) {
                    let mut s = PolicyState::with_buckets(
                        monthly_premium,
                        cref.face_amount,
                        group.key.issue_age,
                        buckets.clone(),
                    );
                    s.cumulative_premiums = 0.0;
                    s.tax_basis = 0.0;
                    s.nlg_accumulated_value = 0.0;
                    if let Some(ic) = ul.indexed_crediting.as_ref()
                        && let Some(b) = s.buckets.as_mut()
                    {
                        b.set_strategies(&ic.strategies);
                    }
                    s
                } else if let Some(ic) = ul.indexed_crediting.as_ref() {
                    PolicyState::with_buckets(
                        0.0,
                        cref.face_amount,
                        group.key.issue_age,
                        BucketedAccountValue::for_product(
                            ic.holding_rate_annual,
                            ic.charge_strategy.clone(),
                            &ic.strategies,
                            0.0,
                        ),
                    )
                } else {
                    PolicyState::with_details(0.0, cref.face_amount, group.key.issue_age)
                };

                if state.buckets.is_none()
                    && run_config.new_money_crediting.contains_key(&group.block_id)
                {
                    use flexible_engine::fund_bucket::{
                        BucketVariant, ChargeDeductionStrategy, FixedHoldingBucket,
                    };
                    let mut bav = BucketedAccountValue::new(ChargeDeductionStrategy::ProRata);
                    bav.add_bucket(BucketVariant::FixedHolding(FixedHoldingBucket {
                        value: state.account_value,
                        credited_rate_annual: 0.0,
                    }));
                    state.buckets = Some(bav);
                }

                state.loan_state = crate::affinity::ul_opening_loan(cref, ul, state.account_value);

                if ul.tax_qualification.is_some() {
                    use flexible_engine::tax7702::TaxQualificationState;
                    state.tax_qualification_state = Some(TaxQualificationState::new());
                }

                let issue_date = parse_contract_issue_date(
                    cref.policy_id,
                    &cref.issue_date,
                    run_config.projection_date,
                )?;
                state.issue_year = Some(issue_year_of(issue_date));

                let (initial_policy_month, initial_attained_age_months) =
                    initial_aging(issue_date, run_config.projection_date, group.key.issue_age);
                state.policy_month = initial_policy_month;
                state.attained_age_months = initial_attained_age_months;
                state.basic_nlg = basic_guarantee_state(ul, cref, mmp_table, state.policy_month)
                    .expect("validated before the policies were built");
                engage_enhanced_guarantee(ul, &mut state, nlg_schedule);

                if issue_date < run_config.projection_date
                    && !bucket_map.contains_key(&cref.policy_id)
                    && !vul_alloc_map.contains_key(&cref.policy_id)
                {
                    tracing::warn!(
                        target: "inforce",
                        policy_id = cref.policy_id,
                        "inforce policy has no fund-bucket row; opening AV is the \
                         zero new-business seed. Provide a buckets_file entry \
                         (plain UL = a single FixedAccount bucket)."
                    );
                }

                let vul_returns = vul_alloc_map.get(&cref.policy_id).map(|(_total, alloc)| {
                    flexible_engine::VulReturnAssumption::Deterministic {
                        allocations: alloc.clone(),
                        returns: ul.net_returns_by_class(),
                    }
                });

                if let Some(inf) = cref.inforce {
                    state.inforce = inf;
                }
                Ok(PolicyStateEntry {
                    policy_id: cref.policy_id.to_string(),
                    state,
                    product_key: product_key.clone(),
                    product_id: group.key.product_id.clone(),
                    overrides: PolicyOverrides {
                        face_amount: cref.face_amount,
                        annual_premium,
                        premium_mode: cref.premium_mode,
                        minimum_monthly_premium: cref.minimum_monthly_premium,
                    },
                    issue_date,
                    vul_returns,
                    contract: ContractState::None,
                })
            })
            .collect();

        add_group_to_block(
            &mut blocks,
            &mut block_index,
            group.block_id.clone(),
            policies?,
            Some(assembled.credited_rate),
        );
    }

    let mut setup_degradations = std::collections::BTreeMap::new();
    let mut total_va_base_fallbacks: usize = 0;
    let mut total_va_gmwb_bal_null: usize = 0;
    let mut total_va_maturity_defaulted: usize = 0;
    let mut total_va_initial_base_defaulted: usize = 0;
    let mut total_va_glwb_gawa_rate_defaulted: usize = 0;
    for (product_id, (counts, sample_ids)) in &va_base_fallbacks {
        total_va_base_fallbacks += counts.base_total();
        total_va_gmwb_bal_null += counts.gmwb_balance_null;
        total_va_maturity_defaulted += counts.maturity_date_defaulted;
        total_va_initial_base_defaulted += counts.initial_base_from_valuation;
        total_va_glwb_gawa_rate_defaulted += counts.glwb_gawa_rate_defaulted;
        tracing::warn!(
            target: "inforce",
            product_id = %product_id,
            gmdb_fallbacks = counts.gmdb,
            glwb_fallbacks = counts.glwb,
            gmab_fallbacks = counts.gmab,
            gmmb_fallbacks = counts.gmmb,
            gmib_fallbacks = counts.gmib,
            gmwb_balance_null_fallbacks = counts.gmwb_balance_null,
            maturity_date_defaulted = counts.maturity_date_defaulted,
            initial_base_defaulted = counts.initial_base_from_valuation,
            glwb_gawa_rate_defaulted = counts.glwb_gawa_rate_defaulted,
            sample_policy_ids = ?sample_ids,
            "VA in-force contracts had missing or invalid rider opening fields and fell back to defaults"
        );
    }
    if total_va_base_fallbacks > 0 {
        setup_degradations.insert(
            "va_guarantee_base_defaulted".to_string(),
            total_va_base_fallbacks,
        );
    }
    if total_va_gmwb_bal_null > 0 {
        setup_degradations.insert(
            "va_gmwb_balance_defaulted".to_string(),
            total_va_gmwb_bal_null,
        );
    }
    if total_va_maturity_defaulted > 0 {
        setup_degradations.insert(
            "va_maturity_date_defaulted".to_string(),
            total_va_maturity_defaulted,
        );
    }
    if total_va_initial_base_defaulted > 0 {
        setup_degradations.insert(
            "va_initial_base_defaulted".to_string(),
            total_va_initial_base_defaulted,
        );
    }
    if total_va_glwb_gawa_rate_defaulted > 0 {
        setup_degradations.insert(
            "va_glwb_gawa_rate_defaulted".to_string(),
            total_va_glwb_gawa_rate_defaulted,
        );
    }
    if rila_term_index_fallbacks > 0 {
        tracing::warn!(
            target: "inforce",
            count = rila_term_index_fallbacks,
            "mid-term in-force RILA contracts lacked rila_term_start_level/rila_current_index_level; defaulted to 100.0"
        );
        setup_degradations.insert(
            "rila_inforce_term_index_defaulted".to_string(),
            rila_term_index_fallbacks,
        );
    }
    if rila_ag54_mvr_fallbacks > 0 {
        tracing::warn!(
            target: "inforce",
            count = rila_ag54_mvr_fallbacks,
            "mid-term in-force AG 54 RILA contracts lacked rila_term_start_mvr; defaulted to product ag54.mvr"
        );
        setup_degradations.insert(
            "rila_ag54_term_start_mvr_defaulted".to_string(),
            rila_ag54_mvr_fallbacks,
        );
    }

    seed_block_portfolios(&mut blocks);
    for block in &mut blocks {
        let par = par_wl_opening_liabilities(par_wl_reserve_schedules, &block.policies);
        if par > 0.0 {
            let av: f64 = block.policies.iter().map(|p| p.state.fund()).sum();
            block.asset_portfolio = AssetPortfolio::new((av + par) * 1.05);
        }
    }
    seed_dividend_scales(&mut blocks, par_wl_spreads, &run_config.par_wl_opening)?;

    Ok((
        AlmSetup {
            blocks,
            products,
            assumptions_by_product,
            setup_degradations,
        },
        admin_mismatches,
    ))
}

/// Apply `HoldingsFile` portfolios (proportionally by block AV, or scaled to
/// opening reserve for zero-AV fixed/ISWL/par-WL blocks) or build a synthetic
/// bond ladder when `use_bonds` is true and no `holdings_file` is configured.
pub(crate) fn apply_initial_portfolios(
    run_config: &RunConfig,
    data_dir: &Path,
    use_bonds: bool,
    blocks: &mut [BlockState],
    schedules: &LoadedReserveSchedules,
    writer: &rips::engine::ProgressWriter,
    recorded_inputs: &mut crate::replay::RecordedInputDependencies,
) -> anyhow::Result<()> {
    use insurance_core::alm::{
        BondPortfolioAssetModel, HoldingsFile, ReinvestmentAllocation, accumulate_fixed_reserves,
        accumulate_iswl_reserves, accumulate_par_wl_reserves, par_wl_opening_liabilities,
        scale_portfolio,
    };

    let holdings_portfolio = if let Some(ref holdings_path) = run_config.holdings_file {
        let path = crate::util::resolve_relative(data_dir, holdings_path);
        let raw_bytes =
            std::fs::read(&path).map_err(|e| anyhow::anyhow!("Failed to read holdings: {e}"))?;
        let file = HoldingsFile::from_csv_bytes(&raw_bytes, run_config.projection_date)
            .map_err(|e| anyhow::anyhow!("Failed to load holdings: {e}"))?;
        recorded_inputs.record_bytes(
            "holdings_file",
            actuarial_math::common::ArtifactRole::MarketData,
            &["holdings_file"],
            "holdings_file",
            path,
            raw_bytes,
            "content-addressed copy for holdings_file",
        );
        let summary = file.summary();
        let portfolio = file.to_portfolio();
        writer.phase(
            "loading_data",
            &format!(
                "Loaded {} holdings: ${:.0}M par, {} bonds + {} MBS",
                summary.total_holdings,
                summary.total_par / 1_000_000.0,
                portfolio.bonds.len(),
                portfolio.mbs.len(),
            ),
        );
        Some(portfolio)
    } else {
        None
    };

    if let Some(portfolio) = holdings_portfolio {
        let total_av: f64 = blocks
            .iter()
            .map(|b| {
                b.policies
                    .iter()
                    .filter(|p| p.state.is_inforce())
                    .map(|p| p.state.fund())
                    .sum::<f64>()
            })
            .sum();

        if total_av > 0.0 {
            for block in blocks.iter_mut() {
                let block_av: f64 = block
                    .policies
                    .iter()
                    .filter(|p| p.state.is_inforce())
                    .map(|p| p.state.fund())
                    .sum();
                let weight = block_av / total_av;
                // Preserve and scale all asset classes — cash, bonds, MBS, and
                // interest-rate swaps — identically to the zero-AV branch below.
                block.asset_portfolio = scale_portfolio(&portfolio, weight);
            }
        }

        for block in blocks.iter_mut() {
            let av: f64 = block
                .policies
                .iter()
                .filter(|p| p.state.is_inforce())
                .map(|p| p.state.fund())
                .sum();
            if av > 0.0 {
                continue;
            }
            let mut opening = HashMap::new();
            accumulate_fixed_reserves(&schedules.fixed, &block.policies, &mut opening);
            accumulate_iswl_reserves(&schedules.iswl, &block.policies, &mut opening);
            accumulate_par_wl_reserves(&schedules.par_wl, &block.policies, &mut opening);
            let reserve: f64 = opening.values().sum::<f64>()
                + par_wl_opening_liabilities(&schedules.par_wl, &block.policies);
            if reserve <= 0.0 {
                continue;
            }
            let target = reserve * 1.05;
            let factor = target / portfolio.market_value.max(1.0);
            let mut scaled = scale_portfolio(&portfolio, factor);
            scaled.book_value = portfolio.book_value * factor;
            scaled.market_value = portfolio.market_value * factor;
            block.asset_portfolio = scaled;
            writer.phase(
                "loading_data",
                &format!(
                    "block '{}' holds no account value; holdings scaled to its opening \
                     reserve: ${reserve:.0} → ${target:.0}",
                    block.block_id
                ),
            );
        }
    } else if use_bonds {
        let curve = YieldCurve::treasury_20251231();
        let allocation = ReinvestmentAllocation::default();
        for block in blocks.iter_mut() {
            let invest = block.asset_portfolio.cash * 0.95;
            let bonds =
                BondPortfolioAssetModel::build_initial_portfolio(invest, &allocation, &curve);
            block.asset_portfolio =
                AssetPortfolio::with_bonds(block.asset_portfolio.cash - invest, bonds);
        }
    }

    Ok(())
}

#[cfg(test)]
mod inforce_aging_tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn stochastic_factor_state_ties_to_outer_economy() {
        // VR-6 wiring: each synthetic-scenario month gets the template's
        // factor decomposition scaled so the generator's annualized short
        // rate (Independent mode: exp(Σ) − 1) reproduces that month's outer
        // risk_free_rate; without a stochastic config it is untouched.
        let mut scenario = build_economic_scenario(3, false);
        assert!(scenario.months.iter().all(|m| m.factor_values.is_none()));

        apply_stochastic_factor_state(&mut scenario, None);
        assert!(scenario.months.iter().all(|m| m.factor_values.is_none()));

        let template = [0.03, 0.01, 0.005];

        // Independent construction (the vul_inner_template default): the
        // generator annualizes exp(Σ factors) − 1, so Σ must hit ln(1 + rf).
        let mut config = actuarial_math::scenario::ScenarioConfig::goes_style_prescribed();
        config.initial_factors = template;
        config.curve_construction =
            actuarial_math::scenario::config::CurveConstruction::Independent;
        let stochastic = StochasticInnerConfig {
            num_scenarios: 4,
            seed: 1,
            cte_level: 0.7,
            scenario_template: config,
        };
        apply_stochastic_factor_state(&mut scenario, Some(&stochastic));
        for month in &scenario.months {
            let f = month.factor_values.expect("factor state applied");
            let sum: f64 = f.iter().sum();
            assert!(
                (sum.exp_m1() - month.risk_free_rate).abs() < 1e-12,
                "annualized short rate must match outer rate at month {}",
                month.month
            );
            // Decomposition preserved: factor shares equal the template's.
            let t_sum: f64 = template.iter().sum();
            for i in 0..3 {
                assert!((f[i] / sum - template[i] / t_sum).abs() < 1e-12);
            }
        }
        // Outer drift flows through: successive months carry distinct states.
        assert_ne!(
            scenario.months[0].factor_values,
            scenario.months[2].factor_values
        );

        // FactorLoadings construction (goes_style_prescribed default): the
        // short rate reads r0 + r1 directly (curvature has zero loading).
        let mut loaded_config = actuarial_math::scenario::ScenarioConfig::goes_style_prescribed();
        loaded_config.initial_factors = template;
        let loaded = StochasticInnerConfig {
            num_scenarios: 4,
            seed: 1,
            cte_level: 0.7,
            scenario_template: loaded_config,
        };
        apply_stochastic_factor_state(&mut scenario, Some(&loaded));
        for month in &scenario.months {
            let f = month.factor_values.expect("factor state applied");
            assert!(
                (f[0] + f[1] - month.risk_free_rate).abs() < 1e-12,
                "loaded short rate must match outer rate at month {}",
                month.month
            );
        }

        // An outer rate the positive-factor CIR can't represent falls back
        // to the template verbatim.
        scenario.months[0].risk_free_rate = -0.01;
        apply_stochastic_factor_state(&mut scenario, Some(&stochastic));
        assert_eq!(scenario.months[0].factor_values, Some(template));
    }

    #[test]
    fn inforce_golden_ages_to_policy_month_17() {
        // The inforce golden: issue 2023-08-14, projection start 2025-01-01.
        // Next monthiversary on/after the start is the 17th (2025-01-14), so
        // the policy enters at policy_month 17; attained age = 45*12 + 16 = 556
        // months (~46.3 yrs), advancing in lockstep with duration.
        assert_eq!(initial_aging(d(2023, 8, 14), d(2025, 1, 1), 45), (17, 556));
    }

    #[test]
    fn new_business_is_month_1_at_issue_age() {
        // Issue on the projection start (the new-business default issue_date):
        // policy_month 1, attained age = issue age exactly — byte-identical to
        // the constructor default.
        let start = d(2025, 1, 1);
        assert_eq!(initial_aging(start, start, 45), (1, 540));
    }

    #[test]
    fn issue_within_first_month_stays_month_1() {
        // A policy issued mid-December, valued Jan 1: not yet at its first
        // monthiversary, so it is still in policy_month 1 (clamp floor).
        assert_eq!(initial_aging(d(2024, 12, 20), d(2025, 1, 1), 50), (1, 600));
    }

    #[test]
    fn exact_anniversary_ages_by_whole_years() {
        // Issued exactly two years before the start lands on the 24th
        // monthiversary → policy_month 24, attained age = 40*12 + 23 = 503.
        assert_eq!(initial_aging(d(2023, 1, 1), d(2025, 1, 1), 40), (24, 503));
    }
}

#[cfg(test)]
mod scenario_registry_tests {
    use super::*;
    use flexible_engine::valuation_method::ValuationMethodLibrary;

    /// Panics, never skips, when the library or the recipe is missing: a
    /// retired recipe must fail these tests, not pass them vacuously.
    fn load_recipe(name: &str) -> ReserveRecipe {
        let lib = ValuationMethodLibrary::from_directory(Path::new("data/valuation-methods"))
            .expect("workspace library loads");
        lib.get(name)
            .unwrap_or_else(|| panic!("recipe `{name}` in the library"))
            .as_recipe()
            .clone()
    }

    fn scenario_fixture_dir() -> &'static Path {
        static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        DIR.get_or_init(|| {
            let tmp = tempfile::tempdir().unwrap();
            let scenarios = tmp.path().join("scenarios");
            std::fs::create_dir_all(&scenarios).unwrap();
            std::fs::write(
                scenarios.join("prescribed_vm20.toml"),
                r#"
observable_curve = [
    [1, 0.028],
    [3, 0.029],
    [6, 0.0295],
    [12, 0.030],
    [24, 0.031],
    [36, 0.032],
    [60, 0.033],
    [84, 0.034],
    [120, 0.035],
    [240, 0.038],
    [360, 0.040],
]
transition_months = 120
equity_return_annual = 0.04
credit_spread = 0.0
tenors = [1, 3, 6, 12, 24, 36, 60, 84, 120, 240, 360]
projection_months = 360

[ultimate]
kind = "explicit"
value = [
    [1, 0.037],
    [3, 0.038],
    [6, 0.039],
    [12, 0.040],
    [24, 0.041],
    [36, 0.042],
    [60, 0.043],
    [84, 0.044],
    [120, 0.045],
    [240, 0.047],
    [360, 0.048],
]
"#,
            )
            .unwrap();
            std::fs::write(
                scenarios.join("cir_test_set.toml"),
                r#"
correlation = [[1.0, -0.3, 0.0], [-0.3, 1.0, 0.1], [0.0, 0.1, 1.0]]
initial_factors = [0.03, 0.01, 0.005]
credit_spread = 0.01
projection_months = 360
num_scenarios = 16
seed = 20260530
tenors = [3, 12, 24, 60, 120, 360]

factors = [
  { kappa = 0.1, theta = 0.03, sigma = 0.02 },
  { kappa = 0.5, theta = 0.01, sigma = 0.01 },
  { kappa = 1.0, theta = 0.005, sigma = 0.005 },
]
"#,
            )
            .unwrap();
            tmp
        })
        .path()
    }

    #[test]
    fn config_back_compat_no_scenarios_field() {
        // engine-scenario-registry PR-2: an existing inner-loop config (no
        // inner_loop_scenarios) parses with the field defaulting to None (NFR-001).
        let cfg: InnerLoopScenarioSources =
            serde_json::from_str(r#"{"prescribed_vm20":"scenarios/prescribed_vm20.toml"}"#)
                .unwrap();
        assert_eq!(
            cfg.prescribed_vm20.as_deref(),
            Some("scenarios/prescribed_vm20.toml")
        );
        let il: rips::engine::InnerLoopRunConfig =
            serde_json::from_str(r#"{"frequency":"annual"}"#).unwrap();
        assert!(il.inner_loop_scenarios.is_none());
    }

    #[test]
    fn registry_built_for_prescribed_recipe_with_source() {
        let recipe = load_recipe("vm20_prescribed_scenario12_set16");
        let sources = InnerLoopScenarioSources {
            prescribed_vm20: Some("scenarios/prescribed_vm20.toml".into()),
            sets: vec![],
        };
        let mut rec = crate::replay::RecordedInputDependencies::default();
        let reg = build_inner_loop_scenario_registry(
            &[&recipe],
            Some(&sources),
            scenario_fixture_dir(),
            &[],
            &mut rec,
        )
        .unwrap()
        .expect("registry built when the recipe references prescribed sets");
        assert!(reg.get("scenario_12").is_some());
        assert!(reg.get("vm20_set_16_001").is_some());
        assert!(reg.get("vm20_set_16_016").is_some());
    }

    #[test]
    fn missing_source_for_prescribed_recipe_errors() {
        let recipe = load_recipe("vm20_prescribed_scenario12_set16");
        let mut rec = crate::replay::RecordedInputDependencies::default();
        let err = build_inner_loop_scenario_registry(
            &[&recipe],
            None,
            scenario_fixture_dir(),
            &[],
            &mut rec,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("prescribed_vm20"),
            "error should name the missing source: {err}"
        );
    }

    #[test]
    fn no_registry_for_unrelated_recipe() {
        let recipe = load_recipe("best_estimate_pv_continue_current");
        // Even with a source configured, an unrelated recipe registers nothing.
        let sources = InnerLoopScenarioSources {
            prescribed_vm20: Some("scenarios/prescribed_vm20.toml".into()),
            sets: vec![],
        };
        let mut rec = crate::replay::RecordedInputDependencies::default();
        let reg = build_inner_loop_scenario_registry(
            &[&recipe],
            Some(&sources),
            scenario_fixture_dir(),
            &[],
            &mut rec,
        )
        .unwrap();
        assert!(reg.is_none());
    }

    #[test]
    fn general_cir_set_registers_under_referenced_name() {
        // engine-scenario-registry PR-3: a recipe that fans out over a named
        // scenario set gets that set loaded from a CIR config source and
        // registered under the referenced name (`{name}_001..NNN`).
        let recipe = load_recipe("vm20_stochastic_reserve");
        let set_name = recipe
            .referenced_scenario_sets()
            .into_iter()
            .next()
            .expect("recipe references a scenario set");
        let sources = InnerLoopScenarioSources {
            prescribed_vm20: None,
            sets: vec![NamedScenarioSource {
                name: set_name.clone(),
                source: ScenarioSourceKind::Cir {
                    config: "scenarios/cir_test_set.toml".into(),
                },
            }],
        };
        let mut rec = crate::replay::RecordedInputDependencies::default();
        let reg = build_inner_loop_scenario_registry(
            &[&recipe],
            Some(&sources),
            scenario_fixture_dir(),
            &[],
            &mut rec,
        )
        .expect("the CIR fixture builds a registry")
        .expect("the recipe references a scenario set");
        assert!(reg.get(&format!("{set_name}_001")).is_some());
        assert!(reg.get(&format!("{set_name}_016")).is_some());
    }

    #[test]
    fn missing_source_for_referenced_general_set_errors() {
        // engine-scenario-registry PR-3 (REQ-030): a recipe referencing a set with
        // no configured source fails pre-projection with an error naming the set.
        let recipe = load_recipe("vm20_stochastic_reserve");
        let set_name = recipe
            .referenced_scenario_sets()
            .into_iter()
            .next()
            .expect("recipe references a scenario set");
        let sources = InnerLoopScenarioSources {
            prescribed_vm20: None,
            sets: vec![],
        };
        let mut rec = crate::replay::RecordedInputDependencies::default();
        let err = build_inner_loop_scenario_registry(
            &[&recipe],
            Some(&sources),
            scenario_fixture_dir(),
            &[],
            &mut rec,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(&set_name),
            "error should name the unconfigured set '{set_name}': {err}"
        );
    }

    use flexible_engine::discount_spec::DiscountSpec;
    use flexible_engine::{BlendMeasure, BlendTerm};

    fn excess_blend(class: &str, govt: &str) -> GoesBlend {
        GoesBlend {
            measure: BlendMeasure::ExcessOverGovt,
            terms: vec![BlendTerm {
                class: class.into(),
                govt: Some(govt.into()),
                weight: 1.0,
            }],
            annualize: true,
        }
    }

    #[test]
    fn collect_derived_blends_keys_earned_and_discount() {
        let mut earned = HashMap::new();
        earned.insert(
            "stat".to_string(),
            EarnedRateSpec::ScenarioBlend {
                blend: excess_blend("long_inv_corp_bonds", "long_govt_bonds"),
            },
        );
        let disc = DiscountSpec::ScenarioComposite {
            curve_tenor_months: 120,
            spread_leg: excess_blend("high_yield_corp_bonds", "int_govt_bonds"),
        };
        let mut discounts: HashMap<String, &DiscountSpec> = HashMap::new();
        discounts.insert("stat".to_string(), &disc);

        let blends = collect_derived_blends(&earned, &discounts).unwrap();
        assert_eq!(blends.len(), 2);
        assert!(blends.iter().any(|(k, _)| *k == DerivedKey::EarnedRate));
        assert!(blends.iter().any(|(k, _)| *k == DerivedKey::DiscountSpread));
    }

    #[test]
    fn collect_derived_blends_empty_when_no_scenario_modes() {
        let earned = HashMap::new();
        let discounts: HashMap<String, &DiscountSpec> = HashMap::new();
        assert!(
            collect_derived_blends(&earned, &discounts)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn collect_derived_blends_conflicting_same_key_errors() {
        let mut earned = HashMap::new();
        earned.insert(
            "stat".to_string(),
            EarnedRateSpec::ScenarioBlend {
                blend: excess_blend("long_inv_corp_bonds", "long_govt_bonds"),
            },
        );
        earned.insert(
            "tax".to_string(),
            EarnedRateSpec::ScenarioBlend {
                blend: excess_blend("short_inv_corp_bonds", "short_govt_bonds"),
            },
        );
        let discounts: HashMap<String, &DiscountSpec> = HashMap::new();
        assert!(collect_derived_blends(&earned, &discounts).is_err());
    }

    #[test]
    fn collect_derived_blends_extracts_modulated_path_signal() {
        let earned = HashMap::new();
        let disc = DiscountSpec::ModulatedPath {
            current: 0.015,
            ultimate: 0.020,
            grading_months: 60,
            signal: excess_blend("short_inv_corp_bonds", "short_govt_bonds"),
        };
        let mut discounts: HashMap<String, &DiscountSpec> = HashMap::new();
        discounts.insert("stat".to_string(), &disc);
        let blends = collect_derived_blends(&earned, &discounts).unwrap();
        assert_eq!(blends.len(), 1);
        assert_eq!(blends[0].0, DerivedKey::DiscountSpread);
    }

    #[test]
    fn scenario_blend_without_goes_source_errors() {
        // A collected blend with no referenced procured-GOES source → config-time
        // error (nothing would stamp the resolved value at consumption).
        let blend = excess_blend("long_inv_corp_bonds", "long_govt_bonds");
        let mut rec = crate::replay::RecordedInputDependencies::default();
        let err = build_inner_loop_scenario_registry(
            &[],
            None,
            scenario_fixture_dir(),
            &[(DerivedKey::EarnedRate, blend)],
            &mut rec,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.to_lowercase().contains("goes"),
            "error should mention the missing GOES source: {err}"
        );
    }

    #[test]
    fn goes_sert_source_resolves_published_and_falls_back_or_errors_when_missing() {
        use actuarial_math::scenario::prescribed_vm20::{
            GoesSertConfig, PrescribedVm20Generator, SertSetSource,
        };

        let curve = vec![(1, 0.0365), (12, 0.0370), (120, 0.0430), (360, 0.0500)];
        let val_date = NaiveDate::from_ymd_opt(2027, 6, 30).unwrap();
        let make_source = |policy: &str| ScenarioSourceKind::GoesSert {
            table: "goes_sert_scenarios".to_string(),
            valuation_date: val_date,
            on_missing_published_set: policy.to_string(),
            observable_curve: curve.clone(),
            projection_months: Some(24),
            tenors: Vec::new(),
            credit_spread: Some(0.001),
            asset_classes: Vec::new(),
        };

        // 1. Published hit returns `SertSetSource::Published` without regenerating.
        let (stub_scens, _) =
            PrescribedVm20Generator::goes_sert_16(&GoesSertConfig::new(curve.clone(), 12)).unwrap();
        let (pub_scens, pub_src) =
            resolve_goes_sert_with_loader(&make_source("error"), &[], |_cfg| {
                Ok(Some((
                    stub_scens,
                    SertSetSource::Published {
                        as_of_date: "2027-03-31".to_string(),
                    },
                )))
            })
            .unwrap();
        assert_eq!(pub_scens.len(), 16);
        assert_eq!(
            pub_src,
            SertSetSource::Published {
                as_of_date: "2027-03-31".to_string()
            }
        );

        // 2. Missing published set + `"generate"` falls back to `goes_sert_16`.
        let (gen_scens, gen_src) =
            resolve_goes_sert_with_loader(&make_source("generate"), &[], |_cfg| Ok(None)).unwrap();
        assert_eq!(gen_src, SertSetSource::Generated);
        assert_eq!(gen_scens.len(), 16);
        assert_eq!(gen_scens[0].months.len(), 25, "TIME 0..=24");

        let mut reg = ScenarioRegistry::new();
        reg.register_generated_set("vm20_sert", gen_scens).unwrap();
        assert!(reg.get("vm20_sert_001").is_some());
        assert!(reg.get("vm20_sert_009").is_some(), "Scenario 9 baseline");
        assert!(reg.get("vm20_sert_012").is_some(), "Scenario 12 DR");
        assert!(reg.get("vm20_sert_016").is_some());

        // 3. Missing published set + `"error"` fails cleanly.
        let err = resolve_goes_sert_with_loader(&make_source("error"), &[], |_cfg| Ok(None))
            .unwrap_err()
            .to_string();
        assert!(err.contains("no published GOES SERT set"), "got: {err}");

        // 4. Unknown `on_missing_published_set` policy fails validation immediately.
        let bad = resolve_goes_sert_with_loader(&make_source("ignore"), &[], |_cfg| Ok(None))
            .unwrap_err()
            .to_string();
        assert!(bad.contains("on_missing_published_set"), "got: {bad}");
    }

    #[test]
    fn goes_sert_named_set_registers_sert_source_on_scenario_registry() {
        use actuarial_math::scenario::prescribed_vm20::{
            GoesSertConfig, PrescribedVm20Generator, SertSetSource,
        };

        let recipe = load_recipe("vm20_sr_with_ratio_test");
        let set_name = recipe
            .referenced_scenario_sets()
            .into_iter()
            .next()
            .expect("vm20_sr_with_ratio_test references a scenario set");
        let curve = vec![(1, 0.0365), (12, 0.0370), (120, 0.0430), (360, 0.0500)];
        let val_date = NaiveDate::from_ymd_opt(2027, 6, 30).unwrap();

        let make_sources = |policy: &str| InnerLoopScenarioSources {
            prescribed_vm20: None,
            sets: vec![NamedScenarioSource {
                name: set_name.clone(),
                source: ScenarioSourceKind::GoesSert {
                    table: "goes_sert_scenarios".to_string(),
                    valuation_date: val_date,
                    on_missing_published_set: policy.to_string(),
                    observable_curve: curve.clone(),
                    projection_months: Some(24),
                    tenors: Vec::new(),
                    credit_spread: Some(0.0),
                    asset_classes: Vec::new(),
                },
            }],
        };

        // 1. Published set hit -> `ScenarioRegistry::sert_source(&set_name)` records `Published`.
        let (stub_scens, _) =
            PrescribedVm20Generator::goes_sert_16(&GoesSertConfig::new(curve.clone(), 12)).unwrap();
        let mut rec = crate::replay::RecordedInputDependencies::default();
        let reg_pub = build_inner_loop_scenario_registry_with_sert_loader(
            &[&recipe],
            Some(&make_sources("error")),
            scenario_fixture_dir(),
            &[],
            &mut rec,
            |_cfg| {
                Ok(Some((
                    stub_scens.clone(),
                    SertSetSource::Published {
                        as_of_date: "2027-03-31".to_string(),
                    },
                )))
            },
        )
        .unwrap()
        .expect("registry built");
        assert_eq!(
            reg_pub.sert_source(&set_name),
            Some(&SertSetSource::Published {
                as_of_date: "2027-03-31".to_string()
            })
        );
        assert!(reg_pub.get(&format!("{set_name}_009")).is_some());

        // 2. Fallback generation -> `ScenarioRegistry::sert_source(&set_name)` records `Generated`.
        let reg_gen = build_inner_loop_scenario_registry_with_sert_loader(
            &[&recipe],
            Some(&make_sources("generate")),
            scenario_fixture_dir(),
            &[],
            &mut rec,
            |_cfg| Ok(None),
        )
        .unwrap()
        .expect("registry built");
        assert_eq!(
            reg_gen.sert_source(&set_name),
            Some(&SertSetSource::Generated)
        );
        assert!(reg_gen.get(&format!("{set_name}_009")).is_some());
    }
}

#[cfg(test)]
mod new_money_enrollment_tests {
    use super::*;
    use crate::affinity::{AffinityGroup, AffinityKey};
    use actuarial_math::common::{RateTableBuilder, RateTableSet};
    use actuarial_math::mortality::{MortalityTable, PrecomputedMortalityTable};
    use flexible_engine::UniversalLifeProduct;
    use insurance_core::alm::CreditedRateStrategySpec;

    fn test_mortality() -> MortalityAssumptionSet {
        let min_age = 0u32;
        let max_age = 120u32;
        let max_policy_year = 100u32;
        let rates = vec![0.001; ((max_age - min_age + 1) * max_policy_year) as usize];
        let table = MortalityTable::new(rates, min_age, max_age, max_policy_year, 0);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
        MortalityAssumptionSet::new(precomputed)
    }

    fn test_registry() -> RateTableRegistry {
        let mut registry = RateTableRegistry::new();
        let table = RateTableBuilder::new("coi")
            .add_dimension("Age", 0, 120)
            .build_with_fill(0.001)
            .unwrap();
        let mut set = RateTableSet::new("coi", vec![]);
        set.insert(vec![], table);
        registry.insert("coi", set);
        registry
    }

    fn test_group(product_id: &str) -> AffinityGroup {
        let key = AffinityKey {
            product_id: product_id.to_string(),
            issue_age: 35,
            gender: "M".to_string(),
            risk_class: "NS".to_string(),
            db_option: None,
            valuation_cohort: None,
        };
        AffinityGroup {
            block_id: key.default_block_id(),
            product: BlockProduct::from(UniversalLifeProduct::new(
                key.product_key(),
                35,
                250_000.0,
                3_000.0,
            )),
            contracts: vec![ContractRef {
                policy_id: 1,
                face_amount: 250_000.0,
                annual_premium: 3_000.0,
                premium_mode: Some(12),
                issue_date: "2020-01-01".to_string(),
                loan_balance: 0.0,
                loan_accrued_interest: 0.0,
                minimum_monthly_premium: None,
                fund_value: 0.0,
                premium_offset: false,
                par_wl: None,
                loan: None,
                fixed_annuity: None,
                va_inforce: None,
                rila_inforce: None,
                inforce: None,
            }],
            key,
        }
    }

    fn test_assembled_for_groups(
        groups: &[AffinityGroup],
    ) -> HashMap<String, AssembledAssumptions> {
        use flexible_engine::assumptions::resolved::ResolvedMortality;
        let mort = Arc::new(ResolvedMortality {
            name: "test_mort".to_string(),
            mortality_set: test_mortality(),
        });
        groups
            .iter()
            .map(|g| {
                (
                    g.key.product_key(),
                    AssembledAssumptions {
                        mortality: Arc::clone(&mort),
                        lapse: None,
                        expenses: None,
                        commissions: Vec::new(),
                        credited_rate: 0.04,
                        discount_rate: 0.04,
                        discount_source: None,
                        discount_derive: None,
                        max_months: None,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn build_alm_setup_enrolls_only_new_money_products() {
        use insurance_core::alm::NewMoneyProductConfig;

        // The composable setup path wraps a general-account policy's AV in a
        // one-FixedHolding bucketed state when its product has new-money config
        // — and leaves every other product's policies unbucketed.
        let registry = test_registry();
        let groups = vec![test_group("UL_NM"), test_group("UL_PLAIN")];
        let nm_key = groups[0].block_id.clone();
        let assembled = test_assembled_for_groups(&groups);
        let outer: PerProductOuter = ["UL_NM", "UL_PLAIN"]
            .into_iter()
            .map(|pid| {
                (
                    pid.to_string(),
                    OuterProductAssumptions {
                        set: "test".to_string(),
                        basis_name: "best_estimate".to_string(),
                        credited_rate: 0.04,
                        earned_rate: None,
                        withdrawal_utilization: 0.0,
                        bundle_ref: None,
                        loan_utilization: 0.0,
                    },
                )
            })
            .collect();

        let mut run_config = RunConfig {
            premium_factor: 0.01,
            projection_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            ..Default::default()
        };
        run_config.new_money_crediting.insert(
            nm_key.clone(),
            NewMoneyProductConfig {
                strategy: CreditedRateStrategySpec::IndexLinked { index_spread: 0.02 },
                guarantee_months: 12,
            },
        );

        let (setup, _) = build_alm_setup_composable(
            &groups,
            &assembled,
            &outer,
            &registry,
            &run_config,
            &HashMap::new(),
            &VulAllocMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("composable setup");

        assert_eq!(setup.blocks.len(), 2);
        for block in &setup.blocks {
            let enrolled = block.block_id == nm_key;
            for p in &block.policies {
                assert_eq!(
                    p.state.buckets.is_some(),
                    enrolled,
                    "block '{}' policies should{} be enrolled",
                    block.block_id,
                    if enrolled { "" } else { " not" },
                );
                if let Some(bav) = &p.state.buckets {
                    // Enrollment seeds the portfolio holding with the full AV.
                    assert!((bav.total_value() - p.state.account_value).abs() < 1e-9);
                }
            }
        }
    }

    fn basic_guarantee_setup(
        contracts: Vec<(&str, Option<f64>)>,
    ) -> Vec<Option<flexible_engine::BasicNlgState>> {
        let registry = test_registry();
        let mut group = test_group("UL_BASIC");
        let mut ul = UniversalLifeProduct::new(group.key.product_key(), 35, 250_000.0, 3_000.0);
        ul.basic_nlg = Some(flexible_engine::BasicNoLapseGuaranteeSpec {
            period_months: 60,
            rate_table_name: None,
        });
        group.product = BlockProduct::from(ul);
        group.contracts = contracts
            .into_iter()
            .enumerate()
            .map(|(i, (issue_date, mmp))| ContractRef {
                policy_id: i as u64 + 1,
                face_amount: 250_000.0,
                annual_premium: 3_000.0,
                premium_mode: Some(12),
                issue_date: issue_date.to_string(),
                loan_balance: 0.0,
                loan_accrued_interest: 0.0,
                minimum_monthly_premium: mmp,
                fund_value: 0.0,
                premium_offset: false,
                par_wl: None,
                loan: None,
                fixed_annuity: None,
                va_inforce: None,
                rila_inforce: None,
                inforce: None,
            })
            .collect();
        let outer: PerProductOuter = [(
            "UL_BASIC".to_string(),
            OuterProductAssumptions {
                set: "test".to_string(),
                basis_name: "best_estimate".to_string(),
                credited_rate: 0.04,
                earned_rate: None,
                withdrawal_utilization: 0.0,
                bundle_ref: None,
                loan_utilization: 0.0,
            },
        )]
        .into_iter()
        .collect();
        let groups = [group];
        let assembled = test_assembled_for_groups(&groups);
        let run_config = RunConfig {
            premium_factor: 0.01,
            projection_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            ..Default::default()
        };
        let (setup, _) = build_alm_setup_composable(
            &groups,
            &assembled,
            &outer,
            &registry,
            &run_config,
            &HashMap::new(),
            &VulAllocMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("composable setup");
        setup.blocks[0]
            .policies
            .iter()
            .map(|p| p.state.basic_nlg.clone())
            .collect()
    }

    /// (nlg_active, nlg_accumulated_value) per policy after setup, for an
    /// enhanced premium-funding guarantee with an optional schedule whose
    /// cumulative requirement is $1,000 per policy year.
    fn enhanced_guarantee_setup(issue_dates: &[&str], with_schedule: bool) -> Vec<(bool, f64)> {
        let mut registry = test_registry();
        let mut group = test_group("UL_GUL");
        let mut ul = UniversalLifeProduct::new(group.key.product_key(), 35, 250_000.0, 3_000.0);
        ul.nlg = Some(flexible_engine::NoLapseGuaranteeSpec {
            enabled: true,
            nlg_type: NlgType::PremiumFunding,
            catch_up_allowed: false,
            test_frequency: flexible_engine::product_config::NlgTestFrequency::Monthly,
            accumulate_with_interest: false,
            accumulation_rate_monthly: 0.0,
            schedule_table_name: "gul_schedule".to_string(),
            shadow_accounts: Vec::new(),
            cg_buckets: None,
            guarantee_months: None,
        });
        if with_schedule {
            ul.resolved_tables_current
                .insert("nlg_schedule".to_string(), "gul_schedule".to_string());
            let years = ul.maturity_age - ul.issue_age;
            registry.add_table(
                RateTableBuilder::new("gul_schedule")
                    .add_dimension("Issue_Age", 35, 35)
                    .add_dimension("Policy_Year", 1, years)
                    .build((1..=years).map(|y| 1_000.0 * y as f64).collect())
                    .unwrap(),
            );
        }
        group.product = BlockProduct::from(ul);
        group.contracts = issue_dates
            .iter()
            .enumerate()
            .map(|(i, d)| ContractRef {
                policy_id: i as u64 + 1,
                face_amount: 250_000.0,
                annual_premium: 3_000.0,
                premium_mode: Some(12),
                issue_date: d.to_string(),
                loan_balance: 0.0,
                loan_accrued_interest: 0.0,
                minimum_monthly_premium: None,
                fund_value: 0.0,
                premium_offset: false,
                par_wl: None,
                loan: None,
                fixed_annuity: None,
                va_inforce: None,
                rila_inforce: None,
                inforce: None,
            })
            .collect();
        let outer: PerProductOuter = [(
            "UL_GUL".to_string(),
            OuterProductAssumptions {
                set: "test".to_string(),
                basis_name: "best_estimate".to_string(),
                credited_rate: 0.04,
                earned_rate: None,
                withdrawal_utilization: 0.0,
                bundle_ref: None,
                loan_utilization: 0.0,
            },
        )]
        .into_iter()
        .collect();
        let groups = [group];
        let assembled = test_assembled_for_groups(&groups);
        let run_config = RunConfig {
            premium_factor: 0.01,
            projection_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            ..Default::default()
        };
        let (setup, _) = build_alm_setup_composable(
            &groups,
            &assembled,
            &outer,
            &registry,
            &run_config,
            &HashMap::new(),
            &VulAllocMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("composable setup");
        setup.blocks[0]
            .policies
            .iter()
            .map(|p| (p.state.nlg_active, p.state.nlg_accumulated_value))
            .collect()
    }

    #[test]
    fn the_enhanced_guarantee_engages_at_setup() {
        // Before 2026-09-29 the ALM setup never engaged it: nlg_active
        // stayed false and the guarantee protected nothing on the run path.
        let states = enhanced_guarantee_setup(&["2026-01-01", "2020-01-01"], false);
        assert!(states.iter().all(|(active, _)| *active), "{states:?}");
    }

    #[test]
    fn an_aged_policy_opens_having_met_its_premium_funding_requirement() {
        // In force at time 0 ⇒ conditions met to date (actuary, 2026-09-28).
        // Issued 2020-01-01, initial_aging opens it on 2026-01-01 at policy
        // month 72 (policy year 6), the month its first guarantee test runs.
        // The accumulation starts at year 6's cumulative requirement, so a
        // no-catch-up guarantee cannot fail and latch off in that test.
        let states = enhanced_guarantee_setup(&["2026-01-01", "2020-01-01"], true);
        assert_eq!(states[0], (true, 0.0), "new business starts from nothing");
        assert_eq!(states[1], (true, 6_000.0));
    }

    #[test]
    fn an_aged_policy_past_its_period_opens_unprotected() {
        // Issued 2020: about month 73 at the 2026 start, past a 60-month
        // period. Issued 2025: month 13, inside it. The state is built after
        // the policy is aged, so the first pre-cycle check sees the truth.
        let states =
            basic_guarantee_setup(vec![("2020-01-01", Some(50.0)), ("2025-01-01", Some(50.0))]);
        let in_period: Vec<bool> = states
            .iter()
            .map(|s| s.as_ref().unwrap().in_period)
            .collect();
        assert_eq!(in_period, [false, true]);
    }

    #[test]
    #[should_panic(expected = "not positive")]
    fn a_zero_minimum_monthly_premium_refuses() {
        basic_guarantee_setup(vec![("2025-01-01", Some(0.0))]);
    }
}

#[cfg(test)]
fn per_product_fixture_dir() -> &'static Path {
    static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let methods = root.join("valuation-methods");
        let products = root.join("products");
        let assumptions = root.join("assumptions");
        let assumptions_local = root.join("assumptions-local");
        for d in [&methods, &products, &assumptions, &assumptions_local] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("data/valuation-methods/library.toml"),
            methods.join("library.toml"),
        )
        .unwrap();

        std::fs::write(
            products.join("gul_lifetime.toml"),
            r#"
corridor_factors_table = "corridor_factors"
[product]
product_id = "GUL_Synthetic"
product_code = "UL_BASIC"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.03
[constraints]
issue_age = [25, 85]
face_amount = [50_000.0, 5_000_000.0]
db_options = ["LevelA"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 12
[[charges]]
name = "policy_fee"
amount = 84.0
frequency = "Annual"
basis = "Flat"
[[rate_table_mappings]]
role = "coi"
table = "coi"
[[valuation_bases]]
name = "statutory"
method = "ag38_section_8d_model_reg"
assumption_set = "gul_lifetime_statutory_2025Q1"
[[valuation_bases]]
name = "best_estimate"
method = "best_estimate_pv_continue_current"
assumption_set = "gul_lifetime_best_estimate_2025Q1"
"#,
        )
        .unwrap();

        std::fs::write(
            products.join("sul_survivorship.toml"),
            r#"
corridor_factors_table = "corridor_factors"
[product]
product_id = "SUL_Synthetic"
product_code = "UL_BASIC"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.035
[constraints]
issue_age = [30, 90]
face_amount = [500_000.0, 50_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1]
default_premium_mode = 1
[[charges]]
name = "policy_fee"
amount = 240.0
frequency = "Annual"
basis = "Flat"
[[rate_table_mappings]]
role = "coi"
table = "coi"
[[valuation_bases]]
name = "statutory"
method = "ul_crvm_model_reg"
assumption_set = "sul_survivorship_statutory_2025Q1"
[[valuation_bases]]
name = "best_estimate"
method = "best_estimate_pv_continue_current"
assumption_set = "sul_survivorship_best_estimate_2025Q1"
"#,
        )
        .unwrap();

        let write_bundle = |id: &str, rate: f64| {
            std::fs::write(
                assumptions.join(format!("{id}.toml")),
                format!(
                    "bundle_id = \"{id}\"\n\
                     effective_start = \"2025-01-01\"\n\
                     description = \"Synthetic test bundle\"\n\
                     [discount]\n\
                     rate = {rate}\n\
                     [inflation]\n\
                     mode = \"Flat\"\n\
                     rate = 0.0\n\
                     [mortality]\n\
                     table = \"synthetic\"\n"
                ),
            )
            .unwrap();
        };
        write_bundle("gul_lifetime_statutory_2025Q1", 0.04);
        write_bundle("gul_lifetime_best_estimate_2025Q1", 0.0425);
        write_bundle("sul_survivorship_statutory_2025Q1", 0.04);
        write_bundle("sul_survivorship_best_estimate_2025Q1", 0.045);

        tmp
    })
    .path()
}

#[cfg(test)]
mod per_product_resolution_tests {
    use super::*;

    fn load_product(name: &str) -> ProductConfigFile {
        ProductConfigFile::from_file(
            per_product_fixture_dir().join(format!("products/{name}.toml")),
        )
        .unwrap()
    }

    fn load_registry() -> ValuationAssumptionRegistry {
        let dir = per_product_fixture_dir();
        ValuationAssumptionRegistry::from_directories(
            dir.join("assumptions").to_str().unwrap(),
            dir.join("assumptions-local").to_str().unwrap(),
        )
        .unwrap()
    }

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()
    }

    /// REQ-001/002: each product's bases resolve through ITS OWN
    /// `assumption_set` declarations — the anchor defect applied one
    /// product's bundles to every product in a multi-product run
    /// (decision multi-product-assumption-anchor).
    #[test]
    fn each_product_resolves_its_own_bundles() {
        let mut product_configs = HashMap::new();
        product_configs.insert("gul_lifetime".to_string(), load_product("gul_lifetime"));
        product_configs.insert(
            "sul_survivorship".to_string(),
            load_product("sul_survivorship"),
        );
        let registry = load_registry();

        let mut recorded_inputs = crate::replay::RecordedInputDependencies::default();
        let (per_product, bundle_refs) = resolve_per_product_bases(
            &product_configs,
            &BTreeMap::new(),
            date(),
            &registry,
            per_product_fixture_dir(),
            &mut recorded_inputs,
        )
        .unwrap_or_else(|errs| panic!("all declared bases should resolve: {errs:?}"));

        let gul = &per_product["gul_lifetime"];
        let sul = &per_product["sul_survivorship"];
        assert!(gul.basis_data.contains_key("statutory"));
        assert!(sul.basis_data.contains_key("statutory"));

        let gul_stat = &bundle_refs["gul_lifetime"]["statutory"].bundle_id;
        let sul_stat = &bundle_refs["sul_survivorship"]["statutory"].bundle_id;
        assert_ne!(
            gul_stat, sul_stat,
            "products must not share an anchor bundle"
        );
        assert!(
            gul_stat.contains("gul_lifetime"),
            "unexpected gul statutory bundle: {gul_stat}"
        );
        assert!(
            sul_stat.contains("sul_survivorship"),
            "unexpected sul statutory bundle: {sul_stat}"
        );
    }

    /// REQ-020/022: a declared basis whose assumption set does not resolve
    /// fails the run naming (product, basis, set) — and ALL failing pairs
    /// are reported in one pass, not first-failure-wins.
    #[test]
    fn resolution_failures_are_collected_across_products_and_bases() {
        let mut bad_gul = load_product("gul_lifetime");
        for basis in bad_gul.valuation_bases.iter_mut() {
            if basis.name == "statutory" {
                basis.assumption_set = Some("no_such_bundle_a".to_string());
            }
        }
        let mut bad_sul = load_product("sul_survivorship");
        for basis in bad_sul.valuation_bases.iter_mut() {
            if basis.name == "best_estimate" {
                basis.assumption_set = Some("no_such_bundle_b".to_string());
            }
        }
        let mut product_configs = HashMap::new();
        product_configs.insert("gul_lifetime".to_string(), bad_gul);
        product_configs.insert("sul_survivorship".to_string(), bad_sul);
        let registry = load_registry();

        let mut recorded_inputs = crate::replay::RecordedInputDependencies::default();
        let errs = match resolve_per_product_bases(
            &product_configs,
            &BTreeMap::new(),
            date(),
            &registry,
            per_product_fixture_dir(),
            &mut recorded_inputs,
        ) {
            Ok(_) => panic!("bogus bundles must fail validation"),
            Err(e) => e,
        };

        assert!(
            errs.iter().any(|e| e.contains("gul_lifetime")
                && e.contains("statutory")
                && e.contains("no_such_bundle_a")),
            "missing gul_lifetime/statutory error in: {errs:?}"
        );
        assert!(
            errs.iter().any(|e| e.contains("sul_survivorship")
                && e.contains("best_estimate")
                && e.contains("no_such_bundle_b")),
            "missing sul_survivorship/best_estimate error in: {errs:?}"
        );
    }
}

#[cfg(test)]
mod per_product_outer_tests {
    use super::*;

    fn load_product(name: &str) -> ProductConfigFile {
        ProductConfigFile::from_file(
            per_product_fixture_dir().join(format!("products/{name}.toml")),
        )
        .unwrap()
    }

    fn load_registry() -> ValuationAssumptionRegistry {
        let dir = per_product_fixture_dir();
        ValuationAssumptionRegistry::from_directories(
            dir.join("assumptions").to_str().unwrap(),
            dir.join("assumptions-local").to_str().unwrap(),
        )
        .unwrap()
    }

    fn params(explicit: Option<&'static str>) -> OuterResolutionParams<'static> {
        OuterResolutionParams {
            explicit_bundle_id: explicit,
            projection_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            credited_rate_override: None,
        }
    }

    fn two_products() -> ProductCatalog {
        let ul = HashMap::from([
            ("gul_lifetime".into(), load_product("gul_lifetime")),
            ("sul_survivorship".into(), load_product("sul_survivorship")),
        ]);
        let e = HashMap::new();
        ProductCatalog::try_from_maps(&ul, &e, &HashMap::new(), &HashMap::new(), &HashMap::new())
            .unwrap()
    }

    /// REQ-050/051: each product's outer loop resolves through ITS OWN
    /// best-estimate bundle — different bundle ids, different credited rates.
    /// (Empty groups ⇒ no mortality variants needed; set/credited are the
    /// assertions.)
    #[test]
    fn each_product_resolves_its_own_outer_bundle() {
        let catalog = two_products();
        let registry = load_registry();

        let outer = resolve_per_product_outer(&catalog, &registry, &params(None))
            .unwrap_or_else(|e| panic!("outer resolution should succeed: {e:?}"));

        let gul = &outer["gul_lifetime"];
        let sul = &outer["sul_survivorship"];
        assert!(
            gul.set.contains("gul_lifetime"),
            "unexpected gul outer set: {}",
            gul.set
        );
        assert!(
            sul.set.contains("sul_survivorship"),
            "unexpected sul outer set: {}",
            sul.set
        );
        assert_ne!(
            gul.credited_rate, sul.credited_rate,
            "gul (flat 0.0425) and sul (flat 0.045) best-estimate credited \
             rates must differ once each product resolves its own bundle"
        );
    }

    /// REQ-060: an explicit run-config outer bundle overrides EVERY
    /// product's own declaration (global explicit knob).
    #[test]
    fn explicit_outer_bundle_overrides_all_products() {
        let catalog = two_products();
        let registry = load_registry();

        let outer = resolve_per_product_outer(
            &catalog,
            &registry,
            &params(Some("gul_lifetime_best_estimate_2025Q1")),
        )
        .unwrap_or_else(|e| panic!("explicit override should resolve: {e:?}"));

        for (pid, po) in &outer {
            assert_eq!(
                po.set, "gul_lifetime_best_estimate_2025Q1",
                "product '{pid}' must use the explicit override bundle"
            );
        }
    }

    /// REQ-052: the global credited-rate override wins for every product.
    #[test]
    fn credited_rate_override_applies_to_all_products() {
        let catalog = two_products();
        let registry = load_registry();

        let mut p = params(None);
        p.credited_rate_override = Some(0.037);
        let outer = resolve_per_product_outer(&catalog, &registry, &p)
            .unwrap_or_else(|e| panic!("resolution should succeed: {e:?}"));

        for po in outer.values() {
            assert_eq!(po.credited_rate, 0.037);
        }
    }

    // ── stochastic-liability-duration REQ-301: the run-level cross-check ──

    fn sdur_cfg(max: u32) -> insurance_core::alm::StochasticDurationConfig {
        insurance_core::alm::StochasticDurationConfig {
            tolerance_years: 0.05,
            min_scenarios: 2,
            max_scenarios: max,
            from_month: 0,
            effective: None,
            key_rate: None,
        }
    }

    fn sdur_inner(num_scenarios: u32) -> StochasticInnerConfig {
        StochasticInnerConfig {
            num_scenarios,
            seed: 1,
            cte_level: 0.7,
            scenario_template: actuarial_math::scenario::ScenarioConfig::goes_style_prescribed(),
        }
    }

    #[test]
    fn stochastic_duration_check_accepts_a_prefix_of_the_scenario_set() {
        assert!(check_stochastic_duration(&sdur_cfg(8), Some(&sdur_inner(8))).is_ok());
        assert!(check_stochastic_duration(&sdur_cfg(3), Some(&sdur_inner(8))).is_ok());
    }

    #[test]
    fn stochastic_duration_check_rejects_max_above_num_scenarios() {
        let err = check_stochastic_duration(&sdur_cfg(9), Some(&sdur_inner(8)))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("max_scenarios (9)") && err.contains("num_scenarios (8)"),
            "{err}"
        );
    }

    #[test]
    fn stochastic_duration_check_rejects_a_run_without_a_stochastic_inner_loop() {
        let err = check_stochastic_duration(&sdur_cfg(8), None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("requires a stochastic inner-loop config"),
            "{err}"
        );
    }

    #[test]
    fn stochastic_duration_check_surfaces_the_local_invariants() {
        let mut cfg = sdur_cfg(8);
        cfg.min_scenarios = 1;
        let err = check_stochastic_duration(&cfg, Some(&sdur_inner(8)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("min_scenarios"), "{err}");
    }

    // ── recipe-path-gpvad PR-2: the config-time gate ──────────────────

    fn gpvad_test_mortality() -> MortalityAssumptionSet {
        use actuarial_math::mortality::{MortalityTable, PrecomputedMortalityTable};
        let (min_age, max_age, max_policy_year) = (0u32, 120u32, 100u32);
        let rates = vec![0.001; ((max_age - min_age + 1) * max_policy_year) as usize];
        let table = MortalityTable::new(rates, min_age, max_age, max_policy_year, 0);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
        MortalityAssumptionSet::new(precomputed)
    }

    fn gpvad_fanout_recipe() -> flexible_engine::reserve_recipe::ReserveRecipe {
        use flexible_engine::reserve_recipe::{
            AggregationSpec, ProjectionAnchor, ProjectionPathSpec, ProjectionsSpec, ReserveRecipe,
            ValuationPremiumSpec,
        };
        ReserveRecipe {
            projections: ProjectionsSpec::Named {
                paths: vec![ProjectionPathSpec {
                    name: "scenario_path".into(),
                    anchor: ProjectionAnchor::AtValuation,
                    assumption_set: None,
                    scenario_id: None,
                    scenario_set: Some("set_a".into()),
                    funding: Default::default(),
                }],
            },
            valuation_premium: ValuationPremiumSpec::CashFlowMethod {
                discount_at_naer: false,
                naer_config: None,
            },
            aggregation: AggregationSpec::Cte { level: 0.7 },
            ..Default::default()
        }
    }

    fn gpvad_registry() -> ScenarioRegistry {
        use actuarial_math::scenario::generator::GeneratedMonth;
        let mut registry = ScenarioRegistry::new();
        let scenarios = vec![GeneratedScenario {
            scenario_index: 0,
            months: vec![GeneratedMonth {
                month: 0,
                risk_free_rate: 0.03,
                credit_spread: 0.01,
                yield_curve: vec![(12, 0.04)],
                equity_return: None,
                asset_class_returns: None,
                factor_values: [0.0; 3],
                derived: Vec::new(),
            }],
        }];
        registry.register_generated_set("set_a", scenarios).unwrap();
        registry
    }

    fn gpvad_inner_configs<'a>(
        mort: &'a MortalityAssumptionSet,
        registry: Option<&'a ScenarioRegistry>,
        basis_names: &[&str],
    ) -> HashMap<String, InnerLoopConfig<'a>> {
        use flexible_engine::{FlexibleAssumptions, InnerLoopValuation};
        let valuations = basis_names
            .iter()
            .map(|name| InnerLoopValuation {
                basis_name: name.to_string(),
                assumptions: FlexibleAssumptions::new(mort, 0.04),
                reserve_fn: Arc::new(|_| 0.0),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: Some(gpvad_fanout_recipe()),
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: registry,
            })
            .collect();
        let mut m = HashMap::new();
        m.insert(
            "P".to_string(),
            InnerLoopConfig {
                valuations,
                frequency: InnerLoopFrequency::Annual,
                stochastic: None,
            },
        );
        m
    }

    #[test]
    fn gpvad_check_accepts_a_fan_out_without_a_stochastic_firing() {
        let mort = gpvad_test_mortality();
        let registry = gpvad_registry();
        let configs = gpvad_inner_configs(&mort, Some(&registry), &["sr"]);
        let cfg = insurance_core::alm::GpvadReserveConfig::default();
        assert!(check_gpvad_config(&cfg, &configs, None).is_ok());
        // With a stochastic template that brackets 12 months, still fine when
        // no basis fans out (the outer-firing source).
        let plain = gpvad_inner_configs(&mort, None, &["sr"]);
        assert!(check_gpvad_config(&cfg, &plain, Some(&sdur_inner(4))).is_ok());
    }

    #[test]
    fn gpvad_check_rejects_two_scenario_sources_for_one_basis() {
        // D-1: a cte fan-out basis under a stochastic firing — only once the
        // outer-firing source is opted in (D-10); the default leaves the
        // fan-out as the sole source and passes.
        let mort = gpvad_test_mortality();
        let registry = gpvad_registry();
        let configs = gpvad_inner_configs(&mort, Some(&registry), &["sr"]);
        let cfg = insurance_core::alm::GpvadReserveConfig {
            outer_firing: true,
            ..Default::default()
        };
        let err = check_gpvad_config(&cfg, &configs, Some(&sdur_inner(4)))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("one scenario source") && err.contains("set_a"),
            "{err}"
        );
        let default = insurance_core::alm::GpvadReserveConfig::default();
        assert!(check_gpvad_config(&default, &configs, Some(&sdur_inner(4))).is_ok());
        // Disabled ⇒ nothing to check.
        let off = insurance_core::alm::GpvadReserveConfig {
            enabled: false,
            outer_firing: true,
            ..Default::default()
        };
        assert!(check_gpvad_config(&off, &configs, Some(&sdur_inner(4))).is_ok());
    }

    #[test]
    fn gpvad_check_rejects_a_missing_dr_basis_and_a_template_without_the_one_year_point() {
        let mort = gpvad_test_mortality();
        let registry = gpvad_registry();
        let configs = gpvad_inner_configs(&mort, Some(&registry), &["sr"]);
        let cfg = insurance_core::alm::GpvadReserveConfig {
            starting_asset_basis: actuarial_math::gpvad::StartingAssetBasis::DeterministicReserve,
            deterministic_reserve_basis: Some("dr".into()),
            ..Default::default()
        };
        let err = check_gpvad_config(&cfg, &configs, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("deterministic_reserve_basis 'dr'"), "{err}");
        let with_dr = gpvad_inner_configs(&mort, Some(&registry), &["sr", "dr"]);
        assert!(check_gpvad_config(&cfg, &with_dr, None).is_ok());
        // Local invariant surfaces with the context prefix.
        let bad = insurance_core::alm::GpvadReserveConfig {
            starting_asset_basis: actuarial_math::gpvad::StartingAssetBasis::DeterministicReserve,
            ..Default::default()
        };
        assert!(
            check_gpvad_config(&bad, &with_dr, None)
                .unwrap_err()
                .to_string()
                .starts_with("inner_loop.gpvad")
        );
        // D-4: a template whose tenors do not bracket 12 months (only the
        // outer-firing source reads the template).
        let mut short = sdur_inner(4);
        short.scenario_template.tenors = vec![3, 6];
        let plain = gpvad_inner_configs(&mort, None, &["sr"]);
        let outer = insurance_core::alm::GpvadReserveConfig {
            outer_firing: true,
            ..Default::default()
        };
        let err = check_gpvad_config(&outer, &plain, Some(&short))
            .unwrap_err()
            .to_string();
        assert!(err.contains("bracket 12 months"), "{err}");
        assert!(
            check_gpvad_config(
                &insurance_core::alm::GpvadReserveConfig::default(),
                &plain,
                Some(&short)
            )
            .is_ok()
        );
    }
}

/// Block assembly (issue #101).
///
/// These tests exercise many-PRODUCTS-per-block directly. The production path
/// reaches multi-group blocks as of phase 1b but not multi-product ones until
/// phase 3 puts `[[blocks]]` configuration behind them — and untested machinery
/// that only wakes up in a later change is how a "provably neutral" step stops
/// being neutral.
#[cfg(test)]
mod block_assembly_tests {
    use super::*;
    use flexible_engine::PolicyState;

    fn entry(policy_id: &str, product_key: &str, account_value: f64) -> PolicyStateEntry {
        PolicyStateEntry {
            policy_id: policy_id.to_string(),
            state: PolicyState::with_details(account_value, 100_000.0, 45),
            product_key: product_key.to_string(),
            product_id: product_key.to_string(),
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 1_200.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            issue_date: NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(),
            vul_returns: None,
            contract: insurance_core::alm::ContractState::None,
        }
    }

    /// Two affinity groups naming one block land in ONE block, and the block
    /// keeps both products. This is the whole point of #101: a block is an
    /// asset-liability boundary, and `step_one_policy` already resolves the
    /// product per policy from `entry.product_key`.
    #[test]
    fn groups_naming_one_block_merge_into_it() {
        let mut blocks = Vec::new();
        let mut index = HashMap::new();

        add_group_to_block(
            &mut blocks,
            &mut index,
            "retail_life".to_string(),
            vec![entry("p1", "ul_standard_M_PF_age45", 10_000.0)],
            Some(0.04),
        );
        add_group_to_block(
            &mut blocks,
            &mut index,
            "retail_life".to_string(),
            vec![entry("p2", "iul_accumulation_F_NS_age52", 30_000.0)],
            Some(0.05),
        );

        assert_eq!(blocks.len(), 1, "two groups, one block");
        assert_eq!(blocks[0].policies.len(), 2);

        let products: Vec<&str> = blocks[0]
            .policies
            .iter()
            .map(|p| p.product_key.as_str())
            .collect();
        assert_eq!(
            products,
            vec!["ul_standard_M_PF_age45", "iul_accumulation_F_NS_age52"],
            "the block spans products, and each policy keeps its own"
        );
    }

    /// Distinct block ids stay distinct, and in INSERTION order. Block order
    /// reaches rayon and the output, so a map here would have been a quiet
    /// non-determinism rather than an obvious one.
    #[test]
    fn distinct_blocks_keep_insertion_order() {
        let mut blocks = Vec::new();
        let mut index = HashMap::new();

        for id in ["zulu", "alpha", "mike"] {
            add_group_to_block(
                &mut blocks,
                &mut index,
                id.to_string(),
                vec![entry("p", "some_product", 1.0)],
                Some(0.04),
            );
        }

        let ids: Vec<&str> = blocks.iter().map(|b| b.block_id.as_str()).collect();
        assert_eq!(ids, vec!["zulu", "alpha", "mike"]);
    }

    /// Seeding runs over the WHOLE block, not the group that opened it. Getting
    /// this wrong would seed a multi-product block from its first product alone
    /// — a portfolio too small to back the liabilities it carries, which shows
    /// up as a forced sale rather than as an error.
    #[test]
    fn seeding_runs_over_every_policy_in_the_block() {
        let mut blocks = Vec::new();
        let mut index = HashMap::new();

        add_group_to_block(
            &mut blocks,
            &mut index,
            "b".to_string(),
            vec![entry("p1", "a", 10_000.0)],
            Some(0.04),
        );
        add_group_to_block(
            &mut blocks,
            &mut index,
            "b".to_string(),
            vec![entry("p2", "c", 30_000.0)],
            Some(0.04),
        );

        seed_block_portfolios(&mut blocks);

        // 105% of 40,000, not of the 10,000 the first group brought.
        assert!(
            (blocks[0].asset_portfolio.cash - 42_000.0).abs() < 1e-6,
            "seeded {} — expected 42,000",
            blocks[0].asset_portfolio.cash
        );
    }

    /// Each product keeps ITS OWN credited rate, and the one that opened the
    /// block does not speak for the rest.
    ///
    /// Phase 1a pinned the opposite — first group wins — and said in the test
    /// name that it was a placeholder. This is the replacement, and the reason
    /// it matters is that crediting is a product promise: two products sharing
    /// a portfolio may have different guarantees and different spreads, and
    /// putting them in one block must not quietly re-credit either.
    #[test]
    fn each_product_keeps_its_own_credited_rate() {
        let mut blocks = Vec::new();
        let mut index = HashMap::new();

        add_group_to_block(
            &mut blocks,
            &mut index,
            "b".to_string(),
            vec![entry("p1", "a", 1.0)],
            Some(0.04),
        );
        add_group_to_block(
            &mut blocks,
            &mut index,
            "b".to_string(),
            vec![entry("p2", "c", 1.0)],
            Some(0.09),
        );

        assert_eq!(blocks.len(), 1, "still one block");
        assert_eq!(blocks[0].credited_rates["a"], 0.04);
        assert_eq!(blocks[0].credited_rates["c"], 0.09);
    }

    /// The block summary is the account-value-WEIGHTED credited rate, not the
    /// mean of the promises.
    ///
    /// It is what `MonthlyBlockResult.credited_rate` carries and therefore what
    /// `net_spread()` is computed from, so an unweighted mean would report a
    /// ten-policy product and a ten-thousand-policy product as equal partners
    /// in a margin figure.
    #[test]
    fn the_block_summary_rate_is_weighted_by_account_value() {
        let mut blocks = Vec::new();
        let mut index = HashMap::new();

        // 3 parts at 8%, 1 part at 4% → 7%. The plain mean would be 6%.
        add_group_to_block(
            &mut blocks,
            &mut index,
            "b".to_string(),
            vec![entry("p1", "rich", 30_000.0)],
            Some(0.08),
        );
        add_group_to_block(
            &mut blocks,
            &mut index,
            "b".to_string(),
            vec![entry("p2", "small", 10_000.0)],
            Some(0.04),
        );

        let summary = blocks[0].weighted_credited_rate();
        assert!(
            (summary - 0.07).abs() < 1e-12,
            "weighted rate was {summary}, expected 0.07 (the plain mean is 0.06)"
        );
    }

    /// Every product present gets its history extended, and the block keeps one
    /// summary series alongside. A product whose history skipped a month would
    /// read a later reset against the wrong prior rate.
    #[test]
    fn pushing_rates_extends_every_products_history() {
        let mut blocks = Vec::new();
        let mut index = HashMap::new();
        add_group_to_block(
            &mut blocks,
            &mut index,
            "b".to_string(),
            vec![entry("p1", "a", 1.0), entry("p2", "c", 1.0)],
            Some(0.05),
        );

        blocks[0].push_credited_rates();
        blocks[0].credited_rates.insert("a".to_string(), 0.06);
        blocks[0].push_credited_rates();

        assert_eq!(blocks[0].credited_rate_histories["a"], vec![0.05, 0.06]);
        assert_eq!(blocks[0].credited_rate_histories["c"], vec![0.05, 0.05]);
        assert_eq!(
            blocks[0].credited_rate_history.len(),
            2,
            "one summary/month"
        );
    }
}

#[cfg(test)]
mod guarantee_schedule_tests {
    //! The premium-funding guarantee's schedule is wired onto the run path;
    //! a missing table is said out loud, and a bound table that stops
    //! inside the guarantee period refuses to load rather than letting the
    //! lookup past its end pass the test for free.
    use super::*;
    use actuarial_math::common::rate_table::RateTableBuilder;
    use actuarial_math::mortality::{MortalityTable, PrecomputedMortalityTable};
    use flexible_engine::NoLapseGuaranteeSpec;
    use flexible_engine::product_config::NlgTestFrequency;

    fn product(nlg_type: NlgType, guarantee_months: Option<u32>) -> UniversalLifeProduct {
        let mut ul = UniversalLifeProduct::new("GUL", 35, 100_000.0, 0.0).with_maturity_age(121);
        ul.nlg = Some(NoLapseGuaranteeSpec {
            enabled: true,
            nlg_type,
            catch_up_allowed: false,
            test_frequency: NlgTestFrequency::Monthly,
            accumulate_with_interest: false,
            accumulation_rate_monthly: 0.0,
            schedule_table_name: "required_premium".to_string(),
            shadow_accounts: Vec::new(),
            cg_buckets: None,
            guarantee_months,
        });
        ul.resolved_tables_current
            .insert("nlg_schedule".to_string(), "required_premium".to_string());
        ul
    }

    /// A schedule for issue age 35, policy years 1..=`years`.
    fn registry(years: u32) -> RateTableRegistry {
        let mut registry = RateTableRegistry::new();
        registry.add_table(
            RateTableBuilder::new("required_premium")
                .add_dimension("Issue_Age", 35, 35)
                .add_dimension("Policy_Year", 1, years)
                .build_with_fill(1_000.0)
                .unwrap(),
        );
        registry
    }

    fn mortality() -> MortalityAssumptionSet {
        let table = MortalityTable::new(vec![0.001; 66 * 100], 20, 85, 100, 0);
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &table,
            &[],
        ))
    }

    #[test]
    fn a_covering_schedule_is_attached() {
        let (registry, mortality) = (registry(20), mortality());
        let fa = with_guarantee_schedule(
            FlexibleAssumptions::new(&mortality, 0.04),
            &product(NlgType::PremiumFunding, Some(240)),
            &registry,
            &mut HashSet::new(),
        )
        .unwrap();
        assert!(fa.nlg_schedule.is_some());
    }

    #[test]
    fn a_schedule_ending_inside_the_period_refuses() {
        let (registry, mortality) = (registry(10), mortality());
        let err = with_guarantee_schedule(
            FlexibleAssumptions::new(&mortality, 0.04),
            &product(NlgType::PremiumFunding, Some(240)),
            &registry,
            &mut HashSet::new(),
        )
        .map(|_| ())
        .unwrap_err()
        .to_string();
        assert!(err.contains("policy year 11"), "got: {err}");
        // To maturity needs every year to age 121, not just the first 20.
        let err = with_guarantee_schedule(
            FlexibleAssumptions::new(&mortality, 0.04),
            &product(NlgType::PremiumFunding, None),
            &self::registry(20),
            &mut HashSet::new(),
        )
        .map(|_| ())
        .unwrap_err()
        .to_string();
        assert!(err.contains("policy year 21"), "got: {err}");
    }

    #[test]
    fn a_hybrid_needs_the_schedule_only_for_its_premium_funding_years() {
        let (registry, mortality) = (registry(5), mortality());
        let fa = with_guarantee_schedule(
            FlexibleAssumptions::new(&mortality, 0.04),
            &product(NlgType::Hybrid { early_years: 5 }, None),
            &registry,
            &mut HashSet::new(),
        )
        .unwrap();
        assert!(fa.nlg_schedule.is_some());
    }

    fn basic_product(table: Option<&str>) -> UniversalLifeProduct {
        let mut ul = UniversalLifeProduct::new("UL", 35, 100_000.0, 0.0);
        ul.basic_nlg = Some(flexible_engine::BasicNoLapseGuaranteeSpec {
            period_months: 60,
            rate_table_name: table.map(str::to_string),
        });
        ul
    }

    #[test]
    fn the_basic_guarantee_table_must_exist_and_cover_the_issue_age() {
        let mortality = mortality();
        let mut registry = RateTableRegistry::new();
        registry.add_table(
            RateTableBuilder::new("mmp")
                .add_dimension("Issue_Age", 30, 40)
                .build_with_fill(0.6)
                .unwrap(),
        );
        let attach = |ul: &UniversalLifeProduct| {
            with_guarantee_tables(
                FlexibleAssumptions::new(&mortality, 0.04),
                ul,
                &registry,
                &mut HashSet::new(),
            )
            .map(|fa| fa.basic_nlg_mmp_table.is_some())
        };
        assert!(attach(&basic_product(Some("mmp"))).unwrap());
        assert!(!attach(&basic_product(None)).unwrap(), "no table named");
        let missing = attach(&basic_product(Some("absent")))
            .unwrap_err()
            .to_string();
        assert!(missing.contains("basic guarantee table"), "got: {missing}");
        let mut old = basic_product(Some("mmp"));
        old.issue_age = 45;
        let uncovered = attach(&old).unwrap_err().to_string();
        assert!(uncovered.contains("issue age 45"), "got: {uncovered}");
    }

    #[test]
    fn an_inforce_policy_states_its_own_minimum_or_takes_the_table_at_its_face() {
        let table = RateTableBuilder::new("mmp")
            .add_dimension("Issue_Age", 35, 35)
            .build_with_fill(0.6)
            .unwrap();
        let cref = |mmp| ContractRef {
            policy_id: 1,
            face_amount: 250_000.0,
            annual_premium: 3_000.0,
            premium_mode: Some(12),
            issue_date: "2020-01-01".to_string(),
            loan_balance: 500.0,
            loan_accrued_interest: 0.0,
            minimum_monthly_premium: mmp,
            fund_value: 0.0,
            premium_offset: false,
            par_wl: None,
            loan: None,
            fixed_annuity: None,
            va_inforce: None,
            rila_inforce: None,
            inforce: None,
        };
        let ul = basic_product(Some("mmp"));
        let stated = basic_guarantee_state(&ul, &cref(Some(67.33)), Some(&table), 1)
            .unwrap()
            .unwrap();
        assert_eq!(stated.minimum_monthly_premium, 67.33);
        assert_eq!(
            stated.loan_at_start, 500.0,
            "loan increase measured from here"
        );
        let fallback = basic_guarantee_state(&ul, &cref(None), Some(&table), 1)
            .unwrap()
            .unwrap();
        assert_eq!(
            fallback.minimum_monthly_premium, 150.0,
            "0.60 per $1,000 of $250K"
        );
        assert!(
            basic_guarantee_state(&ul, &cref(None), None, 1)
                .unwrap()
                .is_none()
        );
    }

    /// A UL product resolves its Minimum Monthly Premium table
    /// by the policy's sex and class, like its COI rate manual.
    #[test]
    fn ul_standard_resolves_its_minimum_premium_by_sex_and_class() {
        const UL_MMP_TOML: &str = r#"
corridor_factors_table = "corridor_factors"

[product]
product_id = "UL_Synthetic_MMP"
product_code = "UL_BASIC"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.04

[constraints]
issue_age = [20, 80]
face_amount = [25_000.0, 10_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 12

[[charges]]
name = "policy_fee"
amount = 120.0
frequency = "Annual"
basis = "Flat"

[[rate_table_mappings]]
role = "coi"
table = "coi"

[basic_no_lapse_guarantee]
period_months = 60
minimum_monthly_premium_table = "ul_standard_mmp"
"#;
        let tmp = tempfile::tempdir().unwrap();
        let coi_dir = tmp.path().join("coi");
        let mmp_dir = tmp.path().join("ul_standard_mmp");
        let corr_dir = tmp.path().join("corridor");
        for d in [&coi_dir, &mmp_dir, &corr_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            coi_dir.join("set.toml"),
            "name = \"coi\"\ncategorical = [\"Gender\", \"Risk_Class\"]\n\
             [[table]]\nfile = \"table.csv\"\nGender = [\"M\", \"F\"]\n\
             Risk_Class = [\"SPF\", \"PF\", \"NS\", \"PSM\", \"SM\"]\n",
        )
        .unwrap();
        let mut coi_csv = String::from("Issue_Age,Policy_Year,Rate\n");
        for yr in 1..=86u32 {
            let x = (35 + yr - 1) as f64;
            let q = (0.0003 + 0.00012 * (0.096 * (x - 20.0)).exp()).min(1.0);
            coi_csv.push_str(&format!("35,{yr},{:.6}\n", (1000.0 * 1.15 * q).min(500.0)));
        }
        std::fs::write(coi_dir.join("table.csv"), coi_csv).unwrap();
        std::fs::write(
            mmp_dir.join("set.toml"),
            "name = \"ul_standard_mmp\"\ncategorical = [\"Gender\", \"Risk_Class\"]\n\
             [[table]]\nfile = \"m_ns.csv\"\nGender = \"M\"\nRisk_Class = \"NS\"\n\
             [[table]]\nfile = \"m_sm.csv\"\nGender = \"M\"\nRisk_Class = \"SM\"\n\
             [[table]]\nfile = \"f_ns.csv\"\nGender = \"F\"\nRisk_Class = \"NS\"\n",
        )
        .unwrap();
        std::fs::write(mmp_dir.join("m_ns.csv"), "Issue_Age,Rate\n35,0.74\n").unwrap();
        std::fs::write(mmp_dir.join("m_sm.csv"), "Issue_Age,Rate\n35,0.78\n").unwrap();
        std::fs::write(mmp_dir.join("f_ns.csv"), "Issue_Age,Rate\n35,0.74\n").unwrap();
        std::fs::copy(
            "data/tables/corridor/corridor_factors.csv",
            corr_dir.join("corridor_factors.csv"),
        )
        .unwrap();

        let lib = flexible_engine::valuation_method::ValuationMethodLibrary::from_directory(
            std::path::Path::new("data/valuation-methods"),
        )
        .unwrap();
        let mut cfg: flexible_engine::product_config::ProductConfigFile =
            toml::from_str(UL_MMP_TOML).unwrap();
        cfg.hydrate_with_library(&lib).unwrap();
        let registry = RateTableRegistry::from_directory(tmp.path()).unwrap();
        let mortality = mortality();
        let rate = |gender: &str, class: &str| {
            let ul = cfg
                .build_with_registry(
                    flexible_engine::product_config::PolicyInputs {
                        issue_age: 35,
                        face_amount: 100_000.0,
                        target_premium: 0.0,
                        db_option: None,
                        premium_mode: None,
                        characteristics: HashMap::from([
                            ("Gender".into(), gender.into()),
                            ("Risk_Class".into(), class.into()),
                        ]),
                    },
                    &registry,
                )
                .unwrap();
            assert_eq!(ul.basic_nlg.as_ref().unwrap().period_months, 60);
            with_guarantee_tables(
                FlexibleAssumptions::new(&mortality, 0.04),
                &ul,
                &registry,
                &mut HashSet::new(),
            )
            .unwrap()
            .basic_nlg_mmp_table
            .unwrap()
            .get(&[35])
            .unwrap()
        };
        assert_eq!(rate("M", "NS"), 0.74);
        assert_eq!(rate("M", "SM"), 0.78);
        assert_eq!(rate("F", "NS"), 0.74);
    }

    #[test]
    fn a_missing_schedule_warns_once_and_runs_without() {
        let (registry, mortality) = (RateTableRegistry::new(), mortality());
        let ul = product(NlgType::PremiumFunding, None);
        let mut warned = HashSet::new();
        for _ in 0..2 {
            let fa = with_guarantee_schedule(
                FlexibleAssumptions::new(&mortality, 0.04),
                &ul,
                &registry,
                &mut warned,
            )
            .unwrap();
            assert!(fa.nlg_schedule.is_none());
        }
        assert_eq!(warned, HashSet::from(["GUL".to_string()]));
    }

    #[test]
    fn seed_va_opening_state_uses_inforce_va_bases_and_subaccount_split() {
        use actuarial_math::annuity::{
            FeeFrequency, GlwbSpec, GmdbSpec, RebalancingCadence, SeparateAccountOption,
            VaProductTemplate,
        };
        use flexible_engine::AssetClass;

        let tpl = VaProductTemplate {
            product_code: "VAMC_DBWB".into(),
            me_rate: 0.02,
            admin_rate: 0.0,
            surrender_charge: vec![],
            free_withdrawal_pct: 0.0,
            gmdb: Some(GmdbSpec::rop(0.0025)),
            glwb: Some(GlwbSpec {
                fee_rate: 0.0065,
                fee_frequency: FeeFrequency::Monthly,
                fee_basis: actuarial_math::annuity::FeeBasis::BenefitBase,
                growth: actuarial_math::annuity::BenefitBaseGrowth::ReturnOfPremium,
                finite_balance: false,
                withdrawal_start_age: 20,
                for_life_min_age: 20,
                gawa_grid: vec![(0, 0.05)],
            }),
            gmab: None,
            gmmb: None,
            gmib: None,
            options: vec![
                SeparateAccountOption {
                    class: AssetClass::Equity,
                    expense_annual: 0.004,
                    gross_return_annual: 0.0844,
                },
                SeparateAccountOption {
                    class: AssetClass::FixedIncome,
                    expense_annual: 0.008,
                    gross_return_annual: 0.0457,
                },
            ],
            default_allocation: HashMap::from([
                (AssetClass::Equity, 0.6),
                (AssetClass::FixedIncome, 0.4),
            ]),
            rebalancing: RebalancingCadence::Never,
        };

        let bucket = (
            80_000.0,
            HashMap::from([(AssetClass::Equity, 0.75), (AssetClass::FixedIncome, 0.25)]),
        );
        let detail = crate::contracts::VaInforceDetail {
            contract_value: 80_000.0,
            gmdb_base: 110_000.0,
            gmwb_base: 105_000.0,
            gmab_base: 0.0,
            ..Default::default()
        };

        let issue = NaiveDate::from_ymd_opt(2005, 6, 1).unwrap();
        // In-the-money DB VA contract preserves historical guarantee bases,
        // seeds `initial_*_base` from original single premium (C5), and keeps
        // subaccount split.
        let (av, st, fb) =
            seed_va_opening_state(&tpl, Some(&bucket), Some(detail), 55, issue, 100_000.0, 61);
        assert_eq!(av, Some(80_000.0));
        assert_eq!(st.account_value, 80_000.0);
        assert_eq!(st.gmdb_base, 110_000.0);
        assert_eq!(st.gwb, 105_000.0);
        assert_eq!(st.initial_gmdb_base, 100_000.0);
        assert_eq!(st.initial_gwb_base, 100_000.0);
        assert!(!st.has_withdrawn);
        assert_eq!(st.subaccounts(), &[60_000.0, 20_000.0]);
        assert_eq!(fb.total(), 0);

        // C5 + H1 (#495): cumulative_withdrawals > 0 sets has_withdrawn = true AND
        // seeds gawa_pct / gawa / gawa_remaining on lifetime GLWB across both
        // bucketed and non-bucketed positive-AV branches so annuities never pay $0.
        let withdrawn_detail = crate::contracts::VaInforceDetail {
            cumulative_withdrawals: 5_000.0,
            ..detail
        };
        let (_, st_wd, fb_wd) = seed_va_opening_state(
            &tpl,
            Some(&bucket),
            Some(withdrawn_detail),
            55,
            issue,
            100_000.0,
            61,
        );
        assert!(st_wd.has_withdrawn);
        assert!((st_wd.gawa_pct - 0.05).abs() < 1e-12);
        assert!((st_wd.gawa - 0.05 * 105_000.0).abs() < 1e-6);
        assert!((st_wd.gawa_remaining - 0.05 * 105_000.0).abs() < 1e-6);
        assert_eq!(fb_wd.glwb_gawa_rate_defaulted, 1);
        assert_eq!(fb_wd.total(), 1);

        // Non-bucketed positive-AV branch with per-policy withdrawal rate override.
        let withdrawn_override = crate::contracts::VaInforceDetail {
            gmwb_withdrawal_rate: Some(0.06),
            ..withdrawn_detail
        };
        let (_, st_wd_nb, fb_wd_nb) = seed_va_opening_state(
            &tpl,
            None,
            Some(withdrawn_override),
            55,
            issue,
            100_000.0,
            61,
        );
        assert!(st_wd_nb.has_withdrawn);
        assert!((st_wd_nb.gawa_pct - 0.06).abs() < 1e-12);
        assert!((st_wd_nb.gawa - 0.06 * 105_000.0).abs() < 1e-6);
        assert!((st_wd_nb.gawa_remaining - 0.06 * 105_000.0).abs() < 1e-6);
        assert_eq!(fb_wd_nb.glwb_gawa_rate_defaulted, 0);
        assert_eq!(fb_wd_nb.total(), 0);

        // CSV VA contract (no inforce_va detail) defaults missing rider bases to
        // opening account value and records the fallback counts so callers warn.
        let (av_csv, st_csv, fb_csv) =
            seed_va_opening_state(&tpl, Some(&bucket), None, 55, issue, 100_000.0, 61);
        assert_eq!(av_csv, Some(80_000.0));
        assert_eq!(st_csv.gmdb_base, 80_000.0);
        assert_eq!(st_csv.gwb, 80_000.0);
        assert_eq!(fb_csv.gmdb, 1);
        assert_eq!(fb_csv.glwb, 1);
        assert_eq!(fb_csv.total(), 2);

        // DB VA contract without buckets falls back to contract_value + default_allocation.
        let (av_nb, st_nb, fb_nb) =
            seed_va_opening_state(&tpl, None, Some(detail), 55, issue, 100_000.0, 61);
        assert_eq!(av_nb, Some(80_000.0));
        assert_eq!(st_nb.gmdb_base, 110_000.0);
        assert_eq!(st_nb.gwb, 105_000.0);
        assert_eq!(st_nb.subaccounts(), &[48_000.0, 32_000.0]);
        assert_eq!(fb_nb.total(), 0);

        // Already-depleted DB VA contract (AV = 0, GWB > 0) opens directly into GLWB payout.
        let depleted_detail = crate::contracts::VaInforceDetail {
            contract_value: 0.0,
            gmdb_base: 255_386.69,
            gmwb_base: 76_616.01,
            gmab_base: 0.0,
            ..Default::default()
        };
        let (av_dep, st_dep, fb_dep) =
            seed_va_opening_state(&tpl, None, Some(depleted_detail), 59, issue, 100_000.0, 61);
        assert_eq!(av_dep, Some(0.0));
        assert!(st_dep.depleted);
        assert!(st_dep.has_withdrawn);
        assert!((st_dep.gawa - 0.05 * 76_616.01).abs() < 1e-6);
        assert_eq!(st_dep.subaccounts(), &[0.0, 0.0]);
        assert_eq!(fb_dep.base_total(), 0);
        assert_eq!(fb_dep.glwb_gawa_rate_defaulted, 1);
        assert_eq!(fb_dep.total(), 1);

        // C1: NULL finite gmwb_balance defaults to gwb (not 0.0) and increments
        // gmwb_balance_null; explicit Some(0.0) stays exhausted without fallback;
        // invalid maturity_date <= issue_date increments maturity_date_defaulted.
        let mut finite_tpl = tpl.clone();
        finite_tpl.glwb.as_mut().unwrap().finite_balance = true;
        let null_bal = crate::contracts::VaInforceDetail {
            contract_value: 80_000.0,
            gmdb_base: 100_000.0,
            gmwb_base: 105_000.0,
            gmwb_balance: None,
            maturity_date: Some(NaiveDate::from_ymd_opt(2004, 1, 1).unwrap()), // invalid < issue
            ..Default::default()
        };
        let (_, st_null, fb_null) = seed_va_opening_state(
            &finite_tpl,
            Some(&bucket),
            Some(null_bal),
            55,
            issue,
            0.0, // missing original premium -> initial_base_from_valuation
            61,
        );
        assert_eq!(st_null.gmwb_balance, 105_000.0);
        assert_eq!(fb_null.gmwb_balance_null, 1);
        assert_eq!(fb_null.maturity_date_defaulted, 1);
        assert_eq!(fb_null.initial_base_from_valuation, 1);

        let zero_bal = crate::contracts::VaInforceDetail {
            gmwb_balance: Some(0.0),
            maturity_date: Some(NaiveDate::from_ymd_opt(2020, 6, 1).unwrap()),
            ..null_bal
        };
        let (_, st_zero, fb_zero) = seed_va_opening_state(
            &finite_tpl,
            Some(&bucket),
            Some(zero_bal),
            55,
            issue,
            100_000.0,
            61,
        );
        assert_eq!(st_zero.gmwb_balance, 0.0);
        assert_eq!(fb_zero.gmwb_balance_null, 0);
        assert_eq!(fb_zero.maturity_date_defaulted, 0);
        assert_eq!(fb_zero.initial_base_from_valuation, 0);
    }

    #[test]
    fn vamc_scenario_presets_parse_and_validate() {
        const VA_RW_BENCHMARK_TOML: &str = r#"
correlation = [[1.0, -0.3, 0.0], [-0.3, 1.0, 0.1], [0.0, 0.1, 1.0]]
initial_factors = [0.015, 0.010, 0.005]
credit_spread = 0.01
projection_months = 720
num_scenarios = 1000
seed = 20250101
tenors = [3, 12, 24, 60, 120, 360]

[[factors]]
kappa = 0.12
theta = 0.020
sigma = 0.015

[[factors]]
kappa = 0.5
theta = 0.010
sigma = 0.010

[[factors]]
kappa = 1.0
theta = 0.005
sigma = 0.005

[asset_classes]
class_correlations = [
    [1.0, 0.75, -0.10],
    [0.75, 1.0, -0.10],
    [-0.10, -0.10, 1.0],
]

[[asset_classes.classes]]
class = "Equity"
correlation_with_factors = [0.0, 0.0, 0.0]
initial_value = 1.0

[asset_classes.classes.model.Gbm]
mu = 0.08
sigma = 0.16

[[asset_classes.classes]]
class = "InternationalEquity"
correlation_with_factors = [0.0, 0.0, 0.0]
initial_value = 1.0

[asset_classes.classes.model.Gbm]
mu = 0.07
sigma = 0.18

[[asset_classes.classes]]
class = "FixedIncome"
correlation_with_factors = [0.0, 0.0, 0.0]
initial_value = 1.0

[asset_classes.classes.model.Gbm]
mu = 0.04
sigma = 0.04

[[asset_classes.classes]]
class = "MoneyMarket"
correlation_with_factors = [0.0, 0.0, 0.0]
initial_value = 1.0

[asset_classes.classes.model.RateDerived]
kind = "ShortRate"

[floor]
mode = "full_truncation"
"#;
        const VA_RN_BENCHMARK_TOML: &str = r#"
correlation = [[1.0, -0.3, 0.0], [-0.3, 1.0, 0.1], [0.0, 0.1, 1.0]]
initial_factors = [0.020, 0.008, 0.004]
credit_spread = 0.01
projection_months = 720
num_scenarios = 1000
seed = 20250101
tenors = [3, 12, 24, 60, 120, 360]
measure = "risk_neutral"

[[factors]]
kappa = 0.15
theta = 0.025
sigma = 0.015

[[factors]]
kappa = 0.5
theta = 0.012
sigma = 0.010

[[factors]]
kappa = 1.0
theta = 0.008
sigma = 0.005

[equity]
mu = 0.03
sigma = 0.16
initial_value = 1.0
correlation_with_factors = [-0.15, 0.0, 0.0]

[floor]
mode = "full_truncation"

[curve_construction]
mode = "independent"
"#;
        let load = |label: &str, raw: &str| {
            let cfg: actuarial_math::scenario::ScenarioConfig =
                toml::from_str(raw).unwrap_or_else(|e| panic!("failed to parse {label}: {e}"));
            cfg.validate()
                .unwrap_or_else(|e| panic!("failed to validate {label}: {e}"));
            assert_eq!(cfg.projection_months, 720, "{label} horizon");
            cfg
        };
        let rw = load("va_rw_benchmark", VA_RW_BENCHMARK_TOML);
        assert!(
            rw.asset_classes.is_some(),
            "va_rw_benchmark must define multi-asset-class models"
        );
        let rn = load("va_rn_benchmark", VA_RN_BENCHMARK_TOML);
        assert!(
            rn.equity.is_some(),
            "va_rn_benchmark must define risk-neutral equity dynamics"
        );
        assert_eq!(rn.measure, actuarial_math::scenario::Measure::RiskNeutral);
    }

    #[test]
    fn default_va_stochastic_basis_name_tracks_cte_level() {
        assert_eq!(default_va_stochastic_basis_name(0.70), "ag43_cte70");
        assert_eq!(default_va_stochastic_basis_name(0.95), "ag43_cte95");
        assert_eq!(default_va_stochastic_basis_name(0.80), "ag43_cte80");
        assert_eq!(default_va_stochastic_basis_name(0.0), "ag43_cte0");
    }

    #[test]
    fn apply_initial_portfolios_preserves_and_scales_swaps_on_positive_av_blocks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let csv_path = dir.path().join("holdings.csv");
        std::fs::write(
            &csv_path,
            "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest,swap_direction,swap_floating_spread,swap_reset_months\n\
             SWAP-001,5yr Pay-Fixed IR Swap,IRS,1,100000000,0.035,2031-01-15,0,1250000,0,PayFixed,0.0,3\n\
             912828ZT0,US Treasury 2.5%,USGovt,1,5000000,0.025,2030-06-30,4975000,5050000,25000,,,\n",
        )
        .unwrap();

        let mk_block = |id: &str, av: f64| {
            let mut state = PolicyState::with_details(av, 100_000.0, 45);
            state.inforce = 1.0;
            BlockState {
                block_id: id.to_string(),
                asset_portfolio: AssetPortfolio::new(0.0),
                policies: vec![PolicyStateEntry {
                    policy_id: format!("P_{id}"),
                    state,
                    product_key: "UL".to_string(),
                    product_id: "UL".to_string(),
                    overrides: PolicyOverrides {
                        face_amount: 100_000.0,
                        annual_premium: 0.0,
                        premium_mode: None,
                        minimum_monthly_premium: None,
                    },
                    issue_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                    vul_returns: None,
                    contract: insurance_core::alm::ContractState::None,
                }],
                credited_rates: std::collections::BTreeMap::new(),
                earned_rate_history: Vec::new(),
                credited_rate_history: Vec::new(),
                credited_rate_histories: std::collections::BTreeMap::new(),
                dividend_scales: Default::default(),
                month_results: Vec::new(),
            }
        };
        let mut blocks = vec![mk_block("b1", 25_000.0), mk_block("b2", 75_000.0)];

        let cfg = RunConfig {
            holdings_file: Some(csv_path.to_string_lossy().to_string()),
            ..Default::default()
        };
        let schedules = LoadedReserveSchedules {
            fixed: HashMap::new(),
            iswl: HashMap::new(),
            par_wl: HashMap::new(),
            par_wl_spreads: HashMap::new(),
            cross_form_checks: Vec::new(),
            inapplicable_comparisons: Vec::new(),
            cross_form_violations: Vec::new(),
        };
        let writer = rips::engine::ProgressWriter::new();

        let mut rec = crate::replay::RecordedInputDependencies::default();
        apply_initial_portfolios(
            &cfg,
            dir.path(),
            true,
            &mut blocks,
            &schedules,
            &writer,
            &mut rec,
        )
        .expect("apply_initial_portfolios must succeed");

        assert_eq!(
            blocks[0].asset_portfolio.swaps.len(),
            1,
            "positive-AV block b1 must keep interest-rate swaps"
        );
        assert_eq!(
            blocks[1].asset_portfolio.swaps.len(),
            1,
            "positive-AV block b2 must keep interest-rate swaps"
        );
        assert!(
            (blocks[0].asset_portfolio.swaps[0].notional - 25_000_000.0).abs() < 1e-6,
            "b1 swap notional should scale by 0.25, got {}",
            blocks[0].asset_portfolio.swaps[0].notional
        );
        assert!(
            (blocks[1].asset_portfolio.swaps[0].notional - 75_000_000.0).abs() < 1e-6,
            "b2 swap notional should scale by 0.75, got {}",
            blocks[1].asset_portfolio.swaps[0].notional
        );
    }

    #[test]
    fn load_bucket_maps_propagates_missing_and_malformed_csv_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            load_bucket_maps(Some(&dir.path().join("missing.csv"))).is_err(),
            "missing buckets_file must fail loudly"
        );
        let bad_csv = dir.path().join("bad_buckets.csv");
        std::fs::write(
            &bad_csv,
            "policy_id,bucket_type,value\nnot_a_number,Fixed,abc\n",
        )
        .unwrap();
        assert!(
            load_bucket_maps(Some(&bad_csv)).is_err(),
            "malformed buckets_file must fail loudly"
        );
    }

    #[test]
    fn parse_contract_issue_date_rejects_malformed_dates() {
        let default_date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        assert_eq!(
            parse_contract_issue_date(42, "2020-06-15", default_date).unwrap(),
            NaiveDate::from_ymd_opt(2020, 6, 15).unwrap()
        );
        assert_eq!(
            parse_contract_issue_date(42, "", default_date).unwrap(),
            default_date
        );
        let err = parse_contract_issue_date(42, "not-a-date", default_date).unwrap_err();
        assert!(err.to_string().contains("policy 42"));
    }
}
