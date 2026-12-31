//! Shared composable projection pipeline stages (Wave 4 / D1).
//!
//! Both single-scenario (`projection::run_projection`) and multi-scenario
//! (`scenarios::project_against_scenarios`) entry points share the same
//! data-loading, block-composition, assumption-resolution, and ALM-asset
//! setup stages. Keeping them in one place eliminates ~300 lines of
//! duplicated setup and guarantees both paths stay in lockstep.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use actuarial_math::common::RateTableRegistry;
use anyhow::{Context, Result, anyhow, bail};
use chrono::{NaiveDate, Utc};
use flexible_engine::InnerLoopFrequency;
use flexible_engine::assumptions::{AssembledAssumptions, AssumptionResolver};
use flexible_engine::discount_spec::DiscountSpec;
use flexible_engine::earned_rate_spec::EarnedRateSpec;
use flexible_engine::fund_bucket::BucketedAccountValue;
use flexible_engine::reserve_recipe::ReserveRecipe;
use flexible_engine::valuation_assumptions::ValuationAssumptionRegistry;
use insurance_core::alm::{
    AlmOrchestrator, AlmParallelConfig, AssetModel, BEST_ESTIMATE_BASIS, CreditedRateStrategy,
    GradedCreditSpreads, YieldCurve, evaluate_phny,
};
use insurance_core::clickhouse_client::ClickhouseClientImpl;
use rips::engine::{InnerLoopRunConfig, ProgressEvent, ProgressWriter, RunConfig, TimingBreakdown};

use crate::affinity::{AffinityGroup, BlockComposition, load_block_composition_with_bytes};
use crate::alm_setup::{
    LoadedReserveSchedules, OuterResolutionParams, PerProductOuter, VulAllocMap,
    build_loaded_reserve_schedules, load_bucket_maps_from_bytes, load_run_products_from_snapshot,
    resolve_per_product_outer,
};
use crate::assets::{
    NaerDivergence, build_asset_models, build_strategies, check_naer_consistency,
    check_reinvestment_config, load_credit_spreads, reinvestment_mode_labels,
    unknown_reinvestment_override_keys,
};
use crate::contracts::{
    Contract, DbContractConfig, load_contract_snapshot_from_bytes, load_contracts_from_bytes,
    load_inforce_from_db, resolve_audit_set, serialize_contract_snapshot_v1,
};
use crate::engine_cache::EngineCache;
use crate::fixed_annuity_setup::{Withdrawals, load_withdrawals_from_bytes};
use crate::product_catalog::{ProductCatalog, ProductDeclaration};

/// Stage 0: Read, deserialize, and validate a [`RunConfig`] JSON file once,
/// returning both the parsed config and the exact raw JSON text read so replay
/// capture pins the same bytes used for execution (#849).
pub(crate) fn load_and_validate_run_config_with_raw(
    config_path: &Path,
) -> Result<(RunConfig, String)> {
    let contents = std::fs::read_to_string(config_path)
        .with_context(|| format!("Cannot read config file {:?}", config_path))?;
    let run_config: RunConfig = serde_json::from_str(&contents).context("Invalid config JSON")?;
    run_config
        .reject_unsupported()
        .map_err(|e| anyhow!("{e}"))?;
    Ok((run_config, contents))
}

/// Stage 0: Read, deserialize, and validate a [`RunConfig`] JSON file.
pub(crate) fn load_and_validate_run_config(config_path: &Path) -> Result<RunConfig> {
    load_and_validate_run_config_with_raw(config_path).map(|(cfg, _)| cfg)
}

/// Loaded, validated, and SHA-256-hashed reinsurance treaty configuration
/// (`spec/reinsurance-engine-wiring` REQ-501, #447).
pub(crate) struct LoadedReinsurance {
    pub config_path: String,
    pub config_hash: String,
    pub config: actuarial_math::reinsurance::ReinsuranceConfig,
}

/// Output of Stage 1 ([`load_projection_inputs`]): all loaded tables,
/// contracts, products, affinity groups, outer assumptions, and reserve
/// schedules needed by both single-scenario and multi-scenario runs.
pub(crate) struct LoadedProjectionInputs {
    pub registry: Arc<RateTableRegistry>,
    pub assumption_registry: Arc<ValuationAssumptionRegistry>,
    pub manifest_inputs: Result<Arc<actuarial_math::common::manifest::ManifestInputs>, String>,
    pub contracts: Vec<Contract>,
    pub audit_set: HashSet<String>,
    pub catalog: ProductCatalog,
    pub bucket_map: HashMap<u64, BucketedAccountValue>,
    pub vul_alloc_map: VulAllocMap,
    pub withdrawals: Withdrawals,
    pub groups: Vec<AffinityGroup>,
    pub per_outer: PerProductOuter,
    pub schedules: LoadedReserveSchedules,
    pub reinsurance: Option<LoadedReinsurance>,
    pub load_degradations: std::collections::BTreeMap<String, usize>,
    pub resolved_valuation_rules:
        BTreeMap<String, BTreeMap<String, actuarial_math::common::ResolvedValuationRule>>,
    pub product_mapping_config: Option<Arc<actuarial_math::product::ProductMappingConfig>>,
    pub product_mapping_bytes: Option<Arc<Vec<u8>>>,
    pub recorded_inputs: crate::replay::RecordedInputDependencies,
    pub static_replay_catalog: Arc<crate::engine_cache::StaticReplayCatalog>,
    pub static_load_metrics: crate::engine_cache::StaticAssetLoadMetrics,
}

impl LoadedProjectionInputs {
    /// Map each `product_id` to its accounting mapping code (if any).
    pub(crate) fn product_codes_by_product(&self) -> HashMap<String, String> {
        let in_groups: HashSet<&str> = self
            .groups
            .iter()
            .map(|g| g.key.product_id.as_str())
            .collect();
        self.catalog
            .declarations
            .iter()
            .filter(|(pid, decl)| {
                !matches!(decl, ProductDeclaration::UniversalLife(_))
                    || in_groups.contains(pid.as_str())
            })
            .filter_map(|(pid, decl)| {
                decl.accounting_product_code(pid)
                    .map(|code| (pid.clone(), code))
            })
            .collect()
    }
}

/// Stage 1: Load rate tables, assumption registry, contracts, product catalog,
/// optional buckets/withdrawals, block composition, affinity groups, outer-loop
/// assumptions, and fixed/ISWL/par-WL reserve schedules.
pub(crate) fn load_projection_inputs(
    run_config: &RunConfig,
    data_dir: &Path,
    writer: &ProgressWriter,
    emit_audit_and_groups_phase: bool,
    cache: &mut EngineCache,
) -> Result<LoadedProjectionInputs> {
    if !data_dir.exists() {
        bail!("Data directory {:?} does not exist", data_dir);
    }

    writer.phase(
        "loading_data",
        "Loading products, assumptions, and rate tables",
    );

    let static_assets = cache.get_or_load(data_dir)?;
    tracing::debug!(
        cache_hit = static_assets.cache_hit,
        data_dir = %data_dir.display(),
        "loaded static projection assets"
    );
    let registry = Arc::new(static_assets.registry.with_access_tracking());
    let assumption_registry = Arc::new(static_assets.assumption_registry.with_access_tracking());
    let method_library = static_assets.method_library;
    let manifest_inputs = static_assets.manifest_inputs;
    let product_files = static_assets.product_files;
    let static_replay_catalog = static_assets.static_replay_catalog;
    let static_load_metrics = static_assets.load_metrics;

    let mut recorded_inputs = crate::replay::RecordedInputDependencies::default();

    let (product_mapping_config, product_mapping_bytes) =
        match crate::alm_setup::resolve_product_mappings_path(run_config, data_dir)? {
            Some(pm_path) => {
                let raw_bytes = std::fs::read(&pm_path).with_context(|| {
                    format!("Cannot read product_mappings {}", pm_path.display())
                })?;
                let pm_text = std::str::from_utf8(&raw_bytes).with_context(|| {
                    format!("product_mappings {} is not valid UTF-8", pm_path.display())
                })?;
                let parsed = actuarial_math::product::ProductMappingConfig::parse(pm_text)
                    .map_err(|e| {
                        anyhow!("Cannot load product_mappings {}: {e}", pm_path.display())
                    })?;
                recorded_inputs.record_bytes(
                    "product_mappings",
                    actuarial_math::common::ArtifactRole::AccountMapping,
                    &["product_mappings"],
                    "config",
                    pm_path,
                    raw_bytes.clone(),
                    "content-addressed copy for product_mappings",
                );
                (Some(Arc::new(parsed)), Some(Arc::new(raw_bytes)))
            }
            None => (None, None),
        };
    let (contracts, db_vul_alloc_map, load_degradations) = match run_config.contract_source.as_str()
    {
        "database" => {
            writer.phase("loading_data", "Loading contracts from database");
            let loaded = load_inforce_from_db(&DbContractConfig {
                snapshot_value: run_config.contract_snapshot.as_deref(),
                products: &run_config.products,
            })
            .map_err(|e| anyhow!("Failed to load contracts from database: {}", e))?;
            let snapshot_bytes =
                serialize_contract_snapshot_v1(&loaded.contracts, Some(&loaded.vul_alloc_map))
                    .map_err(|e| anyhow!("Failed to snapshot database contracts: {e}"))?;
            recorded_inputs.record_logical_bytes(
                "db_contract_snapshot",
                actuarial_math::common::ArtifactRole::ContractSnapshot,
                "snapshots/contracts.v1.json",
                &["contract_file"],
                snapshot_bytes,
                "lossless versioned JSON snapshot of PostgreSQL contracts",
            );
            (
                loaded.contracts,
                Some(loaded.vul_alloc_map),
                loaded.load_degradations,
            )
        }
        "csv" => {
            let contract_file = run_config
                .contract_file
                .as_ref()
                .ok_or_else(|| anyhow!("contract_file is required for CSV source"))?;
            let contract_path = resolve_relative(data_dir, contract_file);
            let raw_bytes = std::fs::read(&contract_path)
                .map_err(|e| anyhow!("Failed to read contracts file {:?}: {}", contract_path, e))?;
            let loaded = load_contracts_from_bytes(&contract_path, &raw_bytes)
                .map_err(|e| anyhow!("Failed to load contracts: {}", e))?;
            recorded_inputs.record_bytes(
                "contract_snapshot",
                actuarial_math::common::ArtifactRole::ContractSnapshot,
                &["contract_file"],
                "snapshots",
                contract_path,
                raw_bytes,
                "content-addressed copy for contract_snapshot",
            );
            (loaded, None, std::collections::BTreeMap::new())
        }
        "snapshot" => {
            let contract_file = run_config
                .contract_file
                .as_ref()
                .ok_or_else(|| anyhow!("contract_file is required for snapshot source"))?;
            let contract_path = resolve_relative(data_dir, contract_file);
            let raw_bytes = std::fs::read(&contract_path).map_err(|e| {
                anyhow!(
                    "Failed to read contract snapshot {:?}: {}",
                    contract_path,
                    e
                )
            })?;
            let (loaded, db_vul) = load_contract_snapshot_from_bytes(&contract_path, &raw_bytes)
                .map_err(|e| anyhow!("Failed to load contract snapshot: {e}"))?;
            recorded_inputs.record_bytes(
                "contract_snapshot",
                actuarial_math::common::ArtifactRole::ContractSnapshot,
                &["contract_file"],
                "snapshots",
                contract_path,
                raw_bytes,
                "content-addressed copy for contract_snapshot",
            );
            (loaded, db_vul, std::collections::BTreeMap::new())
        }
        other => {
            bail!(
                "unsupported contract_source '{other}': expected \"csv\", \"database\", or \"snapshot\""
            );
        }
    };

    let audit_set = resolve_audit_set(&contracts, run_config.audit.as_ref());
    if emit_audit_and_groups_phase {
        writer.phase(
            "loading_data",
            &format!(
                "Loaded {} contracts ({} audit)",
                contracts.len(),
                audit_set.len()
            ),
        );
    } else {
        writer.phase(
            "loading_data",
            &format!("Loaded {} contracts", contracts.len()),
        );
    }

    let mut catalog = load_run_products_from_snapshot(
        run_config,
        &contracts,
        data_dir,
        &product_files,
        product_mapping_config.as_deref(),
        &method_library,
    )
    .map_err(|e| anyhow!("{e}"))?;
    writer.phase("loading_data", &catalog.phase_summary());

    let cohort_plan = crate::valuation_cohorts::resolve_valuation_cohorts(
        run_config,
        &contracts,
        &mut catalog,
        &method_library,
    )?;

    let buckets_path = run_config
        .buckets_file
        .as_ref()
        .map(|rel| resolve_relative(data_dir, rel));
    let buckets_bytes = match buckets_path.as_deref() {
        Some(bp) => Some(
            std::fs::read(bp)
                .map_err(|e| anyhow!("failed to read buckets_file {}: {e}", bp.display()))?,
        ),
        None => None,
    };
    let buckets_input = buckets_path.as_deref().zip(buckets_bytes.as_deref());
    let (bucket_map, vul_alloc_map) =
        merge_bucket_and_db_vul_maps(buckets_input, db_vul_alloc_map)?;
    if let (Some(bp), Some(raw_bytes)) = (buckets_path, buckets_bytes) {
        recorded_inputs.record_bytes(
            "buckets_file",
            actuarial_math::common::ArtifactRole::MarketData,
            &["buckets_file"],
            "buckets_file",
            bp,
            raw_bytes,
            "content-addressed copy for buckets_file",
        );
    }
    let withdrawals = match run_config.withdrawals_file.as_ref() {
        None => Withdrawals::new(),
        Some(rel) => {
            let wp = resolve_relative(data_dir, rel);
            let raw_bytes = std::fs::read(&wp)
                .with_context(|| format!("cannot open withdrawals file {wp:?}"))?;
            let loaded = load_withdrawals_from_bytes(&wp, &raw_bytes)?;
            recorded_inputs.record_bytes(
                "withdrawals_file",
                actuarial_math::common::ArtifactRole::MarketData,
                &["withdrawals_file"],
                "withdrawals_file",
                wp,
                raw_bytes,
                "content-addressed copy for withdrawals_file",
            );
            loaded
        }
    };
    if emit_audit_and_groups_phase && bucket_map.len() + vul_alloc_map.len() > 0 {
        writer.phase(
            "loading_data",
            &format!(
                "Loaded buckets for {} fixed-bucket + {} VUL policies",
                bucket_map.len(),
                vul_alloc_map.len()
            ),
        );
    }

    if emit_audit_and_groups_phase {
        writer.phase("building_groups", "Building affinity groups");
    }

    let (declared_blocks, blocks_bytes) =
        load_block_composition_with_bytes(run_config, data_dir).map_err(|e| anyhow!("{e}"))?;
    if let Some((resolved, raw_bytes)) = blocks_bytes {
        recorded_inputs.record_bytes(
            "blocks_file",
            actuarial_math::common::ArtifactRole::MarketData,
            &["blocks_file"],
            "blocks_file",
            resolved,
            raw_bytes,
            "content-addressed copy for blocks_file",
        );
    }
    let known_products: HashSet<String> = contracts.iter().map(|c| c.product_id.clone()).collect();
    let composition =
        BlockComposition::resolve(&declared_blocks, &known_products).map_err(|e| anyhow!("{e}"))?;

    let groups = crate::affinity::build_affinity_groups_with_cohorts(
        &contracts,
        &catalog,
        &registry,
        &composition,
        (!cohort_plan.policy_cohorts.is_empty()).then_some(&cohort_plan.policy_cohorts),
    )
    .map_err(|e| anyhow!("Failed to build affinity groups: {}", e))?;

    if emit_audit_and_groups_phase {
        writer.phase(
            "building_groups",
            &format!(
                "Built {} affinity groups from {} contracts",
                groups.len(),
                contracts.len()
            ),
        );
    }

    if let Some(mult) = run_config.mortality_multiplier {
        tracing::info!(multiplier = mult, "Applying mortality multiplier");
    }
    if let Some(scale) = run_config.lapse_scale {
        tracing::info!(scale = scale, "Applying lapse scale (legacy)");
    }

    let per_outer = resolve_per_product_outer(
        &catalog,
        &assumption_registry,
        &OuterResolutionParams {
            explicit_bundle_id: run_config.outer_loop_assumption_bundle.as_deref(),
            projection_date: run_config.projection_date,
            credited_rate_override: run_config.credited_rate_override_decimal(),
        },
    )
    .map_err(|errs| {
        anyhow!(
            "outer-loop assumption resolution failed:\n  {}",
            errs.join("\n  ")
        )
    })?;

    let schedules = build_loaded_reserve_schedules(
        &groups,
        &catalog,
        &assumption_registry,
        cache
            .resolver_mut()
            .expect("EngineCache populated by get_or_load"),
        &registry,
        run_config.projection_date,
        writer,
    )
    .map_err(|e| anyhow!("{e}"))?;

    let multi_ul = catalog
        .declarations
        .values()
        .filter(|d| d.as_ul().is_some())
        .count()
        > 1;
    if run_config.outer_loop_assumption_bundle.is_some() && multi_ul {
        let products: Vec<&str> = per_outer.keys().map(|s| s.as_str()).collect();
        writer.phase(
            "loading_data",
            &format!(
                "outer_loop_assumption_bundle overrides the outer loop for ALL products: [{}]",
                products.join(", ")
            ),
        );
    }

    let reinsurance = load_and_validate_reinsurance(
        run_config,
        data_dir,
        &catalog,
        &product_files,
        product_mapping_config.as_deref(),
        &mut recorded_inputs,
    )?;
    if let Some(ref reins) = reinsurance {
        writer.phase(
            "loading_data",
            &format!(
                "Loaded reinsurance config '{}' ({} treaties, {} assignments)",
                reins.config_path,
                reins.config.treaties.len(),
                reins.config.assignments.len()
            ),
        );
    }

    Ok(LoadedProjectionInputs {
        registry,
        assumption_registry,
        manifest_inputs,
        contracts,
        audit_set,
        catalog,
        bucket_map,
        vul_alloc_map,
        withdrawals,
        groups,
        per_outer,
        schedules,
        reinsurance,
        load_degradations,
        resolved_valuation_rules: cohort_plan.resolved_rules,
        product_mapping_config,
        product_mapping_bytes,
        recorded_inputs,
        static_replay_catalog,
        static_load_metrics,
    })
}

/// Resolve, parse, SHA-256 hash, and catalog-validate `run_config.reinsurance_config`
/// (`spec/reinsurance-engine-wiring` REQ-405, REQ-501).
fn load_and_validate_reinsurance(
    run_config: &RunConfig,
    data_dir: &Path,
    catalog: &ProductCatalog,
    product_files: &crate::engine_cache::ProductFileSnapshot,
    mapping_config: Option<&actuarial_math::product::ProductMappingConfig>,
    recorded_inputs: &mut crate::replay::RecordedInputDependencies,
) -> Result<Option<LoadedReinsurance>> {
    use actuarial_math::common::sha256_hex;
    use actuarial_math::reinsurance::ReinsuranceConfig;

    let Some(ref rel_path) = run_config.reinsurance_config else {
        return Ok(None);
    };
    let resolved = resolve_relative(data_dir, rel_path);
    let raw_bytes = std::fs::read(&resolved).with_context(|| {
        format!(
            "Failed to read reinsurance_config '{}' (resolved: {})",
            rel_path,
            resolved.display()
        )
    })?;
    let config_hash = sha256_hex(&raw_bytes);
    recorded_inputs.record_bytes(
        "reinsurance_config",
        actuarial_math::common::ArtifactRole::ReinsuranceConfig,
        &["reinsurance_config"],
        "reinsurance_config",
        resolved.clone(),
        raw_bytes.clone(),
        "content-addressed copy for reinsurance_config",
    );
    let raw_str = std::str::from_utf8(&raw_bytes).with_context(|| {
        format!(
            "reinsurance_config '{}' is not valid UTF-8",
            resolved.display()
        )
    })?;
    let config: ReinsuranceConfig = toml::from_str(raw_str).with_context(|| {
        format!(
            "Failed to parse reinsurance_config '{}' as TOML",
            resolved.display()
        )
    })?;
    config
        .validate()
        .map_err(|e| anyhow!("Invalid reinsurance_config '{}': {e}", resolved.display()))?;

    // REQ-405: Every assigned product_code must exist in the loaded product catalog
    // (UL/IUL/VUL `data/products/*.toml` stems, `product_mappings.toml` `[products.*]`,
    // or products already loaded for this run). Valid catalog products absent from
    // `run_config.products` are permitted so shared configs (e.g. example.toml) work.
    let mut known_catalog: HashSet<String> = catalog.declarations.keys().cloned().collect();

    for file_name in product_files.keys() {
        if let Some(stem) = file_name.strip_suffix(".toml") {
            known_catalog.insert(stem.to_string());
        }
    }
    if let Some(pm) = mapping_config {
        known_catalog.extend(pm.products.keys().cloned());
    }

    let mut unknown: Vec<String> = Vec::new();
    for assignment in &config.assignments {
        for code in &assignment.product_codes {
            if !known_catalog.contains(code) {
                unknown.push(format!(
                    "treaty '{}' assigns unknown product_code '{}'",
                    assignment.treaty_id, code
                ));
            }
        }
    }
    if !unknown.is_empty() {
        bail!(
            "reinsurance_config '{}' references product code(s) not found in the product catalog:\n  {}",
            rel_path,
            unknown.join("\n  ")
        );
    }

    Ok(Some(LoadedReinsurance {
        config_path: rel_path.clone(),
        config_hash,
        config,
    }))
}

/// Emit the `RunStarted` progress event with distinct block count.
pub(crate) fn emit_run_started(
    writer: &ProgressWriter,
    run_id: &str,
    job_id: Option<String>,
    total_policies: usize,
    groups: &[AffinityGroup],
) {
    let initial_block_count = groups
        .iter()
        .map(|g| g.block_id.as_str())
        .collect::<HashSet<_>>()
        .len();
    writer.emit(&ProgressEvent::RunStarted {
        run_id: run_id.to_string(),
        job_id,
        total_policies,
        total_blocks: initial_block_count,
        timestamp: Utc::now().to_rfc3339(),
    });
}

/// Output of Stage 2 ([`setup_alm_assets_and_diagnostics`]).
pub(crate) struct AlmAssetSetup {
    pub use_bonds: bool,
    pub orchestrator_credit_spreads: Option<GradedCreditSpreads>,
    pub asset_models: HashMap<String, Box<dyn AssetModel>>,
    pub reinvestment_modes: BTreeMap<String, String>,
    pub phny: Vec<insurance_core::alm::PhnyFlag>,
    pub phny_flags: BTreeMap<String, String>,
    pub naer_divergences: Vec<NaerDivergence>,
    pub strategies: HashMap<String, Box<dyn CreditedRateStrategy>>,
}

/// Stage 2: Build ALM asset models, credit spreads, AG 53 PHNY review flags,
/// NAER consistency checks, reinvestment diagnostics, and crediting strategies.
#[expect(clippy::too_many_arguments)]
pub(crate) fn setup_alm_assets_and_diagnostics(
    run_config: &RunConfig,
    data_dir: &Path,
    groups: &[AffinityGroup],
    per_outer: &PerProductOuter,
    extra_naer_bases: &[(String, f64, f64)],
    month0_curve: Option<&YieldCurve>,
    writer: &ProgressWriter,
    recorded_inputs: &mut crate::replay::RecordedInputDependencies,
) -> Result<AlmAssetSetup> {
    let use_bonds = match run_config.asset_model.as_str() {
        "bond_portfolio" => true,
        "simple" => run_config.holdings_file.is_some(),
        other => {
            bail!("unsupported asset_model '{other}': expected \"simple\" or \"bond_portfolio\"");
        }
    };

    let credit_spreads = load_credit_spreads(run_config, data_dir, writer, recorded_inputs)?;
    let orchestrator_credit_spreads = credit_spreads.clone();

    check_reinvestment_config(run_config.reinvestment.as_ref(), use_bonds)
        .map_err(|e| anyhow!("{e}"))?;

    let asset_models = build_asset_models(
        groups,
        use_bonds,
        credit_spreads,
        run_config.reinvestment.as_ref(),
    );
    let reinvestment_modes = reinvestment_mode_labels(
        groups.iter().map(|g| g.block_id.clone()),
        use_bonds,
        run_config.reinvestment.as_ref(),
    );

    let phny = match (run_config.reinvestment.as_ref(), month0_curve) {
        (Some(cfg), Some(curve)) if use_bonds && !cfg.asset_classes.is_empty() => {
            let keys: Vec<String> = groups.iter().map(|g| g.block_id.clone()).collect();
            evaluate_phny(cfg, &keys, |t| curve.rate_at(t))
        }
        _ => Vec::new(),
    };
    for f in &phny {
        writer.phase(
            "projection",
            &format!(
                "PHNY[{}]: {} — AG 53 review threshold",
                f.key(),
                f.summary()
            ),
        );
    }
    let phny_flags: BTreeMap<String, String> =
        phny.iter().map(|f| (f.key(), f.summary())).collect();

    let naer_divergences: Vec<NaerDivergence> = match run_config.reinvestment.as_ref() {
        Some(cfg) if !cfg.asset_classes.is_empty() => {
            let mut naer_bases: Vec<(String, f64, f64)> = extra_naer_bases.to_vec();
            for (pid, po) in per_outer {
                if let Some(EarnedRateSpec::Naer {
                    default_charge,
                    expense_charge,
                    ..
                }) = &po.earned_rate
                {
                    naer_bases.push((
                        format!("outer_loop/{pid}"),
                        *default_charge,
                        *expense_charge,
                    ));
                }
            }
            naer_bases.sort_by(|a, b| a.0.cmp(&b.0));
            if naer_bases.is_empty() {
                Vec::new()
            } else {
                let tolerance = cfg.naer_tolerance.unwrap_or(0.0025);
                let mut checked: Vec<&insurance_core::alm::ReinvestmentStrategy> = Vec::new();
                let mut out = Vec::new();
                for g in groups {
                    if let Some(strategy) = cfg.resolve_for(&g.block_id) {
                        if checked.contains(&strategy) {
                            continue;
                        }
                        checked.push(strategy);
                        out.extend(check_naer_consistency(
                            strategy,
                            &cfg.asset_classes,
                            &naer_bases,
                            tolerance,
                        ));
                    }
                }
                out
            }
        }
        _ => Vec::new(),
    };
    for d in &naer_divergences {
        writer.phase("projection", &d.warning_message());
    }

    if run_config.reinvestment.is_some() {
        for (product_key, label) in &reinvestment_modes {
            writer.phase(
                "projection",
                &format!("Reinvestment[{product_key}]: {label}"),
            );
        }
        for key in unknown_reinvestment_override_keys(
            groups.iter().map(|g| g.block_id.clone()),
            run_config.reinvestment.as_ref(),
        ) {
            writer.phase(
                "projection",
                &format!("Warning: reinvestment override '{key}' matches no affinity group"),
            );
        }
    }

    let strategies = build_strategies(
        groups,
        run_config.credited_rate_override_decimal(),
        &run_config.credited_rate_strategies,
    )?;

    Ok(AlmAssetSetup {
        use_bonds,
        orchestrator_credit_spreads,
        asset_models,
        reinvestment_modes,
        phny,
        phny_flags,
        naer_divergences,
        strategies,
    })
}

/// Stage 3a: Resolve per-group outer-loop [`AssembledAssumptions`] via the
/// composable assumption resolver (shared between `scenarios.rs` and
/// `projection.rs`).
pub(crate) fn resolve_outer_assembled_assumptions(
    groups: &[AffinityGroup],
    per_outer: &PerProductOuter,
    resolver: &mut AssumptionResolver,
    registry: &RateTableRegistry,
    projection_date: NaiveDate,
    writer: &ProgressWriter,
) -> Result<HashMap<String, AssembledAssumptions>> {
    let mut assembled_assumptions = HashMap::new();
    let resolve_started = Instant::now();

    for group in groups {
        let product_key = group.key.product_key();
        let Some(po) = per_outer.get(&group.key.product_id) else {
            bail!(
                "affinity group '{product_key}' (product '{}') has no resolved outer assumptions",
                group.key.product_id
            );
        };
        let assembled = resolver
            .resolve(
                &po.set,
                &po.basis_name,
                projection_date,
                group.product.characteristics(),
                registry,
            )
            .map_err(|e| {
                anyhow!("Composable assumption resolution failed for {product_key}: {e}")
            })?;
        assembled_assumptions.insert(product_key, assembled);
    }

    writer.phase(
        "projection",
        &format!(
            "Resolved assumptions for {} product groups in {} ms",
            assembled_assumptions.len(),
            resolve_started.elapsed().as_millis()
        ),
    );
    Ok(assembled_assumptions)
}

/// Stage 3b: Validate that every policy in `withdrawals_file` belongs to a
/// fixed annuity in this run (shared between `projection.rs` and `scenarios.rs`).
pub(crate) fn validate_withdrawals_against_groups(
    groups: &[AffinityGroup],
    withdrawals: &Withdrawals,
) -> Result<()> {
    if withdrawals.is_empty() {
        return Ok(());
    }
    let fixed_annuity_policies: HashSet<u64> = groups
        .iter()
        .filter(|g| {
            g.product
                .as_deferred_annuity()
                .is_some_and(|a| a.template.as_fixed().is_some())
        })
        .flat_map(|g| g.contracts.iter().map(|c| c.policy_id))
        .collect();
    let mut stray: Vec<u64> = withdrawals
        .keys()
        .filter(|id| !fixed_annuity_policies.contains(id))
        .copied()
        .collect();
    stray.sort_unstable();
    if let Some(id) = stray.first() {
        bail!(
            "withdrawals_file: policy {id} is not a fixed annuity in this run; a withdrawal \
             builds a fixed annuity's MGSV and is read by nothing else"
        );
    }
    Ok(())
}

/// Stage 3c: Resolve inner-loop per-`(product_key, basis_name)` assembled
/// assumptions for all UL affinity groups.
pub(crate) fn resolve_inner_assembled_assumptions(
    groups: &[AffinityGroup],
    product_configs: &HashMap<String, flexible_engine::product_config::ProductConfigFile>,
    basis_overrides: &BTreeMap<String, String>,
    resolver: &mut AssumptionResolver,
    registry: &RateTableRegistry,
    projection_date: NaiveDate,
) -> Result<HashMap<(String, String), AssembledAssumptions>> {
    use flexible_engine::valuation_assumptions::resolve_basis_set;

    let mut inner_assembled: HashMap<(String, String), AssembledAssumptions> = HashMap::new();
    let mut composable_errors: Vec<String> = Vec::new();

    for group in groups {
        let is_va = group
            .product
            .as_deferred_annuity()
            .is_some_and(|a| a.template.as_variable().is_some());
        if is_va {
            // B9: resolve any per-basis assumption sets configured via
            // `basis_overrides` for VA affinity groups so distinct requested
            // bases genuinely receive distinct assumptions rather than sharing
            // the outer best-estimate assumptions.
            let product_key = group.key.product_key();
            for (basis_name, set) in basis_overrides {
                let key = (product_key.clone(), basis_name.clone());
                if inner_assembled.contains_key(&key) {
                    continue;
                }
                match resolver.resolve(
                    set,
                    basis_name,
                    projection_date,
                    group.product.characteristics(),
                    registry,
                ) {
                    Ok(assembled) => {
                        inner_assembled.insert(key, assembled);
                    }
                    Err(e) => composable_errors.push(format!(
                        "VA product '{product_key}' basis '{basis_name}' (set '{set}'): {e}"
                    )),
                }
            }
            continue;
        }
        if group.product.as_universal_life().is_none() {
            continue;
        }
        let product_key = group.key.product_key();
        let vkey = group.key.valuation_config_key();
        let Some(pcfg) = product_configs.get(&vkey) else {
            composable_errors.push(format!(
                "affinity group '{product_key}' (product '{}') has no loaded product config",
                group.key.product_id
            ));
            continue;
        };
        for basis_cfg in pcfg.inner_loop_bases() {
            let key = (product_key.clone(), basis_cfg.name.clone());
            if inner_assembled.contains_key(&key) {
                continue;
            }
            let set = resolve_basis_set(&basis_cfg.name, basis_overrides, &pcfg.valuation_bases);
            match resolver.resolve(
                set,
                &basis_cfg.name,
                projection_date,
                group.product.characteristics(),
                registry,
            ) {
                Ok(assembled) => {
                    inner_assembled.insert(key, assembled);
                }
                Err(e) => composable_errors.push(format!(
                    "product '{product_key}' basis '{}' (set '{set}'): {e}",
                    basis_cfg.name
                )),
            }
        }
    }

    if !composable_errors.is_empty() {
        composable_errors.sort();
        composable_errors.dedup();
        bail!(
            "composable inner-loop assumption resolution failed:\n  {}",
            composable_errors.join("\n  ")
        );
    }

    Ok(inner_assembled)
}

/// Combine optional CSV `buckets_file` with database-sourced `SeparateAccount`
/// allocations, failing loudly on missing/malformed CSVs or duplicate
/// separate-account allocations for the same policy.
fn merge_bucket_and_db_vul_maps(
    buckets_input: Option<(&Path, &[u8])>,
    db_vul_alloc_map: Option<VulAllocMap>,
) -> Result<(HashMap<u64, BucketedAccountValue>, VulAllocMap)> {
    match (buckets_input, db_vul_alloc_map) {
        (Some((path, bytes)), Some(mut db_vul)) if !db_vul.is_empty() => {
            let (csv_buckets, csv_vul) = load_bucket_maps_from_bytes(path, bytes)?;
            let mut csv_vul_ids: Vec<u64> = csv_vul.keys().copied().collect();
            csv_vul_ids.sort_unstable();
            for pid in csv_vul_ids {
                if db_vul.contains_key(&pid) {
                    bail!(
                        "policy {pid} has SeparateAccount allocations in both database inforce \
                         and buckets_file ({}); remove the duplicate source",
                        path.display()
                    );
                }
                if let Some(alloc) = csv_vul.get(&pid) {
                    db_vul.insert(pid, alloc.clone());
                }
            }
            Ok((csv_buckets, db_vul))
        }
        (Some((path, bytes)), _) => load_bucket_maps_from_bytes(path, bytes),
        (None, Some(db_vul)) if !db_vul.is_empty() => Ok((HashMap::new(), db_vul)),
        (None, _) => Ok((HashMap::new(), HashMap::new())),
    }
}

fn resolve_relative(base: &Path, path_str: &str) -> PathBuf {
    crate::util::resolve_relative(base, path_str)
}

/// Active ClickHouse runtime and shared client pool for projection persistence.
pub(crate) struct ClickhouseSession {
    pub(crate) rt: tokio::runtime::Runtime,
    pub(crate) client: Arc<ClickhouseClientImpl>,
}

impl ClickhouseSession {
    /// Preflight ClickHouse connectivity before spending projection compute,
    /// returning `Ok(None)` for `--dry-run`.
    pub(crate) fn connect_preflight(
        dry_run: bool,
        writer: &ProgressWriter,
    ) -> Result<Option<Self>, u8> {
        if dry_run {
            return Ok(None);
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("Failed to create tokio runtime");
        let url = std::env::var("CLICKHOUSE_URL").unwrap_or_else(|_| "<unset>".to_string());
        let reachable = rt.block_on(async {
            let client = ClickhouseClientImpl::from_env()
                .await
                .map_err(|e| format!("configuration: {e}"))?;
            client
                .health_check()
                .await
                .map_err(|e| format!("connection: {e}"))?;
            Ok::<Arc<ClickhouseClientImpl>, String>(Arc::new(client))
        });
        match reachable {
            Ok(client) => Ok(Some(Self { rt, client })),
            Err(e) => {
                writer.validation_error(&format!(
                    "Cannot reach ClickHouse at {url} ({e}). Refusing to project with nowhere \
                     to write the results — set CLICKHOUSE_URL in .env for this machine, or \
                     pass --dry-run to project without writing."
                ));
                Err(1)
            }
        }
    }

    /// Connect lazily for non-fatal telemetry flushing (used on the scenario path).
    pub(crate) fn connect_nonfatal() -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| {
                format!("Failed to build Tokio runtime for ClickHouse persistence: {e}")
            })?;
        let client = rt.block_on(async {
            let ch_client = ClickhouseClientImpl::from_env()
                .await
                .map_err(|e| format!("ClickHouse client init error: {e}"))?;
            ch_client
                .health_check()
                .await
                .map_err(|e| format!("ClickHouse unreachable: {e}"))?;
            Ok::<Arc<ClickhouseClientImpl>, String>(Arc::new(ch_client))
        })?;
        Ok(Self { rt, client })
    }
}

/// Apply optional pre-loaded `projection_assumptions` TOML overlay and execute
/// endowment pre-solves on newly loaded blocks.
pub(crate) fn apply_projection_assumptions_and_presolve<'a>(
    projection_assumptions: Option<&(PathBuf, flexible_engine::ProjectionAssumptionsFile)>,
    writer: &ProgressWriter,
    blocks: &mut [insurance_core::alm::BlockState],
    products: &HashMap<String, Arc<insurance_core::alm::BlockProduct>>,
    assumptions_by_product: &mut HashMap<String, flexible_engine::FlexibleAssumptions<'a>>,
) -> Result<Vec<crate::endowment_solve::SolvedEndowmentPremium>, u8> {
    if let Some((pa_path, proj_assumptions)) = projection_assumptions {
        writer.phase(
            "loading_data",
            &format!("Loaded projection assumptions from {:?}", pa_path),
        );
        for fa in assumptions_by_product.values_mut() {
            *fa = proj_assumptions.apply_to(fa.clone());
        }
    }

    let solved_premiums =
        crate::endowment_solve::run_endowment_presolves(blocks, products, assumptions_by_product);
    if !solved_premiums.is_empty() {
        let unachieved = solved_premiums
            .iter()
            .filter(|s| !s.achieved_endowment)
            .count();
        let detail = if solved_premiums.len() <= 5 {
            let per: Vec<String> = solved_premiums
                .iter()
                .map(|s| format!("policy {}: {:.2}", s.policy_id, s.solved_premium))
                .collect();
            format!(" ({})", per.join("; "))
        } else {
            String::new()
        };
        writer.phase(
            "loading_data",
            &format!(
                "Endowment pre-solve: {} policy(ies) solved{}{}",
                solved_premiums.len(),
                detail,
                if unachieved > 0 {
                    format!(
                        "; {unachieved} NOT achievable within the §7702 cap (marching at cap premium)"
                    )
                } else {
                    String::new()
                }
            ),
        );
    }

    Ok(solved_premiums)
}

/// Build an [`AlmOrchestrator`] with shared product, reserve-schedule, spread,
/// seed-rate, earned-rate, new-money, and block-adjustment wiring across both
/// single-scenario (`projection.rs`) and multi-scenario (`scenarios.rs`) paths.
pub(crate) fn build_base_orchestrator(
    run_config: &RunConfig,
    products: HashMap<String, Arc<insurance_core::alm::BlockProduct>>,
    schedules: &LoadedReserveSchedules,
    credit_spreads: Option<GradedCreditSpreads>,
    groups: &[AffinityGroup],
    per_outer: &PerProductOuter,
    reinsurance: Option<&LoadedReinsurance>,
) -> AlmOrchestrator {
    let mut orchestrator = if run_config.parallel {
        AlmOrchestrator::new(products)
    } else {
        AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
    }
    .with_monthly_holdings_snapshot(false);
    if let Some(horizon) = run_config.full_mechanics_horizon_months {
        tracing::info!(
            full_mechanics_horizon_months = horizon,
            "horizon-based reserve model tier selection enabled",
        );
        orchestrator = orchestrator.with_full_mechanics_horizon_months(horizon);
    }
    let cte_grouping = run_config.cte_aggregation_grouping.unwrap_or_default();
    orchestrator = orchestrator.with_cte_aggregation_grouping(cte_grouping);
    let rec_mode = run_config.reconciliation_mode.unwrap_or_default();
    orchestrator = orchestrator.with_reconciliation_mode(rec_mode);
    orchestrator = orchestrator.with_decrement_mode(run_config.decrement_mode);
    if let Some(crn) = run_config
        .inner_loop
        .as_ref()
        .and_then(|il| il.stochastic.as_ref())
        .map(|s| s.common_random_numbers)
        && crn
    {
        orchestrator = orchestrator.with_va_common_random_numbers(true);
    }
    let features = insurance_core::alm::AlmFeatures::builder()
        .va_greeks_opt(run_config.va_greeks.clone())
        .ul_greeks_opt(run_config.ul_greeks.clone())
        .dynamic_hedging_opt(run_config.dynamic_hedging.clone())
        .reinsurance_opt(reinsurance.map(|r| r.config.clone()))
        .build()
        .expect("opt-in ALM features already validated by RunConfig::reject_unsupported");
    orchestrator = orchestrator.with_features(features);
    orchestrator.fixed_reserves = schedules.fixed.clone();
    orchestrator.iswl_reserves = schedules.iswl.clone();
    orchestrator.par_wl_reserves = schedules.par_wl.clone();
    orchestrator.credit_spreads = credit_spreads;
    orchestrator.block_seed_credited_rates = groups
        .iter()
        .filter_map(|g| {
            per_outer
                .get(&g.key.product_id)
                .map(|po| (g.block_id.clone(), po.credited_rate))
        })
        .collect();
    orchestrator.block_outer_earned_rates = groups
        .iter()
        .filter_map(|g| {
            per_outer
                .get(&g.key.product_id)
                .and_then(|po| po.earned_rate.clone())
                .map(|spec| (g.block_id.clone(), spec))
        })
        .collect();
    orchestrator.set_new_money_configs(crate::assets::build_new_money_strategies(
        groups,
        &run_config.new_money_crediting,
    ));
    if !run_config.block_adjustments.is_empty() {
        orchestrator.set_block_adjustments(run_config.block_adjustments.clone());
    }
    orchestrator
}

/// Validate strict binary initial `inforce ∈ {0.0, 1.0}` across every policy
/// (before any `!is_inforce()` skip so `NaN` is never bypassed) when
/// `DiscreteStochastic` mode is selected (`#451`, `REQ-302`).
pub(crate) fn validate_discrete_initial_inforce(
    blocks: &[insurance_core::alm::BlockState],
    mode: actuarial_math::policy_month::DecrementMode,
    writer: &ProgressWriter,
) -> Result<(), u8> {
    if !matches!(
        mode,
        actuarial_math::policy_month::DecrementMode::DiscreteStochastic { .. }
    ) {
        return Ok(());
    }
    let mut bad = Vec::new();
    for block in blocks {
        for entry in &block.policies {
            if entry.state.inforce != 0.0 && entry.state.inforce != 1.0 {
                bad.push(format!(
                    "policy '{}' in block '{}' has non-binary initial inforce {} (discrete_stochastic requires 0.0 or 1.0)",
                    entry.policy_id, block.block_id, entry.state.inforce
                ));
            }
        }
    }
    if bad.is_empty() {
        Ok(())
    } else {
        for msg in &bad {
            writer.validation_error(msg);
        }
        Err(1)
    }
}

/// Validate v1 reinsurance preconditions up-front before running single- or
/// multi-scenario projections (`spec/reinsurance-engine-wiring` REQ-203,
/// REQ-401..405), emitting a structured `ValidationError` and failing fast on
/// any guard violation.
pub(crate) fn validate_reinsurance_for_run(
    reinsurance: Option<&LoadedReinsurance>,
    run_config: &RunConfig,
    blocks: &[insurance_core::alm::BlockState],
    asset_models: &HashMap<String, Box<dyn AssetModel>>,
    orchestrator: &AlmOrchestrator,
    writer: &ProgressWriter,
) -> Result<Option<insurance_core::alm::reinsurance::ReinsuranceValidationReport>, u8> {
    let Some(_reins) = reinsurance else {
        return Ok(None);
    };
    let alm_cfg = insurance_core::alm::AlmRunConfig {
        projection_months: run_config.projection_months,
        seed_credited_rate: 0.0,
        economic_scenario: insurance_core::alm::EconomicScenario { months: Vec::new() },
        projection_start_date: run_config.projection_date,
    };
    match orchestrator.validate_reinsurance(blocks, &alm_cfg, asset_models) {
        Ok(report) => Ok(Some(report)),
        Err(errs) => {
            writer.validation_error(&format!(
                "reinsurance validation failed:\n  {}",
                errs.join("\n  ")
            ));
            Err(1)
        }
    }
}

/// Assemble [`actuarial_math::common::ReinsuranceManifestProvenance`] from the
/// loaded config, validation report, and single- or multi-scenario per-block
/// summaries (`spec/reinsurance-engine-wiring` REQ-502, #447; `#628` PR 1C, `#636` REI-03).
/// Returns `None` when reinsurance is not configured.
pub(crate) fn build_reinsurance_manifest_provenance(
    reinsurance: Option<&LoadedReinsurance>,
    report: Option<&insurance_core::alm::reinsurance::ReinsuranceValidationReport>,
    outcome: actuarial_math::common::ReinsuranceSummaryOutcome,
) -> Option<actuarial_math::common::ReinsuranceManifestProvenance> {
    use actuarial_math::common::{
        ReinsuranceManifestProvenance, ReinsuranceSummaryOutcome, YrtReserveCreditPolicy,
    };
    use actuarial_math::reinsurance::Treaty;

    let loaded = reinsurance?;
    let mut matched_treaties = BTreeMap::new();
    let mut yrt_term_unscheduled_blocks = Vec::new();
    if let Some(rep) = report {
        for (prod, tid) in &rep.matched_treaties {
            let kind = match loaded.config.treaty_by_id(tid) {
                Some(Treaty::Coinsurance(_)) => "coinsurance",
                Some(Treaty::Yrt(_)) => "yrt",
                None => "unknown",
            };
            matched_treaties.insert(prod.clone(), format!("{tid} ({kind})"));
        }
        yrt_term_unscheduled_blocks = rep.yrt_term_unscheduled_blocks.clone();
    }
    let (blocks, multi_scenario_blocks) = match outcome {
        ReinsuranceSummaryOutcome::SingleScenario(b) => (b, BTreeMap::new()),
        ReinsuranceSummaryOutcome::MultiScenario(mb) => (BTreeMap::new(), mb),
    };
    Some(ReinsuranceManifestProvenance {
        config_path: loaded.config_path.clone(),
        config_hash: loaded.config_hash.clone(),
        yrt_reserve_credit_policy: YrtReserveCreditPolicy::NoneV1,
        matched_treaties,
        yrt_term_unscheduled_blocks,
        blocks,
        multi_scenario_blocks,
    })
}

/// Refuse a run when any product matures past the end of its mortality table
/// coverage, emitting a structured `ValidationError`.
pub(crate) fn validate_maturity_against_mortality_tables(
    orchestrator: &AlmOrchestrator,
    assumptions_by_product: &HashMap<String, flexible_engine::FlexibleAssumptions<'_>>,
    inner_loop_configs: Option<&HashMap<String, flexible_engine::InnerLoopConfig<'_>>>,
    writer: &ProgressWriter,
) -> Result<(), u8> {
    let past_table = insurance_core::alm::maturity_past_mortality_table(
        &orchestrator.products,
        assumptions_by_product,
        inner_loop_configs,
    );
    if !past_table.is_empty() {
        let lines: Vec<String> = past_table.iter().map(|e| e.to_string()).collect();
        writer.validation_error(&format!(
            "maturity past the end of a mortality table:\n  {}",
            lines.join("\n  ")
        ));
        return Err(1);
    }
    Ok(())
}

/// Outputs of Stage 1b (per-product inner-loop basis resolution & variant mortalities).
pub(crate) struct ResolvedInnerBases<'a> {
    pub per_product: crate::alm_setup::PerProductAssumptions<'a>,
    pub basis_bundle_refs: crate::alm_setup::ProductBundleRefs,
    pub inner_earned_rates_union: HashMap<String, EarnedRateSpec>,
}

/// Stage 1b: Resolve per-product inner-loop valuation bases and attach variant
/// mortality/lapse assumptions (shared by `projection.rs` and `scenarios.rs`).
#[expect(clippy::too_many_arguments)]
pub(crate) fn resolve_inner_product_bases<'a>(
    run_config: &RunConfig,
    data_dir: &Path,
    writer: &ProgressWriter,
    product_configs: &'a HashMap<String, flexible_engine::product_config::ProductConfigFile>,
    groups: &[AffinityGroup],
    registry: &'a RateTableRegistry,
    assumption_registry: &'a ValuationAssumptionRegistry,
    resolver: &mut AssumptionResolver,
    recorded_inputs: &mut crate::replay::RecordedInputDependencies,
) -> Result<ResolvedInnerBases<'a>, u8> {
    let (mut per_product, basis_bundle_refs) = match crate::alm_setup::resolve_per_product_bases(
        product_configs,
        &run_config.basis_overrides,
        run_config.projection_date,
        assumption_registry,
        data_dir,
        recorded_inputs,
    ) {
        Ok(r) => r,
        Err(errs) => {
            writer.validation_error(&format!(
                "inner-loop assumption resolution failed:\n  {}",
                errs.join("\n  ")
            ));
            return Err(1);
        }
    };
    if !run_config.basis_overrides.is_empty() && product_configs.len() > 1 {
        let bases: Vec<&str> = run_config
            .basis_overrides
            .keys()
            .map(|s| s.as_str())
            .collect();
        writer.phase(
            "loading_data",
            &format!(
                "basis_overrides [{}] apply globally to all {} products",
                bases.join(", "),
                product_configs.len()
            ),
        );
    }
    let inner_earned_rates_union: HashMap<String, EarnedRateSpec> = per_product
        .iter()
        .flat_map(|(pid, pb)| {
            pb.earned_rates
                .iter()
                .map(move |(basis, spec)| (format!("{pid}/{basis}"), spec.clone()))
        })
        .collect();

    if run_config.inner_loop.is_some() {
        let composable_dirs_present = data_dir.join("assumption-components").is_dir()
            && data_dir.join("assumption-recipes").is_dir();
        if let Err(errs) = crate::alm_setup::attach_variant_assumptions(
            &mut per_product,
            groups,
            registry,
            assumption_registry,
            resolver,
            run_config.projection_date,
            run_config.credited_rate_override_decimal().unwrap_or(0.04),
            !composable_dirs_present,
        ) {
            writer.validation_error(&format!(
                "inner-loop mortality resolution failed:\n  {}",
                errs.join("\n  ")
            ));
            return Err(1);
        }
    }

    Ok(ResolvedInnerBases {
        per_product,
        basis_bundle_refs,
        inner_earned_rates_union,
    })
}

/// Extract `(basis_label, default_charge, expense_charge)` tuples for NAER
/// consistency checking from resolved inner-loop earned rates.
pub(crate) fn extract_extra_naer_bases(
    inner_earned_rates_union: &HashMap<String, EarnedRateSpec>,
) -> Vec<(String, f64, f64)> {
    inner_earned_rates_union
        .iter()
        .filter_map(|(basis, spec)| match spec {
            EarnedRateSpec::Naer {
                default_charge,
                expense_charge,
                ..
            } => Some((basis.clone(), *default_charge, *expense_charge)),
            _ => None,
        })
        .collect()
}

/// Build the run-scoped inner-loop `ScenarioRegistry` from active inner-loop
/// recipes, discount specs, and derived scenario blends (shared by
/// `projection.rs` and `scenarios.rs`).
pub(crate) fn build_inner_loop_scenario_registry_for_run(
    run_config: &RunConfig,
    data_dir: &Path,
    writer: &ProgressWriter,
    product_configs: &HashMap<String, flexible_engine::product_config::ProductConfigFile>,
    per_product: &crate::alm_setup::PerProductAssumptions<'_>,
    inner_earned_rates_union: &HashMap<String, EarnedRateSpec>,
    recorded_inputs: &mut crate::replay::RecordedInputDependencies,
) -> Result<Option<flexible_engine::scenario_registry::ScenarioRegistry>, u8> {
    let inner_recipes: Vec<&ReserveRecipe> = product_configs
        .values()
        .flat_map(|p| p.inner_loop_bases())
        .filter_map(|b| b.recipe.as_ref())
        .collect();
    let inner_discounts: HashMap<String, &DiscountSpec> = per_product
        .iter()
        .flat_map(|(pid, pb)| {
            pb.basis_data
                .iter()
                .map(move |(basis, ba)| (format!("{pid}/{basis}"), &ba.discount))
        })
        .collect();
    for (basis, disc) in &inner_discounts {
        if let DiscountSpec::NamedComposite {
            rating,
            curve_tenor_months,
            ..
        } = disc
        {
            tracing::warn!(
                target: "derived_assumptions",
                basis = %basis,
                "basis '{basis}' uses a named-composite discount ({rating} spread @ \
                 {curve_tenor_months}mo): a decoupled judgment construct, NOT consistent with the \
                 scenario's credit dynamics (see docs/verification/goes_implied_credit_spread.md)"
            );
        }
    }
    let derived_blends = match crate::alm_setup::collect_derived_blends(
        inner_earned_rates_union,
        &inner_discounts,
    ) {
        Ok(b) => b,
        Err(msg) => {
            writer.validation_error(&format!("{msg:#}"));
            return Err(1);
        }
    };
    let scenario_registry = match crate::alm_setup::build_inner_loop_scenario_registry(
        &inner_recipes,
        run_config
            .inner_loop
            .as_ref()
            .and_then(|il| il.inner_loop_scenarios.as_ref()),
        data_dir,
        &derived_blends,
        recorded_inputs,
    ) {
        Ok(reg) => reg,
        Err(msg) => {
            writer.validation_error(&format!("{msg:#}"));
            return Err(1);
        }
    };

    Ok(scenario_registry)
}

/// Resolve an [`InnerLoopRunConfig`]'s `frequency` and optional `monthly_until`
/// window into an [`InnerLoopFrequency`], rejecting unknown frequency strings
/// rather than silently defaulting to `Annual`.
pub(crate) fn resolve_inner_loop_frequency(
    il_cfg: &InnerLoopRunConfig,
    projection_months: u32,
) -> std::result::Result<InnerLoopFrequency, String> {
    let freq_lower = il_cfg.frequency.trim();
    if !freq_lower.eq_ignore_ascii_case("annual") && !freq_lower.eq_ignore_ascii_case("monthly") {
        return Err(format!(
            "unsupported inner_loop.frequency '{}': expected \"annual\" or \"monthly\"",
            il_cfg.frequency
        ));
    }
    match il_cfg.monthly_until {
        Some(m) if m >= projection_months => Ok(InnerLoopFrequency::Monthly),
        Some(monthly_until) => Ok(InnerLoopFrequency::WindowThenAnniversary { monthly_until }),
        None if freq_lower.eq_ignore_ascii_case("monthly") => Ok(InnerLoopFrequency::Monthly),
        None => Ok(InnerLoopFrequency::Annual),
    }
}

/// Build inner-loop configs across UL and VA products (shared by `projection.rs`
/// and `scenarios.rs`).
#[expect(clippy::too_many_arguments)]
pub(crate) fn build_inner_loop_configs_for_run<'a>(
    run_config: &RunConfig,
    groups: &[AffinityGroup],
    per_product: &'a crate::alm_setup::PerProductAssumptions<'a>,
    assembled_assumptions: &'a HashMap<String, AssembledAssumptions>,
    inner_assembled: &'a HashMap<(String, String), AssembledAssumptions>,
    registry: &'a RateTableRegistry,
    scenario_registry: Option<&'a flexible_engine::scenario_registry::ScenarioRegistry>,
    inner_stochastic: Option<&'a flexible_engine::StochasticInnerConfig>,
    writer: &ProgressWriter,
) -> Result<Option<HashMap<String, flexible_engine::InnerLoopConfig<'a>>>, u8> {
    let Some(il_cfg) = run_config.inner_loop.as_ref() else {
        return Ok(None);
    };
    let frequency = match resolve_inner_loop_frequency(il_cfg, run_config.projection_months) {
        Ok(f) => f,
        Err(msg) => {
            writer.validation_error(&msg);
            return Err(1);
        }
    };
    match crate::alm_setup::build_inner_loop_configs_composable(
        groups,
        per_product,
        inner_assembled,
        registry,
        frequency.clone(),
        scenario_registry,
        inner_stochastic,
    ) {
        Ok(mut configs) => {
            crate::alm_setup::attach_va_stochastic_inner_loop_configs(
                groups,
                assembled_assumptions,
                inner_assembled,
                &il_cfg.bases,
                &frequency,
                inner_stochastic,
                &mut configs,
            );
            Ok(Some(configs))
        }
        Err(errs) => {
            writer.validation_error(&format!(
                "inner-loop config build failed:\n  {}",
                errs.join("\n  ")
            ));
            Err(1)
        }
    }
}

/// Stage 2c: Configure carry-path emission, liability-duration targeting,
/// GPVAD validation, stochastic duration, and reserve horizon grading on the
/// orchestrator and inner-loop configs (shared by `projection.rs` and
/// `scenarios.rs`).
pub(crate) fn configure_inner_loop_overlays(
    run_config: &RunConfig,
    writer: &ProgressWriter,
    orchestrator: &mut AlmOrchestrator,
    inner_loop_configs: Option<&mut HashMap<String, flexible_engine::InnerLoopConfig<'_>>>,
    inner_stochastic: Option<&flexible_engine::StochasticInnerConfig>,
) -> Result<Option<insurance_core::alm::reinvestment::StochasticDurationConfig>, u8> {
    let mut inner_loop_configs = inner_loop_configs;
    if let Some(configs) = inner_loop_configs.as_deref_mut() {
        for cfg in configs.values_mut() {
            if matches!(cfg.frequency, InnerLoopFrequency::Monthly) {
                continue;
            }
            for v in cfg.valuations.iter_mut() {
                let single = v.recipe.as_ref().is_none_or(|r| {
                    matches!(
                        r.aggregation,
                        flexible_engine::reserve_recipe::AggregationSpec::Single
                    )
                });
                if single {
                    v.assumptions.emit_carry_path = true;
                }
            }
        }
    }
    if run_config
        .reinvestment
        .as_ref()
        .and_then(|r| r.dynamic.as_ref())
        .is_some_and(|d| d.duration_targeting.is_some() || d.krd_immunization.is_some())
        && let Some(configs) = inner_loop_configs.as_deref_mut()
    {
        for cfg in configs.values_mut() {
            for valuation in &mut cfg.valuations {
                if valuation.basis_name == BEST_ESTIMATE_BASIS {
                    valuation.assumptions.accumulate_liability_duration = true;
                }
            }
        }
    }

    if let Some(il) = run_config.inner_loop.as_ref() {
        let cfg = il.gpvad.clone().unwrap_or_default();
        let empty = HashMap::new();
        let configs = inner_loop_configs.as_deref().unwrap_or(&empty);
        if let Err(e) = crate::alm_setup::check_gpvad_config(&cfg, configs, inner_stochastic) {
            writer.validation_error(&format!("{e:#}"));
            return Err(1);
        }
        orchestrator.set_gpvad_config(Some(cfg));
    }

    if let Some(dt) = run_config
        .reinvestment
        .as_ref()
        .and_then(|r| r.dynamic.as_ref())
        .and_then(|d| d.duration_targeting.as_ref())
    {
        orchestrator.set_duration_statistic(dt.statistic);
    }

    let stochastic_duration = run_config
        .reinvestment
        .as_ref()
        .and_then(|r| r.dynamic.as_ref())
        .and_then(|d| d.duration_targeting.as_ref())
        .and_then(|dt| dt.stochastic.clone());
    if let Some(cfg) = &stochastic_duration {
        if let Err(e) = crate::alm_setup::check_stochastic_duration(cfg, inner_stochastic) {
            writer.validation_error(&format!("{e:#}"));
            return Err(1);
        }
        orchestrator.set_stochastic_duration(Some(cfg.clone()));
        orchestrator.set_effective_duration(cfg.effective);
        orchestrator.set_key_rate(cfg.key_rate);
    } else if let Some(kr) = run_config
        .reinvestment
        .as_ref()
        .and_then(|r| r.dynamic.as_ref())
        .and_then(|d| d.krd_immunization.as_ref())
        .and_then(|k| k.key_rate)
    {
        orchestrator.set_key_rate(Some(kr));
    }

    if let Some(profile) = run_config
        .reserve_measure
        .as_ref()
        .and_then(|m| m.grade_profile())
        && let Some(configs) = inner_loop_configs.as_deref()
    {
        let mut grade_configs = HashMap::new();
        for cfg in configs.values() {
            for valuation in &cfg.valuations {
                if valuation.recipe.as_ref().is_some_and(|r| r.is_gradeable()) {
                    grade_configs.insert(valuation.basis_name.clone(), profile);
                }
            }
        }
        if !grade_configs.is_empty() {
            let n = grade_configs.len();
            let m_months = profile.m_months;
            orchestrator.set_grade_configs(grade_configs);
            writer.phase(
                "grading",
                &format!(
                    "Reserve horizon grading enabled for {n} basis(es): \
                         full stochastic to month {m_months}, deterministic spine beyond"
                ),
            );
        }
    }

    Ok(stochastic_duration)
}

/// Attach remote/hybrid or local GPU reserve dispatcher per `run_config`
/// (shared by `projection.rs` and `scenarios.rs`).
pub(crate) fn attach_reserve_dispatcher(
    run_config: &RunConfig,
    writer: &ProgressWriter,
    mut orchestrator: AlmOrchestrator,
) -> Result<
    (
        AlmOrchestrator,
        Option<actuarial_math::common::GpuDispatchProvenance>,
    ),
    u8,
> {
    let mut gpu_dispatch_provenance = None;
    if let Some(rw) = &run_config.remote_workers {
        use insurance_core::alm::{HybridDispatcher, LocalDispatcher, RemoteDispatcher};
        if rw.worker_urls.is_empty() {
            writer.validation_error(
                "remote_workers.worker_urls must be non-empty when the section is present",
            );
            return Err(1);
        }
        let local_use_gpu = run_config.use_gpu == Some(true);
        if local_use_gpu {
            gpu_dispatch_provenance = Some(crate::projection::probe_local_gpu_provenance(
                run_config.full_mechanics_horizon_months,
            ));
        }
        tracing::info!(
            workers = rw.worker_urls.len(),
            local_limit = rw.local_stochastic_limit,
            local_use_gpu,
            "remote reserve dispatch enabled",
        );
        orchestrator = orchestrator.with_reserve_dispatcher(Arc::new(HybridDispatcher {
            local: LocalDispatcher::default().with_use_gpu(local_use_gpu),
            remote: RemoteDispatcher::new(rw.worker_urls.clone()),
            local_stochastic_limit: rw.local_stochastic_limit,
        }));
    } else if crate::projection::should_auto_attach_local_gpu(run_config) {
        let (orch, prov) = crate::projection::maybe_attach_local_gpu_dispatcher(
            orchestrator,
            run_config.full_mechanics_horizon_months,
        );
        orchestrator = orch;
        gpu_dispatch_provenance = Some(prov);
    }
    Ok((orchestrator, gpu_dispatch_provenance))
}

/// Validate that an [`EconomicScenario`] provides finite `equity_return` for
/// every month `1..=projection_months` whenever equity-delta hedging is enabled
/// (`spec/va-dynamic-hedging` REQ-203).
pub(crate) fn validate_economic_scenario_equity_returns(
    run_config: &RunConfig,
    label: &str,
    econ: &insurance_core::alm::EconomicScenario,
) -> Result<(), String> {
    let Some(dh) = run_config.dynamic_hedging.as_ref().filter(|h| h.enabled) else {
        return Ok(());
    };
    if dh.target_delta_ratio <= 0.0 {
        return Ok(());
    }
    for month in 1..=run_config.projection_months {
        let has_eq = econ
            .months
            .get(month as usize)
            .and_then(|m| m.equity_return)
            .is_some_and(f64::is_finite);
        if !has_eq {
            return Err(format!(
                "dynamic_hedging.enabled with target_delta_ratio={} requires outer \
                 equity_return on every month 1..={} (REQ-203), but {label} month {month} \
                 has no finite equity_return",
                dh.target_delta_ratio, run_config.projection_months
            ));
        }
    }
    Ok(())
}

/// Validate outer scenario `equity_return` availability across all loaded
/// scenarios before running (`spec/va-dynamic-hedging` REQ-203).
pub(crate) fn validate_outer_equity_returns_for_hedging(
    run_config: &RunConfig,
    scenarios: &[actuarial_math::scenario::GeneratedScenario],
) -> Result<(), String> {
    if !run_config
        .dynamic_hedging
        .as_ref()
        .is_some_and(|h| h.enabled && h.target_delta_ratio > 0.0)
    {
        return Ok(());
    }
    for scen in scenarios {
        let econ = insurance_core::alm::scenario_runner::ScenarioRunner::convert_scenario(scen);
        let label = format!("scenario {}", scen.scenario_index);
        validate_economic_scenario_equity_returns(run_config, &label, &econ)?;
    }
    Ok(())
}

/// Summarize `run_config.scenario_based_reserves` for [`RunManifest`].
pub(crate) fn scenario_based_reserves_manifest_summary(
    run_config: &RunConfig,
) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for (block_id, specs) in &run_config.scenario_based_reserves {
        for spec in specs {
            m.insert(format!("{block_id}/{}", spec.name), spec.manifest_summary());
        }
    }
    m
}

/// Summarize `run_config.remote_workers` for [`RunManifest`].
pub(crate) fn remote_workers_manifest_summary(run_config: &RunConfig) -> Option<String> {
    run_config.remote_workers.as_ref().map(|rw| {
        format!(
            "urls={}; local_limit={}",
            rw.worker_urls.join(","),
            rw.local_stochastic_limit
        )
    })
}

// ============================================================================
// Unified Prepared-Run Orchestration & Single RunManifest Assembly (#599)
// ============================================================================

/// Inputs controlling shared ALM run preparation (`with_prepared_alm_run`).
pub(crate) struct PrepareAlmRunRequest<'a> {
    pub run_id: String,
    pub run_config: &'a RunConfig,
    pub data_dir: &'a Path,
    pub job_id: Option<String>,
    pub total_start: Instant,
    pub writer: &'a Arc<ProgressWriter>,
    pub load_audit_set: bool,
    /// Optional month-0 yield curve for PHNY evaluation. When `None`, falls
    /// back to the deterministic synthetic month-0 curve.
    pub month0_curve: Option<YieldCurve>,
    /// Emit `"Setting up ALM orchestrator"` phase progress after `run_started`.
    pub emit_orchestrator_phase: bool,
    /// Whether this run projects across an outer scenario fan (`run-scenarios` / `run-dirsa`).
    pub is_multi_scenario: bool,
}

/// Quality, coverage, and control evaluation fields attached to [`ManifestOutcome`].
#[derive(Clone)]
pub(crate) struct RunAssuranceOutcome {
    pub successful_policies: usize,
    pub failed_policies: usize,
    pub result_quality: actuarial_math::common::ResultQuality,
    pub publication_status: actuarial_math::common::PublicationStatus,
    pub diagnostic_rollup: actuarial_math::common::DiagnosticRollup,
    pub policy_coverage: actuarial_math::common::PolicyCoverageSummary,
    pub scenario_coverage: actuarial_math::common::CoverageSummary<u32>,
    pub control_report: actuarial_math::common::ControlEvaluationReport,
    pub completeness_disclosure: Option<actuarial_math::common::DistributionCompletenessDisclosure>,
}

/// Per-scenario GPU routing input distinguishing legitimately absent routing
/// (no `reserve_dispatcher` attached) from configured-but-unavailable routing
/// (poisoned/tainted mutex) (`#764`).
#[derive(Debug, Clone, Copy)]
pub(crate) enum GpuRoutingInput<'r> {
    Absent,
    Available(&'r actuarial_math::common::GpuRoutingReport),
    Unavailable,
}

impl<'r> GpuRoutingInput<'r> {
    pub(crate) fn from_outcome(
        report: Option<&'r actuarial_math::common::GpuRoutingReport>,
        unavailable: bool,
    ) -> Self {
        if unavailable {
            Self::Unavailable
        } else {
            match report {
                Some(r) => Self::Available(r),
                None => Self::Absent,
            }
        }
    }
}

/// Merge per-scenario GPU routing reports; returns `Ok(None)` iff all inputs
/// are `Absent`, preserves mixed `Absent`/`Available` optional-routing semantics,
/// and fails closed (`Err`) if any configured scenario is `Unavailable` (`#751`, `#764`).
pub(crate) fn assemble_gpu_routing<'r>(
    inputs: impl IntoIterator<Item = GpuRoutingInput<'r>>,
) -> Result<Option<actuarial_math::common::GpuRoutingReport>, String> {
    let mut merged: Option<actuarial_math::common::GpuRoutingReport> = None;
    for input in inputs {
        match input {
            GpuRoutingInput::Absent => {}
            GpuRoutingInput::Unavailable => {
                return Err(
                    "gpu_routing evidence unavailable due to poisoned mutex; refusing to publish partial aggregate routing"
                        .to_string(),
                );
            }
            GpuRoutingInput::Available(r) => match &mut merged {
                Some(m) => m.merge(r),
                None => merged = Some(r.clone()),
            },
        }
    }
    Ok(merged)
}

/// Execution-time outputs supplied to [`PreparedManifestContext::build_manifest`]
/// after single-scenario or multi-scenario projection finishes.
pub(crate) struct ManifestOutcome<'a> {
    pub total_policies: usize,
    pub blocks_processed: usize,
    pub captured_tables: Option<Vec<String>>,
    pub threshold_breaches: Vec<actuarial_math::common::manifest::ThresholdBreach>,
    pub aggregate_stochastic_reserve:
        BTreeMap<String, actuarial_math::gpvad::AggregateReserveProvenance>,
    pub phny_diagnostics: Vec<(u32, &'a [insurance_core::diagnostics::Diagnostic])>,
    pub va_greeks: Vec<&'a insurance_core::alm::VaBlockGreeks>,
    pub ul_greeks: Vec<&'a insurance_core::alm::UlBlockGreeks>,
    pub krd_optimization: BTreeMap<String, insurance_core::alm::KrdOptimizationBlockSummary>,
    pub hedge_summary: actuarial_math::common::HedgeSummaryOutcome,
    pub reinsurance_summary: actuarial_math::common::ReinsuranceSummaryOutcome,
    pub include_setup_warning_counts: bool,
    pub post_march_evidence: &'a PostMarchEvidence,
    pub replay_provenance: Option<&'a actuarial_math::common::ReplayProvenance>,
    pub assurance: Option<RunAssuranceOutcome>,
}

/// Decoupled manifest provenance state owned by [`PreparedRun`], so callers
/// (notably `projection.rs`) can consume `blocks` and drop `orchestrator`
/// before calling [`Self::build_manifest`].
pub(crate) struct PreparedManifestContext<'a> {
    pub run_id: String,
    pub run_config: &'a RunConfig,
    pub data_dir: &'a Path,
    pub total_start: Instant,
    pub chart: Arc<insurance_core::ChartOfAccounts>,
    pub manifest_inputs: Result<Arc<actuarial_math::common::manifest::ManifestInputs>, String>,
    pub product_mapping_bytes: Option<Arc<Vec<u8>>>,
    pub solved_premiums: Vec<crate::endowment_solve::SolvedEndowmentPremium>,
    pub per_outer: PerProductOuter,
    pub basis_bundle_refs: crate::alm_setup::ProductBundleRefs,
    pub reinvestment_modes: BTreeMap<String, String>,
    pub phny_flags: BTreeMap<String, String>,
    pub stochastic_duration: Option<insurance_core::alm::reinvestment::StochasticDurationConfig>,
    pub gpu_dispatch: Option<actuarial_math::common::GpuDispatchProvenance>,
    pub reinsurance: Option<LoadedReinsurance>,
    pub reinsurance_report: Option<insurance_core::alm::reinsurance::ReinsuranceValidationReport>,
    pub load_degradations: BTreeMap<String, usize>,
    pub setup_degradations: BTreeMap<String, usize>,
    pub admin_mismatches_count: usize,
    pub naer_divergences_count: usize,
    pub phny_count: usize,
    pub assumption_dispositions: Option<actuarial_math::common::AssumptionDispositionReport>,
    pub unsupported_warnings: Vec<String>,
    pub resolved_valuation_rules:
        BTreeMap<String, BTreeMap<String, actuarial_math::common::ResolvedValuationRule>>,
    pub valuation_seed: Arc<crate::valuation_cohorts::ValuationVerificationSeed>,
    pub numerical_policy: actuarial_math::common::NumericalPolicy,
}

impl<'a> PreparedManifestContext<'a> {
    /// Single canonical [`actuarial_math::common::manifest::RunManifest`]
    /// assembly shared by `run`, `run-scenarios`, and `run-dirsa`.
    pub(crate) fn build_manifest(
        &mut self,
        outcome: ManifestOutcome<'_>,
    ) -> Result<actuarial_math::common::manifest::RunManifest, String> {
        use actuarial_math::common::DynamicHedgeManifestProvenance;
        use actuarial_math::common::manifest::RunManifest;
        use insurance_core::diagnostics::DiagnosticCategory;

        crate::assets::merge_purchase_phny_flags(&mut self.phny_flags, &outcome.phny_diagnostics);

        let manifest_inputs = self.manifest_inputs.as_ref().map_err(Clone::clone)?;

        let mut degradation_counts = self.load_degradations.clone();
        if !self.unsupported_warnings.is_empty() {
            *degradation_counts
                .entry(
                    DiagnosticCategory::UnsupportedAssumption
                        .as_str()
                        .to_string(),
                )
                .or_insert(0) += self.unsupported_warnings.len();
        }
        for (cat, &n) in &self.setup_degradations {
            *degradation_counts.entry(cat.clone()).or_insert(0) += n;
        }
        if outcome.include_setup_warning_counts {
            if self.admin_mismatches_count > 0 {
                *degradation_counts
                    .entry(DiagnosticCategory::AdminValueMismatch.as_str().to_string())
                    .or_insert(0) += self.admin_mismatches_count;
            }
            if self.naer_divergences_count > 0 {
                *degradation_counts
                    .entry(
                        DiagnosticCategory::AssumptionOutOfRange
                            .as_str()
                            .to_string(),
                    )
                    .or_insert(0) += self.naer_divergences_count;
            }
            if self.phny_count > 0 {
                *degradation_counts
                    .entry(DiagnosticCategory::PhnyReviewThreshold.as_str().to_string())
                    .or_insert(0) += self.phny_count;
            }
        }
        let ev = outcome.post_march_evidence;
        for (cat, &n) in &ev.runtime_degradations {
            *degradation_counts.entry(cat.clone()).or_insert(0) += n;
        }

        let mut manifest = RunManifest::new_completed(
            self.run_id.clone(),
            self.run_config.projection_date,
            self.data_dir.to_string_lossy().to_string(),
        );
        manifest.run_name = self.run_config.run_name.clone();
        manifest.product_hashes = manifest_inputs.product_hashes.clone();
        manifest.assumption_hashes = manifest_inputs.assumption_hashes.clone();
        manifest.rate_table_hashes = manifest_inputs.rate_table_hashes.clone();
        manifest.lineage_fingerprints = manifest_inputs.lineage_fingerprints.clone();
        manifest.account_mapping_hash = Some(crate::util::account_mapping_fingerprint_from_bytes(
            self.product_mapping_bytes.as_deref().map(Vec::as_slice),
            &self.chart,
        ));
        manifest.total_policies = outcome.total_policies;
        manifest.successful_policies = outcome.total_policies;
        manifest.blocks_processed = outcome.blocks_processed;
        manifest.elapsed_ms = self.total_start.elapsed().as_millis() as u64;
        manifest.captured_tables = outcome.captured_tables;
        manifest.engine_build = Some({
            use crate::build_info::BuildInfoExt;
            crate::build_info::BuildInfo::current()
        });
        manifest.threshold_breaches = outcome.threshold_breaches;
        manifest.solved_endowment_premiums = self
            .solved_premiums
            .iter()
            .map(|s| (s.policy_id.clone(), s.solved_premium))
            .collect();
        manifest.outer_loop_bundle = self
            .per_outer
            .iter()
            .filter_map(|(pid, po)| po.bundle_ref.clone().map(|r| (pid.clone(), r)))
            .collect();
        manifest.basis_bundles = self.basis_bundle_refs.clone();
        manifest.reinvestment_modes = self.reinvestment_modes.clone();
        manifest.phny_flags = self.phny_flags.clone();
        manifest.scenario_based_reserves =
            scenario_based_reserves_manifest_summary(self.run_config);
        manifest.remote_workers = remote_workers_manifest_summary(self.run_config);
        manifest.stochastic_liability_duration = self
            .stochastic_duration
            .as_ref()
            .map(|c| c.manifest_summary());
        manifest.aggregate_stochastic_reserve = outcome.aggregate_stochastic_reserve;
        manifest.gpu_dispatch = self.gpu_dispatch.clone();
        manifest.gpu_routing = ev.gpu_routing.clone();
        manifest.cte_aggregation_grouping =
            Some(self.run_config.cte_aggregation_grouping.unwrap_or_default());
        manifest.reconciliation_mode =
            Some(self.run_config.reconciliation_mode.unwrap_or_default());
        manifest.decrement_mode = (!self.run_config.decrement_mode.is_expected_fractional())
            .then_some(self.run_config.decrement_mode);
        manifest.family_reconciliation_modes = ev.family_reconciliation_modes.clone();
        manifest.va_greeks = insurance_core::alm::VaBlockGreeks::manifest_provenance(
            self.run_config.va_greeks.as_ref(),
            outcome.va_greeks,
        );
        manifest.ul_greeks = insurance_core::alm::ul_greeks_manifest_provenance(
            self.run_config.ul_greeks.as_ref(),
            outcome.ul_greeks,
        );
        manifest.krd_method = ev.krd_method;
        manifest.degradation_counts = degradation_counts;
        manifest.krd_optimization = outcome.krd_optimization;
        manifest.dynamic_hedging = DynamicHedgeManifestProvenance::from_config_and_outcome(
            self.run_config.dynamic_hedging.as_ref(),
            self.run_config.va_greeks.as_ref(),
            outcome.hedge_summary,
        );
        manifest.reinsurance = build_reinsurance_manifest_provenance(
            self.reinsurance.as_ref(),
            self.reinsurance_report.as_ref(),
            outcome.reinsurance_summary,
        );
        manifest.research_exception = self.run_config.research_exception.clone();
        manifest.assumption_dispositions = self.assumption_dispositions.clone();
        manifest.resolved_valuation_rules = self.resolved_valuation_rules.clone();
        manifest.valuation_verification = ev.valuation_verification.clone();
        manifest.numerical_policy = Some(self.numerical_policy.clone());
        manifest.numerical_verification = ev.numerical_verification.clone();
        manifest.population_verification = ev.population_verification.as_report().cloned();
        manifest.contract_value_verification = ev.contract_value_verification.as_report().cloned();
        manifest.reinsurance_verification = ev.reinsurance_verification.as_report().cloned();
        manifest.reserve_coverage_verification =
            ev.reserve_coverage_verification.as_report().cloned();
        manifest.asset_verification = ev.asset_verification.as_report().cloned();
        manifest.accounting_verification = ev.accounting_verification.as_report().cloned();
        manifest.replay_provenance = outcome.replay_provenance.cloned();
        if let Some(a) = outcome.assurance {
            manifest.successful_policies = a.successful_policies;
            manifest.failed_policies = a.failed_policies;
            manifest.result_quality = Some(a.result_quality);
            manifest.publication_status = Some(a.publication_status);
            manifest.diagnostic_rollup = Some(a.diagnostic_rollup);
            manifest.policy_coverage = Some(a.policy_coverage);
            manifest.scenario_coverage = Some(a.scenario_coverage);
            manifest.control_report = Some(a.control_report);
            manifest.completeness_disclosure = a.completeness_disclosure;
        }
        Ok(manifest)
    }
}

// ============================================================================
// Shared Post-March Quality, Coverage, Threshold & Control Pipeline (#631, #632)
// ============================================================================

/// Freeze pre-run policy coverage from `groups` and record all policies placed
/// into `blocks` (`#632` QLT-01, `REQ-301`).
pub(crate) fn freeze_and_verify_policy_coverage(
    groups: &[AffinityGroup],
    blocks: &[insurance_core::alm::BlockState],
) -> Result<
    (
        actuarial_math::common::PolicyCoverageSummary,
        HashMap<String, Vec<String>>,
    ),
    String,
> {
    use actuarial_math::common::{IdCoverageLedger, PolicyCoverageSummary};

    let mut expected_run = Vec::new();
    let mut expected_by_block: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for g in groups {
        let blk = expected_by_block.entry(g.block_id.clone()).or_default();
        for c in &g.contracts {
            let pid = c.policy_id.to_string();
            expected_run.push(pid.clone());
            blk.push(pid);
        }
    }
    let mut run_ledger = IdCoverageLedger::freeze(expected_run)?;
    let mut block_ledgers: BTreeMap<String, IdCoverageLedger<String>> = BTreeMap::new();
    for (bid, pids) in expected_by_block {
        block_ledgers.insert(bid, IdCoverageLedger::freeze(pids)?);
    }

    for block in blocks {
        for entry in &block.policies {
            run_ledger.record_completed(entry.policy_id.clone());
            if let Some(bl) = block_ledgers.get_mut(&block.block_id) {
                bl.record_completed(entry.policy_id.clone());
            } else {
                let mut unexpected_bl = IdCoverageLedger::freeze(Vec::<String>::new())?;
                unexpected_bl.record_completed(entry.policy_id.clone());
                block_ledgers.insert(block.block_id.clone(), unexpected_bl);
            }
        }
    }

    let by_block = block_ledgers
        .into_iter()
        .map(|(bid, l)| (bid, l.finalize()))
        .collect();
    let block_policies = insurance_core::alm::scenario_runner::block_policy_inventory(blocks);
    Ok((
        PolicyCoverageSummary {
            run: run_ledger.finalize(),
            by_block,
        },
        block_policies,
    ))
}

/// Evaluate configured per-category diagnostic rate thresholds against a
/// [`actuarial_math::common::DiagnosticRollup`] (`#632` QLT-02).
pub(crate) fn evaluate_error_thresholds_from_rollup(
    rollup: &actuarial_math::common::DiagnosticRollup,
    cfg: &rips::engine::ErrorThresholdsConfig,
    policy_count: usize,
    projection_months: u32,
) -> Vec<actuarial_math::common::manifest::ThresholdBreach> {
    use actuarial_math::common::manifest::ThresholdBreach;
    use insurance_core::diagnostics::DiagnosticCategory;

    let policy_months = (policy_count as u64) * (projection_months as u64);
    if policy_months == 0 {
        return Vec::new();
    }

    let monitored = [
        DiagnosticCategory::NegativeAccountValue,
        DiagnosticCategory::NlgFailure,
        DiagnosticCategory::Tax7702Violation,
        DiagnosticCategory::ReserveCalculationFailed,
        DiagnosticCategory::PolicyStepFailed,
        DiagnosticCategory::UnexpectedCalculationResult,
        DiagnosticCategory::AssumptionOutOfRange,
        DiagnosticCategory::ProjectionTruncated,
    ];

    let mut breaches = Vec::new();
    for category in monitored {
        let Some(threshold) = cfg.for_category(category) else {
            continue;
        };
        let count = rollup
            .categories
            .get(category.as_str())
            .map_or(0, |c| c.warning_count + c.error_count + c.critical_count);
        let rate = count as f64 / policy_months as f64;
        if rate > threshold {
            breaches.push(ThresholdBreach {
                category: category.as_str().to_string(),
                count: count as u64,
                policy_months,
                rate,
                threshold,
            });
        }
    }
    breaches.sort_by(|a, b| a.category.cmp(&b.category));
    breaches
}

/// Union per-scenario and run-wide [`ThresholdBreach`] lists deterministically (`#632` QLT-02).
pub(crate) fn union_threshold_breaches(
    existing: &mut BTreeMap<String, actuarial_math::common::manifest::ThresholdBreach>,
    incoming: Vec<actuarial_math::common::manifest::ThresholdBreach>,
) {
    for b in incoming {
        existing
            .entry(b.category.clone())
            .and_modify(|cur| {
                if b.rate > cur.rate {
                    *cur = b.clone();
                }
            })
            .or_insert(b);
    }
}

/// Fold pre-march load/setup warnings into a run-level [`DiagnosticRollup`].
#[expect(clippy::too_many_arguments)]
pub(crate) fn fold_pre_march_warnings_into_rollup(
    rollup: &mut actuarial_math::common::DiagnosticRollup,
    load_degradations: &BTreeMap<String, usize>,
    unsupported_warnings: &[String],
    setup_degradations: &BTreeMap<String, usize>,
    admin_mismatches: &[String],
    naer_divergences: &[NaerDivergence],
    phny: &[insurance_core::alm::reinvestment::PhnyFlag],
    include_setup_diags: bool,
) {
    use insurance_core::diagnostics::DiagnosticCategory as Cat;
    let mut add_warn = |cat: &str, count: usize, example: Option<String>| {
        if count == 0 {
            return;
        }
        rollup.warning_count += count;
        let entry = rollup.categories.entry(cat.to_string()).or_default();
        entry.warning_count += count;
        if entry.first_example.is_none() {
            entry.first_example = example;
        }
    };
    for (cat, &n) in load_degradations {
        let msg = format!("contract load degradation '{cat}' recorded for {n} row(s)");
        add_warn(cat, n, Some(msg));
    }
    add_warn(
        Cat::UnsupportedAssumption.as_str(),
        unsupported_warnings.len(),
        unsupported_warnings.first().cloned(),
    );
    if include_setup_diags {
        for (cat, &n) in setup_degradations {
            let msg = format!("in-force setup fallback '{cat}' triggered for {n} contract(s)");
            add_warn(Cat::AssumptionsMissing.as_str(), n, Some(msg));
        }
        add_warn(
            Cat::AdminValueMismatch.as_str(),
            admin_mismatches.len(),
            admin_mismatches.first().cloned(),
        );
        add_warn(
            Cat::AssumptionOutOfRange.as_str(),
            naer_divergences.len(),
            naer_divergences
                .first()
                .map(NaerDivergence::warning_message),
        );
        let phny_ex = phny
            .first()
            .map(|f| format!("{}: {} — AG 53 review threshold", f.key(), f.summary()));
        add_warn(Cat::PhnyReviewThreshold.as_str(), phny.len(), phny_ex);
    }
}

/// Unconditionally surface `Error`/`Critical` diagnostics in the progress stream (`#632` QLT-02).
pub(crate) fn report_error_diagnostics_from_rollup(
    writer: &ProgressWriter,
    rollup: &actuarial_math::common::DiagnosticRollup,
) {
    let total = rollup.error_count + rollup.critical_count;
    if total == 0 {
        return;
    }
    let detail: Vec<String> = rollup
        .categories
        .iter()
        .filter_map(|(cat, sum)| {
            let n = sum.error_count + sum.critical_count;
            let first = sum.first_example.as_deref().unwrap_or("unspecified error");
            (n > 0).then(|| format!("{cat} × {n} (first: {first})"))
        })
        .collect();
    tracing::warn!(total, "run recorded ERROR-severity diagnostics");
    writer.validation_error(&format!(
        "the run finished but recorded {total} ERROR-severity diagnostic(s); results for \
         the affected policy-months are absent, not zero. {}",
        detail.join("; ")
    ));
}

/// Freeze and validate the effective [`actuarial_math::common::NumericalPolicy`]
/// prior to run execution (`spec/numerical-policy/`, `#642` NUM-01).
/// Frozen numerical policy plus optional raw `numerical_policy_file` bytes (`#849`).
pub(crate) type FrozenNumericalPolicy = (
    actuarial_math::common::NumericalPolicy,
    Option<(PathBuf, Vec<u8>)>,
);

/// Freeze the numerical policy and return the exact `(resolved_path, raw_bytes)`
/// read when `numerical_policy_file` is configured so replay capture pins the
/// exact open-time bytes (`#849`).
pub(crate) fn freeze_numerical_policy_with_bytes(
    run_config: &RunConfig,
    data_dir: &Path,
) -> Result<FrozenNumericalPolicy, String> {
    use actuarial_math::common::NumericalPolicy;

    let base = NumericalPolicy::default_policy();
    let (policy, snapshot) = match run_config.numerical_policy_file.as_deref() {
        Some(raw_path) => {
            let resolved = crate::util::resolve_relative(data_dir, raw_path);
            let raw_bytes = std::fs::read(&resolved)
                .map_err(|e| format!("read numerical_policy_file '{}': {e}", resolved.display()))?;
            let toml_str = std::str::from_utf8(&raw_bytes).map_err(|e| {
                format!(
                    "numerical_policy_file '{}' is not valid UTF-8: {e}",
                    resolved.display()
                )
            })?;
            let p = base.apply_toml_override(toml_str, run_config.research_exception.as_ref())?;
            (p, Some((resolved, raw_bytes)))
        }
        None => (base, None),
    };
    policy.verify_hash()?;
    Ok((policy, snapshot))
}

/// Scan single-scenario ALM block outputs for non-finite values under the frozen
/// [`actuarial_math::common::NumericalPolicy`] (`#642` NUM-02, NUM-03).
pub(crate) fn build_single_run_numerical_verification(
    policy: &actuarial_math::common::NumericalPolicy,
    result: &insurance_core::alm::AlmRunResult,
) -> actuarial_math::common::NumericalVerificationReport {
    let mut nonfinite_values_detected = 0usize;
    let mut violations = Vec::new();
    let mut block_ids: Vec<&String> = result.block_results.keys().collect();
    block_ids.sort();
    for block_id in block_ids {
        for m in &result.block_results[block_id] {
            for (field, val) in [
                ("credited_rate", m.credited_rate),
                ("earned_rate", m.earned_rate),
                ("total_account_value", m.total_account_value),
                ("total_policy_loans", m.total_policy_loans),
                ("net_cash_flow", m.cash_flows.net_cash_flow),
                ("asset_cash", m.ending_asset_portfolio.cash),
                ("asset_book_value", m.ending_asset_portfolio.book_value),
                ("asset_market_value", m.ending_asset_portfolio.market_value),
            ] {
                if !val.is_finite() {
                    nonfinite_values_detected += 1;
                    violations.push(format!(
                        "NUM-02: non-finite {field} ({val}) in block '{block_id}' month {}",
                        m.month
                    ));
                }
            }
            let mut bases: Vec<&String> = m.total_reserves.keys().collect();
            bases.sort();
            for basis in bases {
                let val = m.total_reserves[basis];
                if !val.is_finite() {
                    nonfinite_values_detected += 1;
                    violations.push(format!(
                        "NUM-02: non-finite reserve[{basis}] ({val}) in block '{block_id}' month {}",
                        m.month
                    ));
                }
            }
        }
    }
    actuarial_math::common::NumericalVerificationReport {
        policy_version: policy.policy_version.clone(),
        policy_hash: policy.policy_hash.clone(),
        nonfinite_values_detected,
        series_reports: Vec::new(),
        draw_reports: Vec::new(),
        violations,
    }
}

/// Scan multi-scenario summaries for non-finite values under the frozen
/// [`actuarial_math::common::NumericalPolicy`] (`#642` NUM-02, NUM-03).
pub(crate) fn build_multi_scenario_numerical_verification(
    policy: &actuarial_math::common::NumericalPolicy,
    summaries: &[&insurance_core::alm::scenario_runner::ScenarioSummary],
) -> actuarial_math::common::NumericalVerificationReport {
    let mut nonfinite_values_detected = 0usize;
    let mut violations = Vec::new();
    for s in summaries {
        for (field, val) in [
            ("final_total_account_value", s.final_total_account_value),
            ("total_net_cash_flow", s.total_net_cash_flow),
        ] {
            if !val.is_finite() {
                nonfinite_values_detected += 1;
                violations.push(format!(
                    "NUM-02: non-finite {field} ({val}) in scenario {}",
                    s.scenario_index
                ));
            }
        }
        let mut bases: Vec<&String> = s.final_reserves.keys().collect();
        bases.sort();
        for basis in bases {
            let val = s.final_reserves[basis];
            if !val.is_finite() {
                nonfinite_values_detected += 1;
                violations.push(format!(
                    "NUM-02: non-finite final_reserves[{basis}] ({val}) in scenario {}",
                    s.scenario_index
                ));
            }
        }
        let mut prof_bases: Vec<&String> = s.reserve_profile.keys().collect();
        prof_bases.sort();
        for basis in prof_bases {
            for (month_idx, &val) in s.reserve_profile[basis].iter().enumerate() {
                if !val.is_finite() {
                    nonfinite_values_detected += 1;
                    violations.push(format!(
                        "NUM-02: non-finite reserve_profile[{basis}][{month_idx}] ({val}) in scenario {}",
                        s.scenario_index
                    ));
                }
            }
        }
    }
    actuarial_math::common::NumericalVerificationReport {
        policy_version: policy.policy_version.clone(),
        policy_hash: policy.policy_hash.clone(),
        nonfinite_values_detected,
        series_reports: Vec::new(),
        draw_reports: Vec::new(),
        violations,
    }
}

/// Diagnostic error naming the reconciliation family and real `scenario_index`(es)
/// that failed post-march evidence assembly (`#855`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct PostMarchEvidenceError {
    pub family: &'static str,
    pub scenario_indices: Vec<u32>,
    pub detail: String,
}

impl std::fmt::Display for PostMarchEvidenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.scenario_indices.is_empty() {
            write!(f, "family '{}': {}", self.family, self.detail)
        } else {
            write!(
                f,
                "family '{}' scenario_index {:?}: {}",
                self.family, self.scenario_indices, self.detail
            )
        }
    }
}

/// Verified report or preserved family/scenario failure reason (`#855`).
#[derive(Debug, Clone, Default)]
pub(crate) enum FamilyEvidence<T> {
    #[default]
    NotProvided,
    Available(T),
    Failed(PostMarchEvidenceError),
}

impl<T> FamilyEvidence<T> {
    pub(crate) fn as_report(&self) -> Option<&T> {
        if let Self::Available(v) = self {
            Some(v)
        } else {
            None
        }
    }
    pub(crate) fn error(&self) -> Option<&PostMarchEvidenceError> {
        if let Self::Failed(e) = self {
            Some(e)
        } else {
            None
        }
    }
}

impl<T> From<Result<T, PostMarchEvidenceError>> for FamilyEvidence<T> {
    fn from(res: Result<T, PostMarchEvidenceError>) -> Self {
        res.map_or_else(Self::Failed, Self::Available)
    }
}

impl<T> From<Option<T>> for FamilyEvidence<T> {
    fn from(opt: Option<T>) -> Self {
        opt.map_or(Self::NotProvided, Self::Available)
    }
}

/// Single immutable post-march evidence set consumed by controls, replay, and manifest (`#855`).
#[derive(Debug, Clone, Default)]
pub(crate) struct PostMarchEvidence {
    pub is_multi_scenario: bool,
    pub outer_scenario_count: usize,
    pub gpu_routing: Option<actuarial_math::common::GpuRoutingReport>,
    pub krd_method: Option<actuarial_math::interest::KeyRateMethod>,
    pub runtime_degradations: BTreeMap<String, usize>,
    pub family_reconciliation_modes:
        BTreeMap<String, actuarial_math::common::FamilyReconciliationMode>,
    pub valuation_verification: Option<actuarial_math::common::ValuationVerificationReport>,
    pub numerical_verification: Option<actuarial_math::common::NumericalVerificationReport>,
    pub population_verification:
        FamilyEvidence<actuarial_math::common::PopulationVerificationReport>,
    pub contract_value_verification:
        FamilyEvidence<actuarial_math::common::ContractValueVerificationReport>,
    pub reinsurance_verification:
        FamilyEvidence<actuarial_math::common::ReinsuranceVerificationReport>,
    pub reserve_coverage_verification:
        FamilyEvidence<actuarial_math::common::ReserveCoverageVerificationReport>,
    pub asset_verification: FamilyEvidence<actuarial_math::common::AssetVerificationReport>,
    pub accounting_verification:
        FamilyEvidence<actuarial_math::common::AccountingVerificationReport>,
}

impl PostMarchEvidence {
    pub(crate) fn evidence_errors(&self) -> BTreeMap<&'static str, &PostMarchEvidenceError> {
        [
            ("population", self.population_verification.error()),
            ("contract_value", self.contract_value_verification.error()),
            ("reinsurance", self.reinsurance_verification.error()),
            (
                "reserve_coverage",
                self.reserve_coverage_verification.error(),
            ),
            ("asset", self.asset_verification.error()),
            ("accounting", self.accounting_verification.error()),
        ]
        .into_iter()
        .filter_map(|(name, err)| err.map(|e| (name, e)))
        .collect()
    }

    pub(crate) fn accounting_mode(
        &self,
    ) -> Option<actuarial_math::common::FamilyReconciliationMode> {
        self.family_reconciliation_modes.get("accounting").copied()
    }
}

fn single_family_evidence<T>(family: &'static str, opt: Option<T>) -> FamilyEvidence<T> {
    opt.map_or_else(
        || {
            FamilyEvidence::Failed(PostMarchEvidenceError {
                family,
                scenario_indices: vec![0],
                detail: format!("single-scenario run produced no {family} verification report"),
            })
        },
        FamilyEvidence::Available,
    )
}

fn evidence_err(
    family: &'static str,
    scenario_indices: Vec<u32>,
    detail: String,
) -> PostMarchEvidenceError {
    let err = PostMarchEvidenceError {
        family,
        scenario_indices,
        detail,
    };
    tracing::error!(family, error = %err, "{family} verification evidence error");
    err
}

/// Collect and validate per-scenario reports, preserving missing/mismatched real `scenario_index`es (`#855`).
fn collect_scenario_family_reports<'a, T>(
    family: &'static str,
    summaries: &'a [&'a insurance_core::alm::scenario_runner::ScenarioSummary],
    policy: &actuarial_math::common::NumericalPolicy,
    extract: impl Fn(&'a insurance_core::alm::scenario_runner::ScenarioSummary) -> Option<&'a T>,
    policy_hash_of: impl Fn(&T) -> &str,
) -> Result<Vec<&'a T>, PostMarchEvidenceError> {
    if summaries.is_empty() {
        let msg = format!("no completed scenarios available to merge {family} evidence");
        return Err(evidence_err(family, Vec::new(), msg));
    }
    let mut missing = Vec::new();
    let mut present = Vec::with_capacity(summaries.len());
    for s in summaries {
        match extract(s) {
            Some(r) => present.push((s.scenario_index, r)),
            None => missing.push(s.scenario_index),
        }
    }
    if !missing.is_empty() {
        return Err(evidence_err(
            family,
            missing,
            format!("missing {family} verification report"),
        ));
    }
    let expected_hash = policy.compute_hash().map_err(|d| {
        evidence_err(
            family,
            summaries.iter().map(|s| s.scenario_index).collect(),
            format!("numerical policy hash computation failed: {d}"),
        )
    })?;
    let mut mismatched = Vec::new();
    let mut details = Vec::new();
    for &(sid, r) in &present {
        let got = policy_hash_of(r);
        if got.trim().is_empty() || got != expected_hash {
            mismatched.push(sid);
            details.push(format!("scenario[{sid}]='{got}'"));
        }
    }
    if !mismatched.is_empty() {
        let msg = format!(
            "numerical_policy_hash mismatch against expected '{expected_hash}': {}",
            details.join(", ")
        );
        return Err(evidence_err(family, mismatched, msg));
    }
    Ok(present.into_iter().map(|(_, r)| r).collect())
}

fn merge_family_reports<'a, T: 'a, R>(
    family: &'static str,
    policy: &actuarial_math::common::NumericalPolicy,
    summaries: &'a [&'a insurance_core::alm::scenario_runner::ScenarioSummary],
    extract: impl Fn(&'a insurance_core::alm::scenario_runner::ScenarioSummary) -> Option<&'a T>,
    policy_hash_of: impl Fn(&T) -> &str,
    merge: impl FnOnce(&[&'a T], &actuarial_math::common::NumericalPolicy) -> Result<R, String>,
) -> Result<R, PostMarchEvidenceError> {
    let reports =
        collect_scenario_family_reports(family, summaries, policy, extract, policy_hash_of)?;
    merge(&reports, policy).map_err(|e| {
        evidence_err(
            family,
            summaries.iter().map(|s| s.scenario_index).collect(),
            e,
        )
    })
}

macro_rules! multi_verif_builder {
    ($doc:literal, $fam:literal, $fn_name:ident, $report:ty, $field:ident, $merge:ident) => {
        #[doc = $doc]
        pub(crate) fn $fn_name(
            policy: &actuarial_math::common::NumericalPolicy,
            summaries: &[&insurance_core::alm::scenario_runner::ScenarioSummary],
        ) -> Result<$report, PostMarchEvidenceError> {
            merge_family_reports(
                $fam,
                policy,
                summaries,
                |s| s.$field.as_ref(),
                |r| &r.numerical_policy_hash,
                actuarial_math::common::$merge,
            )
        }
    };
}
multi_verif_builder!(
    "Merge population reports (`#633`, `#855`).",
    "population",
    build_multi_scenario_population_verification,
    actuarial_math::common::PopulationVerificationReport,
    population_verification,
    merge_scenario_population_reports
);
multi_verif_builder!(
    "Merge contract-value reports (`#634`, `#855`).",
    "contract_value",
    build_multi_scenario_contract_value_verification,
    actuarial_math::common::ContractValueVerificationReport,
    contract_value_verification,
    merge_scenario_contract_value_reports
);
multi_verif_builder!(
    "Merge reserve-coverage reports (`#641`, `#855`).",
    "reserve_coverage",
    build_multi_scenario_reserve_coverage_verification,
    actuarial_math::common::ReserveCoverageVerificationReport,
    reserve_coverage_verification,
    merge_scenario_reserve_coverage_reports
);
multi_verif_builder!(
    "Merge asset reports (`#638`, `#855`).",
    "asset",
    build_multi_scenario_asset_verification,
    actuarial_math::common::AssetVerificationReport,
    asset_verification,
    merge_scenario_asset_reports
);

/// Merge per-scenario reinsurance verification reports and optional cross-scenario audit (`#636`, `#855`).
pub(crate) fn build_multi_scenario_reinsurance_verification(
    policy: &actuarial_math::common::NumericalPolicy,
    summaries: &[&insurance_core::alm::scenario_runner::ScenarioSummary],
    multi_scenario_reinsurance: Option<
        &BTreeMap<String, actuarial_math::reinsurance::MultiScenarioBlockReinsuranceSummary>,
    >,
) -> Result<actuarial_math::common::ReinsuranceVerificationReport, PostMarchEvidenceError> {
    let sids = || summaries.iter().map(|s| s.scenario_index).collect();
    let reports = collect_scenario_family_reports(
        "reinsurance",
        summaries,
        policy,
        |s| s.reinsurance_verification.as_ref(),
        |r| &r.numerical_policy_hash,
    )?;
    let audit = if let Some(reported) = multi_scenario_reinsurance {
        let audit_input = actuarial_math::common::MultiScenarioReinsuranceAuditInput {
            expected_scenarios: summaries.len(),
            snapshots: summaries
                .iter()
                .map(|s| actuarial_math::common::ScenarioReinsuranceSnapshot {
                    scenario_id: s.scenario_index,
                    blocks: s.reinsurance_summary.clone(),
                })
                .collect(),
            reported: reported.clone(),
        };
        Some(
            actuarial_math::common::audit_multi_scenario_reinsurance(&audit_input, policy)
                .map_err(|e| {
                    evidence_err(
                        "reinsurance",
                        sids(),
                        format!("multi-scenario reinsurance audit failed: {e}"),
                    )
                })?,
        )
    } else {
        None
    };
    actuarial_math::common::merge_scenario_reinsurance_reports(&reports, audit.as_ref(), policy)
        .map_err(|e| evidence_err("reinsurance", sids(), e))
}

/// Result of timing the shared single-run accounting reconciliation call (`#763`).
pub(crate) struct AccountingVerificationRun {
    pub report: Option<actuarial_math::common::AccountingVerificationReport>,
    pub timing: insurance_core::alm::ComponentTiming,
    pub retained: Vec<insurance_core::alm::RetainedEvidence>,
}

/// Build an offline/projection-side [`actuarial_math::common::AccountingVerificationReport`]
/// for a single scenario (`#637` `ACC-01..03`), timed around input construction
/// and reconciliation (`#763`). Returns `report: None` and skipped timing when
/// no `product_mappings` config is present.
pub(crate) fn build_single_run_accounting_verification(
    alm_result: &insurance_core::alm::AlmRunResult,
    mapping_config: Option<&actuarial_math::product::ProductMappingConfig>,
    chart: &insurance_core::ChartOfAccounts,
    scenario_id: usize,
    projection_start_date: NaiveDate,
    product_codes_by_product: &HashMap<String, String>,
    policy: &actuarial_math::common::NumericalPolicy,
) -> Result<AccountingVerificationRun, String> {
    let Some(cfg) = mapping_config else {
        return Ok(AccountingVerificationRun {
            report: None,
            timing: insurance_core::alm::ComponentTiming::skipped(),
            retained: Vec::new(),
        });
    };
    let timer = insurance_core::alm::ComponentTimer::start();
    let mut opts =
        insurance_core::alm::accounting_reconciliation::AlmAccountingReconciliationOptions::offline(
            projection_start_date,
        );
    opts.scenario_id = scenario_id;
    opts.product_codes_by_product = product_codes_by_product.clone();
    let (report, retained) =
        insurance_core::alm::accounting_reconciliation::reconcile_alm_accounting_with_evidence(
            alm_result, cfg, chart, &opts, policy,
        )?;
    Ok(AccountingVerificationRun {
        report: Some(report),
        timing: timer.finish(),
        retained,
    })
}

/// Aggregate completed scenarios' per-scenario accounting verification reports (`#637` `ACC-01..03`, `#855`).
pub(crate) fn build_multi_scenario_accounting_verification(
    summaries: &[&insurance_core::alm::scenario_runner::ScenarioSummary],
    per_scenario: &BTreeMap<u32, actuarial_math::common::AccountingVerificationReport>,
) -> Result<actuarial_math::common::AccountingVerificationReport, PostMarchEvidenceError> {
    if summaries.is_empty() {
        let err = PostMarchEvidenceError {
            family: "accounting",
            scenario_indices: Vec::new(),
            detail: "no completed scenarios available to merge accounting evidence".into(),
        };
        tracing::error!(family = "accounting", error = %err, "accounting verification evidence unavailable");
        return Err(err);
    }
    let mut missing = Vec::new();
    let mut reports = Vec::with_capacity(summaries.len());
    for s in summaries {
        match per_scenario.get(&s.scenario_index) {
            Some(r) => reports.push(r),
            None => missing.push(s.scenario_index),
        }
    }
    if !missing.is_empty() {
        let err = PostMarchEvidenceError {
            family: "accounting",
            scenario_indices: missing,
            detail: "missing accounting verification report".into(),
        };
        tracing::error!(family = "accounting", error = %err, "accounting verification evidence missing");
        return Err(err);
    }
    Ok(actuarial_math::common::aggregate_multi_scenario_accounting_verification(&reports))
}

/// Inputs to single-scenario post-march evidence collection (`#855`).
pub(crate) struct SingleScenarioEvidenceInput<'a> {
    pub run_config: &'a RunConfig,
    pub result: &'a insurance_core::alm::AlmRunResult,
    pub valuation_seed: &'a crate::valuation_cohorts::ValuationVerificationSeed,
    pub breakdown_audit_acc: crate::valuation_cohorts::BreakdownAuditAccumulator,
    pub audit_reserve_breakdowns:
        &'a HashMap<(String, u32, String), flexible_engine::breakdown::ReserveBreakdown>,
    pub numerical_policy: &'a actuarial_math::common::NumericalPolicy,
    pub accounting_report: Option<actuarial_math::common::AccountingVerificationReport>,
}

/// Collect one immutable [`PostMarchEvidence`] set for a single-scenario run (`#855`).
pub(crate) fn collect_single_scenario_post_march_evidence(
    input: SingleScenarioEvidenceInput<'_>,
) -> Result<PostMarchEvidence, String> {
    use actuarial_math::common::FamilyReconciliationMode as FamMode;
    use insurance_core::diagnostics::{DiagnosticCategory as Cat, Severity};
    let r = input.result;
    let gpu_routing = assemble_gpu_routing([GpuRoutingInput::from_outcome(
        r.gpu_routing.as_ref(),
        r.gpu_routing_unavailable,
    )])?;
    let mut runtime_degradations = BTreeMap::new();
    for d in &r.diagnostics {
        if d.severity >= Severity::Warning || d.category == Cat::LapseTableTailCarryForward {
            *runtime_degradations
                .entry(d.category.as_str().to_string())
                .or_insert(0) += 1;
        }
    }
    insurance_core::diagnostics::apply_monthly_counts_to_degradations(
        &mut runtime_degradations,
        &r.monthly_diagnostic_counts,
    );
    let valuation_verification = input.valuation_seed.verify_single_run_valuation(
        r,
        input.breakdown_audit_acc,
        input.audit_reserve_breakdowns,
    );
    let numerical_verification = Some(build_single_run_numerical_verification(
        input.numerical_policy,
        r,
    ));
    let reinsurance_verification = if input.run_config.reinsurance_config.is_some() {
        single_family_evidence("reinsurance", r.reinsurance_verification.clone())
    } else {
        FamilyEvidence::from(r.reinsurance_verification.clone())
    };
    let accounting_verification = single_family_evidence("accounting", input.accounting_report);
    let rec_mode = input.run_config.reconciliation_mode.unwrap_or_default();
    let acc_mode = accounting_verification
        .as_report()
        .map(|_| FamMode::batch_only(rec_mode));
    let family_reconciliation_modes = family_reconciliation_modes(&r.assurance_timing, acc_mode);
    Ok(PostMarchEvidence {
        is_multi_scenario: false,
        outer_scenario_count: 1,
        gpu_routing,
        krd_method: r.executed_krd_method,
        runtime_degradations,
        family_reconciliation_modes,
        valuation_verification,
        numerical_verification,
        population_verification: single_family_evidence(
            "population",
            r.population_verification.clone(),
        ),
        contract_value_verification: single_family_evidence(
            "contract_value",
            r.contract_value_verification.clone(),
        ),
        reinsurance_verification,
        reserve_coverage_verification: single_family_evidence(
            "reserve_coverage",
            r.reserve_coverage_verification.clone(),
        ),
        asset_verification: single_family_evidence("asset", r.asset_verification.clone()),
        accounting_verification,
    })
}

/// Observed `(cte_level, metric -> (base_cte, discrete_naic_cte))` pairs from model risk (`#855`).
pub(crate) type ModelRiskObserved<'a> = (f64, &'a BTreeMap<String, (f64, f64)>);

/// Inputs to multi-scenario post-march evidence collection (`#855`).
pub(crate) struct MultiScenarioEvidenceInput<'a> {
    pub run_config: &'a RunConfig,
    pub outer_scenario_count: usize,
    pub all_summaries: &'a [insurance_core::alm::scenario_runner::ScenarioSummary],
    pub complete_summaries: &'a [&'a insurance_core::alm::scenario_runner::ScenarioSummary],
    pub valuation_seed: &'a crate::valuation_cohorts::ValuationVerificationSeed,
    pub numerical_policy: &'a actuarial_math::common::NumericalPolicy,
    pub model_risk_observed: Option<ModelRiskObserved<'a>>,
    pub multi_scenario_reinsurance: Option<
        &'a BTreeMap<String, actuarial_math::reinsurance::MultiScenarioBlockReinsuranceSummary>,
    >,
    pub accounting_by_scenario:
        &'a BTreeMap<u32, actuarial_math::common::AccountingVerificationReport>,
    pub orchestrator_assurance_timing: &'a insurance_core::alm::AssuranceComponentTimings,
}

/// Collect one immutable [`PostMarchEvidence`] set for a multi-scenario run (`#855`).
pub(crate) fn collect_multi_scenario_post_march_evidence(
    input: MultiScenarioEvidenceInput<'_>,
) -> Result<PostMarchEvidence, String> {
    use actuarial_math::common::{
        AccountingVerificationReport as AccRep, FamilyReconciliationMode as FamMode,
    };
    let (pol, cs) = (input.numerical_policy, input.complete_summaries);
    let gpu_routing = assemble_gpu_routing(input.all_summaries.iter().map(|s| {
        GpuRoutingInput::from_outcome(s.gpu_routing.as_ref(), s.gpu_routing_unavailable)
    }))?;
    let krd_method = insurance_core::alm::resolve_executed_krd_method(
        input.all_summaries.iter().map(|s| s.executed_krd_method),
    );
    let mut runtime_degradations = BTreeMap::new();
    for s in input.all_summaries {
        for (cat, &n) in &s.degradation_counts {
            *runtime_degradations.entry(cat.clone()).or_insert(0) += n;
        }
    }
    let reinsurance_verification = if input.run_config.reinsurance_config.is_some() {
        build_multi_scenario_reinsurance_verification(pol, cs, input.multi_scenario_reinsurance)
            .into()
    } else {
        FamilyEvidence::NotProvided
    };
    let accounting_verification: FamilyEvidence<AccRep> =
        build_multi_scenario_accounting_verification(cs, input.accounting_by_scenario).into();
    let rec_mode = input.run_config.reconciliation_mode.unwrap_or_default();
    let acc_mode = accounting_verification
        .as_report()
        .map(|_| FamMode::batch_only(rec_mode));
    Ok(PostMarchEvidence {
        is_multi_scenario: true,
        outer_scenario_count: input.outer_scenario_count,
        gpu_routing,
        krd_method,
        runtime_degradations,
        family_reconciliation_modes: family_reconciliation_modes(
            input.orchestrator_assurance_timing,
            acc_mode,
        ),
        valuation_verification: input
            .valuation_seed
            .verify_multi_scenario_valuation(cs, input.model_risk_observed),
        numerical_verification: Some(build_multi_scenario_numerical_verification(pol, cs)),
        population_verification: build_multi_scenario_population_verification(pol, cs).into(),
        contract_value_verification: build_multi_scenario_contract_value_verification(pol, cs)
            .into(),
        reinsurance_verification,
        reserve_coverage_verification: build_multi_scenario_reserve_coverage_verification(pol, cs)
            .into(),
        asset_verification: build_multi_scenario_asset_verification(pol, cs).into(),
        accounting_verification,
    })
}

/// Inputs to pre-replay control evaluation and canonical `control_evidence_digest` computation (`#851`).
pub(crate) struct PreReplayControlInput<'a> {
    pub run_config: &'a RunConfig,
    pub total_policies: usize,
    pub policy_coverage: &'a actuarial_math::common::PolicyCoverageSummary,
    pub scenario_coverage: &'a actuarial_math::common::CoverageSummary<u32>,
    pub diagnostic_rollup: &'a actuarial_math::common::DiagnosticRollup,
    pub threshold_breaches: &'a [actuarial_math::common::manifest::ThresholdBreach],
    pub failed_policies: usize,
    pub incomplete_scenario_ids: &'a [u32],
    pub has_reinsurance_provenance: bool,
    pub assumption_dispositions:
        Option<&'a mut actuarial_math::common::AssumptionDispositionReport>,
    pub resolved_valuation_rules:
        &'a BTreeMap<String, BTreeMap<String, actuarial_math::common::ResolvedValuationRule>>,
    pub valuation_seed: &'a crate::valuation_cohorts::ValuationVerificationSeed,
    pub numerical_policy: Option<&'a actuarial_math::common::NumericalPolicy>,
    pub post_march_evidence: &'a PostMarchEvidence,
}

/// Pre-replay control evaluation state plus its canonical SHA-256 digest (`#851`).
pub(crate) struct PreReplayControlEvaluation {
    pub result_quality: actuarial_math::common::ResultQuality,
    pub checks: BTreeMap<String, actuarial_math::common::ControlCheckInput>,
    pub evidence: actuarial_math::common::EvidenceBag,
    pub control_evidence_digest: String,
}

/// Inputs to the shared foundation control catalog evaluator (`#631` CTL, `#632` QLT, `#635` ASM, `#639` VAL, `#642` NUM, `#633` POP, `#634` AV, `#636` REI, `#641` RSV, `#638` AST, `#637` ACC).
#[cfg(test)]
pub(crate) struct PostMarchControlInput<'a> {
    pub run_config: &'a RunConfig,
    pub is_multi_scenario: bool,
    pub total_policies: usize,
    pub policy_coverage: &'a actuarial_math::common::PolicyCoverageSummary,
    pub scenario_coverage: &'a actuarial_math::common::CoverageSummary<u32>,
    pub diagnostic_rollup: &'a actuarial_math::common::DiagnosticRollup,
    pub threshold_breaches: &'a [actuarial_math::common::manifest::ThresholdBreach],
    pub failed_policies: usize,
    pub incomplete_scenario_ids: &'a [u32],
    pub has_reinsurance_provenance: bool,
    pub assumption_dispositions:
        Option<&'a mut actuarial_math::common::AssumptionDispositionReport>,
    pub resolved_valuation_rules:
        &'a BTreeMap<String, BTreeMap<String, actuarial_math::common::ResolvedValuationRule>>,
    pub valuation_seed: &'a crate::valuation_cohorts::ValuationVerificationSeed,
    pub valuation_verification: Option<&'a actuarial_math::common::ValuationVerificationReport>,
    pub numerical_policy: Option<&'a actuarial_math::common::NumericalPolicy>,
    pub numerical_verification: Option<&'a actuarial_math::common::NumericalVerificationReport>,
    pub population_verification: Option<&'a actuarial_math::common::PopulationVerificationReport>,
    pub contract_value_verification:
        Option<&'a actuarial_math::common::ContractValueVerificationReport>,
    pub reinsurance_verification: Option<&'a actuarial_math::common::ReinsuranceVerificationReport>,
    pub reserve_coverage_verification:
        Option<&'a actuarial_math::common::ReserveCoverageVerificationReport>,
    pub asset_verification: Option<&'a actuarial_math::common::AssetVerificationReport>,
    pub accounting_verification: Option<&'a actuarial_math::common::AccountingVerificationReport>,
    pub replay_provenance: Option<&'a actuarial_math::common::ReplayProvenance>,
    pub is_dry_run_no_manifest: bool,
}

/// Evaluate `ControlCatalog::current()` (`v2026.12.19`) and derive orthogonal
/// `(ResultQuality, PublicationStatus, ControlEvaluationReport)` (`#631`, `#632`, `#635`, `#639`, `#642`, `#633`, `#644`, `#634`, `#636`, `#641`, `#638`, `#637`, `#645`, `#647`, `#646`, `#648`, `#640`, `#649`, `#650`).
#[cfg(test)]
pub(crate) fn evaluate_post_march_controls(
    input: PostMarchControlInput<'_>,
) -> (
    actuarial_math::common::ResultQuality,
    actuarial_math::common::PublicationStatus,
    actuarial_math::common::ControlEvaluationReport,
) {
    let ev = PostMarchEvidence {
        is_multi_scenario: input.is_multi_scenario,
        valuation_verification: input.valuation_verification.cloned(),
        numerical_verification: input.numerical_verification.cloned(),
        population_verification: input.population_verification.cloned().into(),
        contract_value_verification: input.contract_value_verification.cloned().into(),
        reinsurance_verification: input.reinsurance_verification.cloned().into(),
        reserve_coverage_verification: input.reserve_coverage_verification.cloned().into(),
        asset_verification: input.asset_verification.cloned().into(),
        accounting_verification: input.accounting_verification.cloned().into(),
        ..Default::default()
    };
    let pre = prepare_pre_replay_controls(PreReplayControlInput {
        run_config: input.run_config,
        total_policies: input.total_policies,
        policy_coverage: input.policy_coverage,
        scenario_coverage: input.scenario_coverage,
        diagnostic_rollup: input.diagnostic_rollup,
        threshold_breaches: input.threshold_breaches,
        failed_policies: input.failed_policies,
        incomplete_scenario_ids: input.incomplete_scenario_ids,
        has_reinsurance_provenance: input.has_reinsurance_provenance,
        assumption_dispositions: input.assumption_dispositions,
        resolved_valuation_rules: input.resolved_valuation_rules,
        valuation_seed: input.valuation_seed,
        numerical_policy: input.numerical_policy,
        post_march_evidence: &ev,
    });
    finalize_post_march_controls(
        pre,
        input.replay_provenance,
        input.is_dry_run_no_manifest,
        input.run_config.research_exception.as_ref(),
    )
}

/// Evaluate all non-replay controls and compute canonical `control_evidence_digest`
/// over pre-replay control inputs and outcomes (excluding `REP-01`, `REP-02`, `CTL-03`, `#851`).
pub(crate) fn prepare_pre_replay_controls(
    mut input: PreReplayControlInput<'_>,
) -> PreReplayControlEvaluation {
    use actuarial_math::common::{
        ControlCatalog, ControlCheckInput as Inp, ControlOutcome as Out, CoverageSummary,
        EvidenceBag,
    };

    let ev = input.post_march_evidence;
    let is_multi_scenario = ev.is_multi_scenario;
    let policy_ok = input.policy_coverage.run.is_exact_bijection()
        && input
            .policy_coverage
            .by_block
            .values()
            .all(CoverageSummary::is_exact_bijection);
    let scenario_ok = input.scenario_coverage.is_exact_bijection();
    let coverage_complete = policy_ok
        && scenario_ok
        && (!is_multi_scenario || input.incomplete_scenario_ids.is_empty());
    let result_quality = input
        .diagnostic_rollup
        .derive_result_quality(input.threshold_breaches.len(), coverage_complete);

    let mut evidence = EvidenceBag::new();
    for key in [
        "run_config_validated",
        "policy_coverage_ledger",
        "scenario_coverage_ledger",
        "diagnostic_rollup",
        "threshold_evaluation",
        "control_inventory_frozen",
    ] {
        evidence.insert(key);
    }
    if input.has_reinsurance_provenance {
        evidence.insert("reinsurance_provenance");
    }
    if is_multi_scenario {
        evidence.insert("scenario_completeness_gate");
    }

    let eqv02 = if !is_multi_scenario {
        Inp::Exclude {
            reason: "single-scenario deterministic run has no outer scenario fan".into(),
        }
    } else if scenario_ok {
        Inp::Evaluate(Out::Passed)
    } else {
        Inp::Evaluate(Out::Failed {
            reason: format!(
                "scenario coverage defect: missing={:?}, duplicate={:?}, unexpected={:?}",
                input.scenario_coverage.missing_ids,
                input.scenario_coverage.duplicate_ids,
                input.scenario_coverage.unexpected_ids
            ),
        })
    };
    let qlt01 = if policy_ok && scenario_ok {
        Out::Passed
    } else {
        Out::Failed {
            reason: format!(
                "coverage mismatch: policy(missing={}, dup={}, unexpected={}); scenario(missing={:?}, dup={:?}, unexpected={:?})",
                input.policy_coverage.run.missing_ids.len(),
                input.policy_coverage.run.duplicate_ids.len(),
                input.policy_coverage.run.unexpected_ids.len(),
                input.scenario_coverage.missing_ids,
                input.scenario_coverage.duplicate_ids,
                input.scenario_coverage.unexpected_ids,
            ),
        }
    };
    let qlt02 = if !input.diagnostic_rollup.has_errors() && input.threshold_breaches.is_empty() {
        Out::Passed
    } else {
        Out::Failed {
            reason: format!(
                "recorded {} error(s), {} critical diagnostic(s), and {} threshold breach(es) across {} policy-scenario pair(s)",
                input.diagnostic_rollup.error_count,
                input.diagnostic_rollup.critical_count,
                input.threshold_breaches.len(),
                input.failed_policies,
            ),
        }
    };
    let qlt02w = if input.diagnostic_rollup.warning_count == 0 {
        Out::Passed
    } else {
        Out::Warning {
            reason: format!(
                "recorded {} warning-severity diagnostic(s)",
                input.diagnostic_rollup.warning_count
            ),
        }
    };
    let qlt03 = if !is_multi_scenario {
        Inp::Exclude {
            reason: "single-scenario run emits no cross-scenario statistical distribution".into(),
        }
    } else if scenario_ok && input.incomplete_scenario_ids.is_empty() {
        Inp::Evaluate(Out::Passed)
    } else {
        Inp::Evaluate(Out::Failed {
            reason: format!(
                "scenario_index {:?} incomplete; production cross-scenario tail aggregation blocked",
                input.incomplete_scenario_ids
            ),
        })
    };

    let mut checks: BTreeMap<String, Inp> = BTreeMap::from([
        ("CFG-01".into(), Inp::Evaluate(Out::Passed)),
        ("CFG-02".into(), Inp::Evaluate(Out::Passed)),
        ("EQV-02".into(), eqv02),
        ("QLT-01".into(), Inp::Evaluate(qlt01)),
        ("QLT-02".into(), Inp::Evaluate(qlt02)),
        ("QLT-02W".into(), Inp::Evaluate(qlt02w)),
        ("QLT-03".into(), qlt03),
    ]);

    if let Some(ref mut disp) = input.assumption_dispositions {
        crate::assumption_preflight::reconcile_post_march_assumptions(
            disp,
            input.diagnostic_rollup,
        );
        for key in [
            "assumption_disposition_ledger",
            "assumption_table_coverage_audit",
            "assumption_runtime_reconciliation",
            "assumption_preflight_gate",
        ] {
            evidence.insert(key);
        }
        let asm01 = match disp.verify_single_dispositions() {
            Ok(()) => Out::Passed,
            Err(reason) => Out::Failed { reason },
        };
        let gaps = disp.coverage_gaps();
        let asm02 = if gaps.is_empty()
            && disp.reconciled_post_march
            && disp.runtime_substitutions.is_empty()
        {
            Out::Passed
        } else {
            Out::Failed {
                reason: format!(
                    "coverage_gaps={}, runtime_substitutions={:?}",
                    gaps.len(),
                    disp.runtime_substitutions
                ),
            }
        };
        let unsup = disp.unsupported_records();
        let asm03 = if unsup.is_empty() {
            Out::Passed
        } else {
            Out::Failed {
                reason: format!(
                    "{} unsupported assumption(s) active under research_exception",
                    unsup.len()
                ),
            }
        };
        checks.insert("ASM-01".into(), Inp::Evaluate(asm01));
        checks.insert("ASM-02".into(), Inp::Evaluate(asm02));
        checks.insert("ASM-03".into(), Inp::Evaluate(asm03));
    }

    evidence.insert("valuation_rule_resolution_ledger");
    let val01 = if input.total_policies == 0 {
        Inp::Exclude {
            reason: "run loaded zero contracts".into(),
        }
    } else if !input.resolved_valuation_rules.is_empty()
        && input
            .resolved_valuation_rules
            .values()
            .flat_map(|m| m.values())
            .all(|r| {
                !r.rule_id.is_empty()
                    && !r.method.is_empty()
                    && !r.edition.is_empty()
                    && !r.assumption_set.is_empty()
                    && r.policy_count > 0
            })
    {
        Inp::Evaluate(Out::Passed)
    } else {
        Inp::Evaluate(Out::Failed {
            reason: "VAL-01: resolved_valuation_rules ledger is empty or incomplete".into(),
        })
    };
    checks.insert("VAL-01".into(), val01);

    if !input.valuation_seed.has_reserve_valuation || input.total_policies == 0 {
        let excl = Inp::Exclude {
            reason: "run computes no inner-loop or schedule reserves".into(),
        };
        checks.insert("VAL-02".into(), excl.clone());
        checks.insert("VAL-03".into(), excl);
    } else if let Some(vv) = ev.valuation_verification.as_ref() {
        evidence.insert("valuation_methodology_and_constraint_audit");
        evidence.insert("valuation_equivalence_and_tail_audit");
        let val02_errs: Vec<&str> = vv
            .violations
            .iter()
            .map(String::as_str)
            .filter(|s| !s.starts_with("VAL-03"))
            .collect();
        let val03_errs: Vec<&str> = vv
            .violations
            .iter()
            .map(String::as_str)
            .filter(|s| s.starts_with("VAL-03"))
            .collect();
        let val02 = if val02_errs.is_empty() {
            Out::Passed
        } else {
            Out::Failed {
                reason: val02_errs.join("; "),
            }
        };
        let has_val03_audit = !vv.cross_form_checks.is_empty()
            || !vv.tail_audits.is_empty()
            || !vv.inapplicable_comparisons.is_empty();
        let val03 = if !val03_errs.is_empty() {
            Out::Failed {
                reason: val03_errs.join("; "),
            }
        } else if !has_val03_audit {
            Out::Failed {
                reason: "VAL-03: reserve run produced neither cross-form/tail audits nor inapplicable disclosures".into(),
            }
        } else {
            Out::Passed
        };
        checks.insert("VAL-02".into(), Inp::Evaluate(val02));
        checks.insert("VAL-03".into(), Inp::Evaluate(val03));
    }

    if let Some(np) = input.numerical_policy {
        evidence.insert("numerical_policy_frozen");
        let num01 = match np.verify_hash() {
            Err(err) => Out::Failed {
                reason: format!("NUM-01: {err}"),
            },
            Ok(()) if np.relaxed_metrics.is_empty() => Out::Passed,
            Ok(()) => Out::Failed {
                reason: format!(
                    "NUM-01: relaxed numerical policy metrics {:?} active under research_exception",
                    np.relaxed_metrics
                ),
            },
        };
        checks.insert("NUM-01".into(), Inp::Evaluate(num01));
    }
    if let Some(nv) = ev.numerical_verification.as_ref() {
        use actuarial_math::common::StatisticalEquivalenceOutcome;
        evidence.insert("numerical_comparison_evidence");
        evidence.insert("numerical_bias_audit");

        let mut num02_errs: Vec<String> = nv
            .violations
            .iter()
            .filter(|v| !v.starts_with("NUM-03"))
            .cloned()
            .collect();
        if nv.nonfinite_values_detected > 0 && num02_errs.is_empty() {
            num02_errs.push(format!(
                "NUM-02: detected {} non-finite value(s)",
                nv.nonfinite_values_detected
            ));
        }
        for sr in &nv.series_reports {
            if !sr.missing_ids.is_empty()
                || !sr.unexpected_ids.is_empty()
                || !sr.nonfinite_ids.is_empty()
                || sr.individual_failures > 0
            {
                num02_errs.push(format!(
                    "NUM-02: series '{}' failed (missing={}, unexpected={}, nonfinite={}, point_failures={})",
                    sr.metric_id,
                    sr.missing_ids.len(),
                    sr.unexpected_ids.len(),
                    sr.nonfinite_ids.len(),
                    sr.individual_failures
                ));
            }
        }
        for dr in &nv.draw_reports {
            if !matches!(dr.outcome, StatisticalEquivalenceOutcome::Equivalent) {
                num02_errs.push(format!(
                    "NUM-02: independent draw comparison '{}' did not establish equivalence ({:?})",
                    dr.metric_id, dr.outcome
                ));
            }
        }
        let num02 = if num02_errs.is_empty() {
            Out::Passed
        } else {
            Out::Failed {
                reason: num02_errs.join("; "),
            }
        };

        let mut num03_errs: Vec<String> = nv
            .violations
            .iter()
            .filter(|v| v.starts_with("NUM-03"))
            .cloned()
            .collect();
        for sr in &nv.series_reports {
            if sr.portfolio_summary.materiality_breached {
                num03_errs.extend(sr.portfolio_summary.breach_reasons.iter().cloned());
            }
            for cs in sr.cohort_summaries.values() {
                if cs.materiality_breached {
                    num03_errs.extend(cs.breach_reasons.iter().cloned());
                }
            }
        }
        let num03 = if num03_errs.is_empty() {
            Out::Passed
        } else {
            Out::Failed {
                reason: num03_errs.join("; "),
            }
        };

        checks.insert("NUM-02".into(), Inp::Evaluate(num02));
        checks.insert("NUM-03".into(), Inp::Evaluate(num03));
    }
    if let Some(pv) = ev.population_verification.as_report() {
        evidence.insert(actuarial_math::common::POPULATION_EVIDENCE_KEY);
        let reason_for = |cid: &str| -> String {
            let matching: Vec<&str> = pv
                .exceptions
                .iter()
                .filter(|e| e.control_id == cid)
                .take(3)
                .map(|e| e.detail.as_str())
                .collect();
            if !matching.is_empty() {
                return format!("{cid}: {}", matching.join("; "));
            }
            if cid == "POP-03" && pv.cohort_bias.materiality_breached {
                return format!(
                    "POP-03: cohort materiality breached ({})",
                    pv.cohort_bias.breach_reasons.join("; ")
                );
            }
            format!(
                "{cid}: total_exceptions={}, unauthorized_residual_abs_sum={:.6e}",
                pv.total_exception_count, pv.portfolio.unauthorized_residual_abs_sum
            )
        };
        for (cid, passed) in [
            ("POP-01", pv.pop01_passed),
            ("POP-02", pv.pop02_passed),
            ("POP-03", pv.pop03_passed),
        ] {
            let out = if passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: reason_for(cid),
                }
            };
            checks.insert(cid.into(), Inp::Evaluate(out));
        }
    }
    if let Some(cv) = ev.contract_value_verification.as_report() {
        evidence.insert(actuarial_math::common::CONTRACT_VALUE_EVIDENCE_KEY);
        let reason_for = |cid: &str| -> String {
            let matching: Vec<&str> = cv
                .exceptions
                .iter()
                .filter(|e| e.kind.control_id() == cid)
                .take(3)
                .map(|e| e.reason.as_str())
                .collect();
            if !matching.is_empty() {
                return format!("{cid}: {}", matching.join("; "));
            }
            if cid == "AV-03" && cv.cohort_bias.materiality_breached {
                return format!(
                    "AV-03: cohort materiality breached ({})",
                    cv.cohort_bias.breach_reasons.join("; ")
                );
            }
            format!("{cid}: total_exceptions={}", cv.total_exception_count)
        };
        for (cid, passed) in [
            ("AV-01", cv.av01_passed),
            ("AV-02", cv.av02_passed),
            ("AV-03", cv.av03_passed),
        ] {
            let out = if passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: reason_for(cid),
                }
            };
            checks.insert(cid.into(), Inp::Evaluate(out));
        }
    }
    if input.run_config.reinsurance_config.is_none() {
        for cid in ["REI-01", "REI-02", "REI-03"] {
            checks.insert(
                cid.into(),
                Inp::Exclude {
                    reason: "reinsurance_config not enabled for this run".into(),
                },
            );
        }
    } else if let Some(rv) = ev.reinsurance_verification.as_report() {
        evidence.insert(actuarial_math::common::REINSURANCE_RECONCILIATION_EVIDENCE_KEY);
        let reason_for = |cid: &str| -> String {
            let matching: Vec<&str> = rv
                .exceptions
                .iter()
                .filter(|e| e.kind.control_id() == cid)
                .take(3)
                .map(|e| e.reason.as_str())
                .collect();
            if !matching.is_empty() {
                return format!("{cid}: {}", matching.join("; "));
            }
            if cid == "REI-01" && rv.cohort_bias.materiality_breached {
                return format!(
                    "REI-01: cohort materiality breached ({})",
                    rv.cohort_bias.breach_reasons.join("; ")
                );
            }
            format!("{cid}: total_exceptions={}", rv.total_exception_count)
        };
        for (cid, passed) in [
            ("REI-01", rv.rei01_passed),
            ("REI-02", rv.rei02_passed),
            ("REI-03", rv.rei03_passed),
        ] {
            let out = if passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: reason_for(cid),
                }
            };
            checks.insert(cid.into(), Inp::Evaluate(out));
        }
    }
    if let Some(rsv) = ev.reserve_coverage_verification.as_report() {
        evidence.insert(actuarial_math::common::RESERVE_COVERAGE_EVIDENCE_KEY);
        let reason_for = |cid: &str| -> String {
            let matching: Vec<&str> = rsv
                .exceptions
                .iter()
                .filter(|e| e.kind.control_id() == cid)
                .take(3)
                .map(|e| e.reason.as_str())
                .collect();
            if !matching.is_empty() {
                return format!("{cid}: {}", matching.join("; "));
            }
            if cid == "RSV-03" && rsv.cohort_bias.materiality_breached {
                return format!(
                    "RSV-03: cohort materiality breached ({})",
                    rsv.cohort_bias.breach_reasons.join("; ")
                );
            }
            format!("{cid}: total_exceptions={}", rsv.total_exception_count)
        };
        for (cid, passed) in [
            ("RSV-01", rsv.rsv01_passed),
            ("RSV-02", rsv.rsv02_passed),
            ("RSV-03", rsv.rsv03_passed),
        ] {
            let out = if passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: reason_for(cid),
                }
            };
            checks.insert(cid.into(), Inp::Evaluate(out));
        }
    }
    if let Some(av) = ev.asset_verification.as_report() {
        evidence.insert(actuarial_math::common::ASSET_RECONCILIATION_EVIDENCE_KEY);
        let reason_for = |cid: &str| -> String {
            let matching: Vec<&str> = av
                .exceptions
                .iter()
                .filter(|e| e.kind.control_id() == cid)
                .take(3)
                .map(|e| e.reason.as_str())
                .collect();
            if !matching.is_empty() {
                return format!("{cid}: {}", matching.join("; "));
            }
            if cid == "AST-03" && av.cohort_bias.materiality_breached {
                return format!(
                    "AST-03: cohort materiality breached ({})",
                    av.cohort_bias.breach_reasons.join("; ")
                );
            }
            format!("{cid}: total_exceptions={}", av.total_exception_count)
        };
        for (cid, passed) in [
            ("AST-01", av.ast01_passed),
            ("AST-02", av.ast02_passed),
            ("AST-03", av.ast03_passed),
        ] {
            let out = if passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: reason_for(cid),
                }
            };
            checks.insert(cid.into(), Inp::Evaluate(out));
        }
    }
    if let Some(acc) = ev.accounting_verification.as_report() {
        evidence.insert(actuarial_math::common::ACCOUNTING_RECONCILIATION_EVIDENCE_KEY);
        let reason_for = |cid: &str| -> String {
            let matching: Vec<&str> = acc
                .exceptions
                .iter()
                .filter(|e| e.control_id == cid)
                .take(3)
                .map(|e| e.detail.as_str())
                .collect();
            if !matching.is_empty() {
                return format!("{cid}: {}", matching.join("; "));
            }
            if cid == "ACC-02"
                && let Some(cb) = acc.cohort_bias.as_ref()
                && cb.materiality_breached
            {
                return format!(
                    "ACC-02: cohort materiality breached ({})",
                    cb.breach_reasons.join("; ")
                );
            }
            format!("{cid}: total_exceptions={}", acc.total_exception_count)
        };
        for (cid, passed) in [
            ("ACC-01", acc.acc01_passed),
            ("ACC-02", acc.acc02_passed),
            ("ACC-03", acc.acc03_passed),
        ] {
            let out = if passed {
                Out::Passed
            } else {
                Out::Failed {
                    reason: reason_for(cid),
                }
            };
            checks.insert(cid.into(), Inp::Evaluate(out));
        }
    }
    for (family, err) in ev.evidence_errors() {
        let cids: &[&str] = match family {
            "population" => &["POP-01", "POP-02", "POP-03"],
            "contract_value" => &["AV-01", "AV-02", "AV-03"],
            "reinsurance" if input.run_config.reinsurance_config.is_some() => {
                &["REI-01", "REI-02", "REI-03"]
            }
            "reserve_coverage" => &["RSV-01", "RSV-02", "RSV-03"],
            "asset" => &["AST-01", "AST-02", "AST-03"],
            "accounting" => &["ACC-01", "ACC-02", "ACC-03"],
            _ => continue,
        };
        for cid in cids {
            checks.insert(
                (*cid).into(),
                Inp::Evaluate(Out::NotEvaluated {
                    reason: err.to_string(),
                }),
            );
        }
    }
    for cid in ["REF-01", "REF-02", "REF-03"] {
        checks.insert(
            cid.into(),
            Inp::Exclude {
                reason: "reference_portfolio_suite runs via verify-reference / CI release gate"
                    .to_string(),
            },
        );
    }
    for cid in ["EQV-01", "EQV-03"] {
        checks.insert(
            cid.into(),
            Inp::Exclude {
                reason: "execution_equivalence_suite runs via verify-equivalence / CI release gate"
                    .to_string(),
            },
        );
    }
    for cid in ["PROP-01", "PROP-02", "PROP-03"] {
        checks.insert(
            cid.into(),
            Inp::Exclude {
                reason: "property_invariants_suite runs via verify-property / CI release gate"
                    .to_string(),
            },
        );
    }
    for cid in ["META-01", "META-02", "META-03"] {
        checks.insert(
            cid.into(),
            Inp::Exclude {
                reason:
                    "metamorphic_validation_suite runs via verify-metamorphic / CI release gate"
                        .to_string(),
            },
        );
    }
    checks.insert(
        "REP-03".into(),
        Inp::Exclude {
            reason:
                "replay_verification_command_only (runs via verify-run / replay-run / replay-trace)"
                    .to_string(),
        },
    );
    for cid in ["CMP-01", "CMP-02", "CMP-03"] {
        checks.insert(
            cid.into(),
            Inp::Exclude {
                reason: "comparison_command_only".to_string(),
            },
        );
    }
    for cid in ["MOV-01", "MOV-02", "MOV-03"] {
        checks.insert(
            cid.into(),
            Inp::Exclude {
                reason: "movement_bridge_command_only".to_string(),
            },
        );
    }
    for cid in ["AUD-01", "AUD-02", "AUD-03"] {
        checks.insert(
            cid.into(),
            Inp::Exclude {
                reason: "assurance_export_command_only".to_string(),
            },
        );
    }
    for cid in ["OPS-01", "OPS-02", "OPS-03"] {
        checks.insert(
            cid.into(),
            Inp::Exclude {
                reason: "operations_command_only".to_string(),
            },
        );
    }
    let catalog = ControlCatalog::current();
    let pre_evals: Vec<_> = catalog
        .evaluate(&checks, &evidence)
        .evaluations
        .into_iter()
        .filter(|ev| !matches!(ev.control_id.as_str(), "REP-01" | "REP-02" | "CTL-03"))
        .collect();

    #[derive(serde::Serialize)]
    struct PreReplayControlEvidencePayload<'a> {
        schema_version: &'static str,
        control_catalog_version: &'a str,
        control_catalog_hash: &'a str,
        result_quality: actuarial_math::common::ResultQuality,
        is_multi_scenario: bool,
        total_policies: usize,
        failed_policies: usize,
        incomplete_scenario_ids: &'a [u32],
        policy_coverage: &'a actuarial_math::common::PolicyCoverageSummary,
        scenario_coverage: &'a actuarial_math::common::CoverageSummary<u32>,
        diagnostic_rollup: &'a actuarial_math::common::DiagnosticRollup,
        threshold_breaches: &'a [actuarial_math::common::manifest::ThresholdBreach],
        has_reinsurance_provenance: bool,
        assumption_dispositions: Option<&'a actuarial_math::common::AssumptionDispositionReport>,
        resolved_valuation_rules:
            &'a BTreeMap<String, BTreeMap<String, actuarial_math::common::ResolvedValuationRule>>,
        valuation_verification: Option<&'a actuarial_math::common::ValuationVerificationReport>,
        numerical_verification: Option<&'a actuarial_math::common::NumericalVerificationReport>,
        population_verification: Option<&'a actuarial_math::common::PopulationVerificationReport>,
        contract_value_verification:
            Option<&'a actuarial_math::common::ContractValueVerificationReport>,
        reinsurance_verification: Option<&'a actuarial_math::common::ReinsuranceVerificationReport>,
        reserve_coverage_verification:
            Option<&'a actuarial_math::common::ReserveCoverageVerificationReport>,
        asset_verification: Option<&'a actuarial_math::common::AssetVerificationReport>,
        accounting_verification: Option<&'a actuarial_math::common::AccountingVerificationReport>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        evidence_errors: BTreeMap<&'static str, &'a PostMarchEvidenceError>,
        evidence: &'a EvidenceBag,
        pre_replay_evaluations: &'a [actuarial_math::common::ControlEvaluationRecord],
    }

    let payload = PreReplayControlEvidencePayload {
        schema_version: "pre_replay_control_evidence_v1",
        control_catalog_version: &catalog.catalog_version,
        control_catalog_hash: &catalog.catalog_hash,
        result_quality,
        is_multi_scenario,
        total_policies: input.total_policies,
        failed_policies: input.failed_policies,
        incomplete_scenario_ids: input.incomplete_scenario_ids,
        policy_coverage: input.policy_coverage,
        scenario_coverage: input.scenario_coverage,
        diagnostic_rollup: input.diagnostic_rollup,
        threshold_breaches: input.threshold_breaches,
        has_reinsurance_provenance: input.has_reinsurance_provenance,
        assumption_dispositions: input.assumption_dispositions.as_deref(),
        resolved_valuation_rules: input.resolved_valuation_rules,
        valuation_verification: ev.valuation_verification.as_ref(),
        numerical_verification: ev.numerical_verification.as_ref(),
        population_verification: ev.population_verification.as_report(),
        contract_value_verification: ev.contract_value_verification.as_report(),
        reinsurance_verification: ev.reinsurance_verification.as_report(),
        reserve_coverage_verification: ev.reserve_coverage_verification.as_report(),
        asset_verification: ev.asset_verification.as_report(),
        accounting_verification: ev.accounting_verification.as_report(),
        evidence_errors: ev.evidence_errors(),
        evidence: &evidence,
        pre_replay_evaluations: &pre_evals,
    };
    let control_evidence_digest = match serde_json::to_vec(&payload) {
        Ok(bytes) => actuarial_math::common::sha256_hex(&bytes),
        Err(e) => {
            tracing::warn!(error = %e, "failed to serialize pre-replay control evidence for digest");
            actuarial_math::common::CONTROL_EVIDENCE_DIGEST_UNAVAILABLE.to_string()
        }
    };
    PreReplayControlEvaluation {
        result_quality,
        checks,
        evidence,
        control_evidence_digest,
    }
}

/// Finalize `REP-01`, `REP-02`, and `CTL-03` after replay bundle capture (`#851`).
pub(crate) fn finalize_post_march_controls(
    pre: PreReplayControlEvaluation,
    replay_provenance: Option<&actuarial_math::common::ReplayProvenance>,
    is_dry_run_no_manifest: bool,
    research_exception: Option<&actuarial_math::common::ResearchExceptionConfig>,
) -> (
    actuarial_math::common::ResultQuality,
    actuarial_math::common::PublicationStatus,
    actuarial_math::common::ControlEvaluationReport,
) {
    use actuarial_math::common::{
        ControlCatalog, ControlCheckInput as Inp, ControlOutcome as Out, derive_publication_status,
    };

    let PreReplayControlEvaluation {
        result_quality,
        mut checks,
        mut evidence,
        ..
    } = pre;
    if is_dry_run_no_manifest {
        for cid in ["REP-01", "REP-02"] {
            checks.insert(
                cid.into(),
                Inp::Exclude {
                    reason: "dry_run_skips_manifest_and_bundle_persistence".to_string(),
                },
            );
        }
    } else if let Some(prov) = replay_provenance {
        evidence.insert(actuarial_math::common::REPLAY_BUNDLE_EVIDENCE_KEY);
        checks.insert(
            "REP-01".into(),
            Inp::Evaluate(
                if prov.artifact_count > 0 && !prov.bundle_digest.is_empty() {
                    Out::Passed
                } else {
                    Out::Failed {
                        reason: "REP-01: replay bundle missing pinned artifacts or bundle_digest"
                            .into(),
                    }
                },
            ),
        );
        checks.insert(
            "REP-02".into(),
            Inp::Evaluate(if !prov.output_summary.aggregate_checksum.is_empty() {
                Out::Passed
            } else {
                Out::Failed {
                    reason: "REP-02: replay bundle missing canonical output checksum".into(),
                }
            }),
        );
    } else {
        for cid in ["REP-01", "REP-02"] {
            checks.insert(
                cid.into(),
                Inp::Evaluate(Out::Failed {
                    reason: format!("{cid}: replay bundle not captured before control evaluation"),
                }),
            );
        }
    }

    let failed_req: Vec<&str> = checks
        .iter()
        .filter_map(|(id, inp)| match inp {
            Inp::Evaluate(Out::Failed { .. }) if id != "QLT-02W" => Some(id.as_str()),
            _ => None,
        })
        .collect();
    let ctl03 = if failed_req.is_empty() {
        Out::Passed
    } else if let Some(exc) = research_exception {
        let uncov: Vec<&str> = failed_req
            .into_iter()
            .filter(|id| !exc.covers_control(id))
            .collect();
        if exc.validate().is_ok() && uncov.is_empty() {
            Out::Passed
        } else {
            Out::Failed {
                reason: format!(
                    "required control(s) {uncov:?} failed outside research_exception.scope '{}'",
                    exc.scope
                ),
            }
        }
    } else {
        Out::Failed {
            reason: format!(
                "required control(s) {failed_req:?} failed without an authorized research_exception"
            ),
        }
    };
    checks.insert("CTL-03".into(), Inp::Evaluate(ctl03));

    let report = ControlCatalog::current().evaluate(&checks, &evidence);
    let pub_status = derive_publication_status(result_quality, &report, research_exception);
    (result_quality, pub_status, report)
}

/// Raw phase durations assembled by CLI executors (`projection.rs`,
/// `scenarios.rs`, `dirsa.rs`) and converted into [`TimingBreakdown`] through
/// [`timing_breakdown`].
pub(crate) struct PhaseTimings {
    pub data_loading: std::time::Duration,
    pub setup: std::time::Duration,
    /// ALM march wall time (`Σ AlmRunResult::elapsed`).
    pub march: std::time::Duration,
    /// Summed inner-loop reserve firing duration (`Σ AlmRunResult::reserve_elapsed`).
    pub reserve_firing: std::time::Duration,
    /// Summed `run_block_month` duration (`Σ AlmRunResult::block_month_elapsed`).
    pub block_month: std::time::Duration,
    pub reconcile: std::time::Duration,
    pub output: std::time::Duration,
    pub ledger_write: std::time::Duration,
    pub teardown: std::time::Duration,
}

/// Raw assurance component timings assembled by CLI executors (`projection.rs`,
/// `scenarios.rs`, `dirsa.rs`) and serialized through [`assurance_timing_breakdown`].
pub(crate) struct AssuranceTimingInputs {
    pub orchestrator: insurance_core::alm::AssuranceComponentTimings,
    pub accounting_timing: insurance_core::alm::ComponentTiming,
    pub accounting_evaluated: Vec<insurance_core::alm::RetainedEvidence>,
    pub accounting_retained: Vec<insurance_core::alm::RetainedEvidence>,
    pub accounting_mode: Option<actuarial_math::common::FamilyReconciliationMode>,
    pub post_march: insurance_core::alm::ComponentTiming,
    pub teardown_pre_output: insurance_core::alm::ComponentTiming,
    pub teardown_post_output: insurance_core::alm::ComponentTiming,
}

fn map_evidence(
    items: &[insurance_core::alm::RetainedEvidence],
) -> Vec<rips::engine::RetainedEvidenceCount> {
    items
        .iter()
        .map(|r| rips::engine::RetainedEvidenceCount {
            unit: r.unit.to_string(),
            count: r.count,
        })
        .collect()
}

fn wire_family(
    f: &insurance_core::alm::FamilyAssuranceTiming,
) -> rips::engine::FamilyAssuranceTimingBreakdown {
    rips::engine::FamilyAssuranceTimingBreakdown {
        drain_wall_ms: f.drain.wall_ms(),
        drain_cpu_ms: f.drain.cpu_ms(),
        reconcile_wall_ms: f.reconcile.wall_ms(),
        reconcile_cpu_ms: f.reconcile.cpu_ms(),
        evaluated: map_evidence(&f.evaluated),
        retained: map_evidence(&f.retained),
        mode: f.mode,
    }
}

/// Collect executed families' effective reconciliation modes (`mode.is_some()`),
/// omitting unexecuted/tainted families identically across `RunManifest` and
/// `RunCompleted` (`#781`).
pub(crate) fn family_reconciliation_modes(
    orch: &insurance_core::alm::AssuranceComponentTimings,
    accounting_mode: Option<actuarial_math::common::FamilyReconciliationMode>,
) -> BTreeMap<String, actuarial_math::common::FamilyReconciliationMode> {
    let mut out = BTreeMap::new();
    for (name, mode) in [
        ("accounting", accounting_mode),
        ("asset", orch.asset.mode),
        ("contract_value", orch.contract_value.mode),
        ("population", orch.population.mode),
        ("reinsurance", orch.reinsurance.mode),
        ("reserve_coverage", orch.reserve_coverage.mode),
    ] {
        if let Some(m) = mode {
            out.insert(name.to_string(), m);
        }
    }
    out
}

/// Single shared construction site for `RunCompleted.assurance_timing` across
/// `run`, `run-scenarios`, and delegated `run-dirsa` (`#763`).
pub(crate) fn assurance_timing_breakdown(
    inputs: &AssuranceTimingInputs,
) -> rips::engine::AssuranceTimingBreakdown {
    let o = &inputs.orchestrator;
    let mut families = BTreeMap::new();
    families.insert(
        "accounting".to_string(),
        wire_family(&insurance_core::alm::FamilyAssuranceTiming {
            drain: insurance_core::alm::ComponentTiming::skipped(),
            reconcile: inputs.accounting_timing,
            evaluated: inputs.accounting_evaluated.clone(),
            retained: inputs.accounting_retained.clone(),
            mode: inputs.accounting_mode,
        }),
    );
    families.insert("asset".to_string(), wire_family(&o.asset));
    families.insert("contract_value".to_string(), wire_family(&o.contract_value));
    families.insert("population".to_string(), wire_family(&o.population));
    families.insert("reinsurance".to_string(), wire_family(&o.reinsurance));
    families.insert(
        "reserve_coverage".to_string(),
        wire_family(&o.reserve_coverage),
    );
    rips::engine::AssuranceTimingBreakdown {
        cpu_clock: "thread_cpu_time".to_string(),
        capture_worker_elapsed_ms: o.capture_worker_elapsed.as_millis() as u64,
        capture_cpu_method: "external_profile".to_string(),
        families,
        post_march_wall_ms: inputs.post_march.wall_ms(),
        post_march_cpu_ms: inputs.post_march.cpu_ms(),
        teardown_pre_output_wall_ms: inputs.teardown_pre_output.wall_ms(),
        teardown_pre_output_cpu_ms: inputs.teardown_pre_output.cpu_ms(),
        teardown_post_output_wall_ms: inputs.teardown_post_output.wall_ms(),
        teardown_post_output_cpu_ms: inputs.teardown_post_output.cpu_ms(),
    }
}

/// Convert [`PhaseTimings`] into the wire [`TimingBreakdown`] payload.
///
/// This is the single construction site for `RunCompleted.timing` across all
/// CLI projection entry points (`run`, `run-scenarios`, `run-dirsa`).
pub(crate) fn timing_breakdown(t: &PhaseTimings) -> TimingBreakdown {
    let reserve_share = TimingBreakdown::reserve_share(t.march, t.reserve_firing, t.block_month);
    TimingBreakdown {
        data_loading_ms: t.data_loading.as_millis() as u64,
        setup_ms: t.setup.as_millis() as u64,
        projection_ms: t.march.as_millis() as u64,
        reserve_ms: reserve_share.as_millis() as u64,
        reconcile_ms: t.reconcile.as_millis() as u64,
        output_ms: t.output.as_millis() as u64,
        ledger_write_ms: t.ledger_write.as_millis() as u64,
        teardown_ms: t.teardown.as_millis() as u64,
    }
}

/// Fully prepared ALM run handed to single-scenario (`projection.rs`) or
/// multi-scenario (`scenarios.rs` / `dirsa.rs`) executors inside
/// [`with_prepared_alm_run`].
pub(crate) struct PreparedRun<'a> {
    pub contracts: Vec<Contract>,
    pub audit_set: HashSet<String>,
    pub product_codes_by_product: HashMap<String, String>,
    pub blocks: Vec<insurance_core::alm::BlockState>,
    pub asset_models: HashMap<String, Box<dyn AssetModel>>,
    pub strategies: HashMap<String, Box<dyn CreditedRateStrategy>>,
    pub assumptions_by_product: HashMap<String, flexible_engine::FlexibleAssumptions<'a>>,
    pub inner_loop_configs: Option<HashMap<String, flexible_engine::InnerLoopConfig<'a>>>,
    pub inner_stochastic: Option<&'a flexible_engine::StochasticInnerConfig>,
    pub orchestrator: AlmOrchestrator,
    pub use_bonds: bool,
    pub fallback_seed: f64,
    pub data_loading_elapsed: std::time::Duration,
    pub projection_start: Instant,
    pub admin_mismatches: Vec<String>,
    pub naer_divergences: Vec<NaerDivergence>,
    pub phny: Vec<insurance_core::alm::reinvestment::PhnyFlag>,
    pub chart: Arc<insurance_core::ChartOfAccounts>,
    pub policy_coverage: actuarial_math::common::PolicyCoverageSummary,
    pub block_policies: HashMap<String, Vec<String>>,
    pub manifest_ctx: PreparedManifestContext<'a>,
    pub product_mapping_config: Option<Arc<actuarial_math::product::ProductMappingConfig>>,
    pub recorded_inputs: crate::replay::RecordedInputDependencies,
    pub narrow_static_blobs: Vec<crate::engine_cache::RecordedStaticBlob>,
    pub static_load_metrics: crate::engine_cache::StaticAssetLoadMetrics,
}

/// Execute all shared ALM preparation stages (data/contracts/products loading,
/// basis & assumption resolution, `run_started` emission, assets/spreads/PHNY,
/// block assembly, endowment pre-solve, initial portfolios, orchestrator,
/// reserve dispatcher, inner-loop configs & overlays, maturity validation, and
/// reinsurance validation) and invoke `execute` with the resulting
/// [`PreparedRun`].
///
/// Using a scoped closure lets `assumptions_by_product` and `inner_loop_configs`
/// borrow directly from the stack-owned tables and registries with zero `unsafe`
/// or cloning.
pub(crate) fn with_prepared_alm_run<F>(
    req: PrepareAlmRunRequest<'_>,
    cache: &mut EngineCache,
    execute: F,
) -> u8
where
    F: FnOnce(PreparedRun<'_>) -> u8,
{
    let run_config = req.run_config;
    let data_dir = req.data_dir;
    let writer = req.writer;

    // ── Stage 0b: Freeze numerical comparison policy before execution (#642) ──
    let mut recorded_inputs = crate::replay::RecordedInputDependencies::default();
    let (numerical_policy, num_policy_bytes) =
        match freeze_numerical_policy_with_bytes(run_config, data_dir) {
            Ok(pair) => pair,
            Err(err) => {
                writer.validation_error(&format!("numerical policy preflight failed: {err}"));
                return 1;
            }
        };
    if let Some((resolved, raw_bytes)) = num_policy_bytes {
        recorded_inputs.record_bytes(
            "numerical_policy_file",
            actuarial_math::common::ArtifactRole::NumericalPolicy,
            &["numerical_policy_file"],
            "numerical_policy_file",
            resolved,
            raw_bytes,
            "content-addressed copy for numerical_policy_file",
        );
    }

    // ── Stage 1: Load data, contracts, products, groups & outer assumptions ──
    let inputs =
        match load_projection_inputs(run_config, data_dir, writer, req.load_audit_set, cache) {
            Ok(i) => i,
            Err(e) => {
                writer.validation_error(&format!("{e:#}"));
                return 1;
            }
        };
    let product_codes_by_product = inputs.product_codes_by_product();
    let LoadedProjectionInputs {
        registry,
        assumption_registry,
        manifest_inputs,
        contracts,
        audit_set,
        catalog,
        bucket_map,
        vul_alloc_map,
        withdrawals,
        groups,
        per_outer,
        schedules,
        reinsurance,
        load_degradations,
        resolved_valuation_rules,
        product_mapping_config,
        product_mapping_bytes,
        recorded_inputs: input_recorded,
        static_replay_catalog,
        static_load_metrics,
    } = inputs;
    recorded_inputs.extend(input_recorded);
    let chart = cache.chart();

    // ── Stage 1b: Inner-loop per-product basis resolution & variant mortalities ──
    let ResolvedInnerBases {
        per_product,
        basis_bundle_refs,
        inner_earned_rates_union,
    } = {
        let resolver = cache
            .resolver_mut()
            .expect("EngineCache populated by Stage 1");
        match resolve_inner_product_bases(
            run_config,
            data_dir,
            writer,
            &catalog.effective_ul_configs,
            &groups,
            &registry,
            &assumption_registry,
            resolver,
            &mut recorded_inputs,
        ) {
            Ok(r) => r,
            Err(code) => return code,
        }
    };

    // Read `projection_assumptions` once so Stage 1c preflight, endowment
    // presolve, and replay capture all consume identical open-time bytes (#849).
    let projection_assumptions: Option<(PathBuf, flexible_engine::ProjectionAssumptionsFile)> =
        match run_config.projection_assumptions.as_ref() {
            None => None,
            Some(pa_path_str) => {
                let pa_path = resolve_relative(data_dir, pa_path_str);
                let raw_bytes = match std::fs::read(&pa_path) {
                    Ok(b) => b,
                    Err(e) => {
                        writer.validation_error(&format!(
                            "Failed to read projection assumptions {:?}: {}",
                            pa_path, e
                        ));
                        return 1;
                    }
                };
                let text = match std::str::from_utf8(&raw_bytes) {
                    Ok(t) => t,
                    Err(e) => {
                        writer.validation_error(&format!(
                            "Projection assumptions {:?} is not valid UTF-8: {}",
                            pa_path, e
                        ));
                        return 1;
                    }
                };
                match flexible_engine::projection_assumptions::parse_projection_assumptions(text) {
                    Ok(parsed) => {
                        recorded_inputs.record_bytes(
                            "projection_assumptions",
                            actuarial_math::common::ArtifactRole::AssumptionBundle,
                            &["projection_assumptions"],
                            "projection-assumptions",
                            pa_path.clone(),
                            raw_bytes,
                            "content-addressed copy for projection_assumptions",
                        );
                        Some((pa_path, parsed))
                    }
                    Err(e) => {
                        writer.validation_error(&format!(
                            "Failed to load projection assumptions {:?}: {}",
                            pa_path, e
                        ));
                        return 1;
                    }
                }
            }
        };

    // ── Stage 1c: Contextual assumption disposition & table-coverage preflight (`#635`) ──
    let assumption_preflight = match crate::assumption_preflight::evaluate_assumption_preflight(
        run_config,
        data_dir,
        req.is_multi_scenario,
        &catalog,
        &groups,
        &per_outer,
        &per_product,
        &assumption_registry,
        &registry,
        manifest_inputs.as_deref().ok(),
        projection_assumptions.as_ref().map(|(_, pa)| pa),
        writer,
    ) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let product_configs = &catalog.effective_ul_configs;

    emit_run_started(writer, &req.run_id, req.job_id, contracts.len(), &groups);
    let data_loading_elapsed = req.total_start.elapsed();

    // ── Stage 2: Build ALM asset models, spreads, PHNY/NAER & strategies ──
    let projection_start = Instant::now();
    if req.emit_orchestrator_phase {
        writer.phase("projection", "Setting up ALM orchestrator");
    }

    let extra_naer_bases = extract_extra_naer_bases(&inner_earned_rates_union);
    let month0_curve = req.month0_curve.or_else(|| {
        crate::alm_setup::build_economic_scenario(1, true).months[0]
            .yield_curve
            .clone()
    });
    let AlmAssetSetup {
        use_bonds,
        orchestrator_credit_spreads,
        asset_models,
        reinvestment_modes,
        phny,
        phny_flags,
        naer_divergences,
        strategies,
    } = match setup_alm_assets_and_diagnostics(
        run_config,
        data_dir,
        &groups,
        &per_outer,
        &extra_naer_bases,
        month0_curve.as_ref(),
        writer,
        &mut recorded_inputs,
    ) {
        Ok(setup) => setup,
        Err(e) => {
            writer.validation_error(&format!("{e:#}"));
            return 1;
        }
    };

    // ── Stage 3: Composable outer & inner assumption resolution ───
    let (mut assembled_assumptions, inner_assembled) = {
        let resolver = cache
            .resolver_mut()
            .expect("EngineCache populated by Stage 1");
        let outer = match resolve_outer_assembled_assumptions(
            &groups,
            &per_outer,
            resolver,
            &registry,
            run_config.projection_date,
            writer,
        ) {
            Ok(a) => a,
            Err(e) => {
                writer.validation_error(&format!("{e:#}"));
                return 1;
            }
        };
        let inner = if run_config.inner_loop.is_some() {
            match resolve_inner_assembled_assumptions(
                &groups,
                product_configs,
                &run_config.basis_overrides,
                resolver,
                &registry,
                run_config.projection_date,
            ) {
                Ok(a) => a,
                Err(e) => {
                    writer.validation_error(&format!("{e:#}"));
                    return 1;
                }
            }
        } else {
            HashMap::new()
        };
        (outer, inner)
    };

    crate::alm_setup::apply_outer_assumption_overrides(&mut assembled_assumptions, run_config);

    if let Err(msg) = validate_withdrawals_against_groups(&groups, &withdrawals) {
        writer.validation_error(&format!("{msg:#}"));
        return 1;
    }

    let (mut setup, admin_mismatches) = match crate::alm_setup::build_alm_setup_composable(
        &groups,
        &assembled_assumptions,
        &per_outer,
        &registry,
        run_config,
        &bucket_map,
        &vul_alloc_map,
        &withdrawals,
        &schedules.par_wl,
        &schedules.par_wl_spreads,
    ) {
        Ok(pair) => pair,
        Err(msg) => {
            writer.validation_error(&format!("{msg:#}"));
            return 1;
        }
    };
    for m in &admin_mismatches {
        tracing::warn!(target: "fixed_annuity", "{m}");
        writer.phase("loading_data", &format!("admin check: {m}"));
    }

    let mut blocks = setup.blocks;

    let solved_premiums = match apply_projection_assumptions_and_presolve(
        projection_assumptions.as_ref(),
        writer,
        &mut blocks,
        &setup.products,
        &mut setup.assumptions_by_product,
    ) {
        Ok(solved) => solved,
        Err(code) => return code,
    };

    if let Err(msg) = crate::alm_setup::apply_initial_portfolios(
        run_config,
        data_dir,
        use_bonds,
        &mut blocks,
        &schedules,
        writer,
        &mut recorded_inputs,
    ) {
        writer.validation_error(&format!("{msg:#}"));
        return 1;
    }

    let fallback_seed = per_outer
        .values()
        .next()
        .map(|po| po.credited_rate)
        .unwrap_or(0.04);

    let orchestrator = build_base_orchestrator(
        run_config,
        setup.products,
        &schedules,
        orchestrator_credit_spreads,
        &groups,
        &per_outer,
        reinsurance.as_ref(),
    )
    .with_numerical_policy(numerical_policy.clone());
    let (mut orchestrator, gpu_dispatch) =
        match attach_reserve_dispatcher(run_config, writer, orchestrator) {
            Ok(pair) => pair,
            Err(code) => return code,
        };

    let scenario_registry = match build_inner_loop_scenario_registry_for_run(
        run_config,
        data_dir,
        writer,
        product_configs,
        &per_product,
        &inner_earned_rates_union,
        &mut recorded_inputs,
    ) {
        Ok(reg) => reg,
        Err(code) => return code,
    };

    let inner_stochastic = match crate::alm_setup::build_stochastic_inner_config(
        run_config,
        data_dir,
        &mut recorded_inputs,
    ) {
        Ok(s) => s,
        Err(msg) => {
            writer.validation_error(&format!("{msg:#}"));
            return 1;
        }
    };

    let mut inner_loop_configs = match build_inner_loop_configs_for_run(
        run_config,
        &groups,
        &per_product,
        &assembled_assumptions,
        &inner_assembled,
        &registry,
        scenario_registry.as_ref(),
        inner_stochastic.as_ref(),
        writer,
    ) {
        Ok(configs) => configs,
        Err(code) => return code,
    };

    let stochastic_duration = match configure_inner_loop_overlays(
        run_config,
        writer,
        &mut orchestrator,
        inner_loop_configs.as_mut(),
        inner_stochastic.as_ref(),
    ) {
        Ok(sd) => sd,
        Err(code) => return code,
    };

    if let Err(code) = validate_maturity_against_mortality_tables(
        &orchestrator,
        &setup.assumptions_by_product,
        inner_loop_configs.as_ref(),
        writer,
    ) {
        return code;
    }

    if let Err(code) = validate_discrete_initial_inforce(&blocks, run_config.decrement_mode, writer)
    {
        return code;
    }

    let reinsurance_report = match validate_reinsurance_for_run(
        reinsurance.as_ref(),
        run_config,
        &blocks,
        &asset_models,
        &orchestrator,
        writer,
    ) {
        Ok(report) => report,
        Err(code) => return code,
    };

    let (policy_coverage, block_policies) =
        match freeze_and_verify_policy_coverage(&groups, &blocks) {
            Ok(pair) => pair,
            Err(err) => {
                writer.validation_error(&format!("policy coverage verification failed: {err}"));
                return 1;
            }
        };

    let admin_mismatches_count = admin_mismatches.len();
    let naer_divergences_count = naer_divergences.len();
    let phny_count = phny.len();
    let valuation_seed = Arc::new(crate::valuation_cohorts::ValuationVerificationSeed::build(
        run_config,
        &groups,
        &catalog,
        &schedules,
        inner_loop_configs.as_ref(),
        reinsurance.as_ref(),
        reinsurance_report.as_ref(),
    ));

    let narrow_static_blobs = crate::replay::select_narrow_static_blobs(
        &static_replay_catalog,
        run_config,
        &catalog,
        &per_outer,
        &resolved_valuation_rules,
        reinsurance.as_ref(),
        &assumption_registry,
        &registry,
    );

    let manifest_ctx = PreparedManifestContext {
        run_id: req.run_id,
        run_config,
        data_dir,
        total_start: req.total_start,
        chart: Arc::clone(&chart),
        manifest_inputs,
        product_mapping_bytes,
        solved_premiums,
        per_outer,
        basis_bundle_refs,
        reinvestment_modes,
        phny_flags,
        stochastic_duration,
        gpu_dispatch,
        reinsurance,
        reinsurance_report,
        load_degradations,
        setup_degradations: setup.setup_degradations,
        admin_mismatches_count,
        naer_divergences_count,
        phny_count,
        assumption_dispositions: Some(assumption_preflight.report),
        unsupported_warnings: assumption_preflight.unsupported_warnings,
        resolved_valuation_rules,
        valuation_seed,
        numerical_policy,
    };

    execute(PreparedRun {
        contracts,
        audit_set,
        product_codes_by_product,
        blocks,
        asset_models,
        strategies,
        assumptions_by_product: setup.assumptions_by_product,
        inner_loop_configs,
        inner_stochastic: inner_stochastic.as_ref(),
        orchestrator,
        use_bonds,
        fallback_seed,
        data_loading_elapsed,
        projection_start,
        admin_mismatches,
        naer_divergences,
        phny,
        chart,
        policy_coverage,
        block_policies,
        manifest_ctx,
        product_mapping_config,
        recorded_inputs,
        narrow_static_blobs,
        static_load_metrics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_json_config_error_preserves_line_and_column() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bad_config.json");
        std::fs::write(&path, "{\n  \"projection_months\": not_a_number\n}\n").unwrap();

        let err = load_and_validate_run_config(&path).expect_err("invalid JSON must fail");
        let formatted = format!("{err:#}");
        assert!(
            formatted.contains("Invalid config JSON"),
            "missing outer context: {formatted}"
        );
        assert!(
            formatted.contains("line 2") && formatted.contains("column"),
            "D4 regression: formatted error must preserve serde_json line and column: {formatted}"
        );
    }

    #[test]
    fn load_and_validate_run_config_with_raw_matches_single_read_after_replace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cfg.json");
        let orig = r#"{"projection_date":"2026-01-01","projection_months":12}"#;
        let replaced = r#"{"projection_date":"2026-01-01","projection_months":10}"#;
        std::fs::write(&path, orig).unwrap();

        let (cfg, raw) = load_and_validate_run_config_with_raw(&path).expect("load config");

        let tmp = dir.path().join("cfg.json.tmp");
        std::fs::write(&tmp, replaced).unwrap();
        std::fs::rename(&tmp, &path).unwrap();

        let reparsed: RunConfig = serde_json::from_str(&raw).expect("reparse raw");
        assert_eq!(raw, orig);
        assert_eq!(cfg.projection_months, 12);
        assert_eq!(reparsed.projection_months, cfg.projection_months);
    }

    #[test]
    fn resolve_inner_loop_frequency_validates_and_handles_window() {
        let mk = |freq: &str, monthly_until: Option<u32>| InnerLoopRunConfig {
            frequency: freq.to_string(),
            monthly_until,
            bases: Vec::new(),
            inner_loop_scenarios: None,
            stochastic: None,
            gpvad: None,
        };

        assert_eq!(
            resolve_inner_loop_frequency(&mk("annual", None), 120).unwrap(),
            InnerLoopFrequency::Annual
        );
        assert_eq!(
            resolve_inner_loop_frequency(&mk("Annual", None), 120).unwrap(),
            InnerLoopFrequency::Annual
        );
        assert_eq!(
            resolve_inner_loop_frequency(&mk("monthly", None), 120).unwrap(),
            InnerLoopFrequency::Monthly
        );
        assert_eq!(
            resolve_inner_loop_frequency(&mk("Monthly", None), 120).unwrap(),
            InnerLoopFrequency::Monthly
        );
        assert_eq!(
            resolve_inner_loop_frequency(&mk("annual", Some(24)), 120).unwrap(),
            InnerLoopFrequency::WindowThenAnniversary { monthly_until: 24 }
        );
        assert_eq!(
            resolve_inner_loop_frequency(&mk("annual", Some(120)), 120).unwrap(),
            InnerLoopFrequency::Monthly
        );

        // Unknown frequency strings must fail loudly rather than silently defaulting to Annual.
        for bad in ["quarterly", "monhtly", "", "weekly"] {
            let err = resolve_inner_loop_frequency(&mk(bad, None), 120).unwrap_err();
            assert!(
                err.contains("unsupported inner_loop.frequency"),
                "expected unsupported-frequency error for '{bad}', got: {err}"
            );
        }
    }

    #[test]
    fn merge_bucket_and_db_vul_maps_preserves_db_vul_and_rejects_duplicate_policy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fixed_csv = dir.path().join("fixed_buckets.csv");
        std::fs::write(
            &fixed_csv,
            "policy_id,bucket_seq,bucket_kind,value,credited_rate_annual,segment_id,deposit_value,deposit_month,term_months,cap,par_rate,floor,index_id,settled,asset_class\n\
             200,1,FixedHolding,5000.0,0.04,,,,,,,,,,\n",
        )
        .unwrap();

        let mut db_vul: VulAllocMap = HashMap::new();
        let mut alloc = HashMap::new();
        alloc.insert(flexible_engine::AssetClass::Equity, 1.0);
        db_vul.insert(100, (10_000.0, alloc.clone()));

        // Disjoint DB VUL (policy 100) + CSV FixedHolding (policy 200): both preserved!
        let fixed_bytes = std::fs::read(&fixed_csv).unwrap();
        let (buckets, vul) = merge_bucket_and_db_vul_maps(
            Some((fixed_csv.as_path(), fixed_bytes.as_slice())),
            Some(db_vul.clone()),
        )
        .unwrap();
        assert!(buckets.contains_key(&200));
        assert!(vul.contains_key(&100));

        // Overlapping SeparateAccount for policy 100 in both DB and CSV must error loudly.
        let conflict_csv = dir.path().join("conflict_buckets.csv");
        std::fs::write(
            &conflict_csv,
            "policy_id,bucket_seq,bucket_kind,value,credited_rate_annual,segment_id,deposit_value,deposit_month,term_months,cap,par_rate,floor,index_id,settled,asset_class\n\
             100,1,SeparateAccount,12000.0,,,,,,,,,,,Equity\n",
        )
        .unwrap();
        let conflict_bytes = std::fs::read(&conflict_csv).unwrap();
        let err = merge_bucket_and_db_vul_maps(
            Some((conflict_csv.as_path(), conflict_bytes.as_slice())),
            Some(db_vul),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("policy 100"),
            "expected duplicate SeparateAccount error for policy 100, got: {err}"
        );
    }

    #[test]
    fn open_time_recorded_contract_bytes_survive_live_replacement_before_capture() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let out_dir = dir.path().join("out");
        std::fs::create_dir_all(data_dir.join("inforce")).unwrap();
        let contract_csv = data_dir.join("inforce/one_ul.csv");
        let original = b"policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n\
1,ul_standard,45,M,PF,250000,2800,Monthly,2021-11-01\n";
        let replaced = b"policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n\
1,ul_standard,45,M,PF,250000,4800,Monthly,2021-11-01\n";
        std::fs::write(&contract_csv, original).unwrap();

        let raw_bytes = std::fs::read(&contract_csv).unwrap();
        let contracts = load_contracts_from_bytes(&contract_csv, &raw_bytes).unwrap();
        assert_eq!(contracts.len(), 1);
        assert_eq!(contracts[0].annual_premium, 2800.0);

        let mut recorded = crate::replay::RecordedInputDependencies::default();
        recorded.record_bytes(
            "contract_snapshot",
            actuarial_math::common::ArtifactRole::ContractSnapshot,
            &["contract_file"],
            "snapshots",
            contract_csv.clone(),
            raw_bytes,
            "content-addressed copy for contract_snapshot",
        );

        // Simulate atomic replacement immediately after loader closed the file.
        let tmp_replace = data_dir.join("inforce/one_ul.csv.tmp");
        std::fs::write(&tmp_replace, replaced).unwrap();
        std::fs::rename(&tmp_replace, &contract_csv).unwrap();

        let cfg = RunConfig {
            projection_date: chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            contract_source: "csv".into(),
            contract_file: Some("inforce/one_ul.csv".into()),
            ..Default::default()
        };
        let policy = actuarial_math::common::NumericalPolicy::default_policy();
        let out_sum = crate::replay::output_summary_from_scenarios(1, 1, 0, 1, &[], None);
        crate::replay::capture_carrier_replay_bundle(crate::replay::CaptureReplayBundleArgs {
            run_id: "run-toctou-849",
            run_mode: "scenarios",
            raw_run_config_json: &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_source": "csv",
                "contract_file": "inforce/one_ul.csv"
            })
            .to_string(),
            run_config: &cfg,
            data_dir: &data_dir,
            output_dir: &out_dir,
            scenario_dir: None,
            contracts: &contracts,
            db_vul_alloc_map: None,
            recorded_inputs: recorded,
            narrow_static_blobs: Vec::new(),
            numerical_policy: &policy,
            gpu_dispatch: None,
            post_march_evidence: &PostMarchEvidence {
                outer_scenario_count: 1,
                ..Default::default()
            },
            scenario_credit_spread: Some(0.01),
            control_evidence_digest: Some("0".repeat(64)),
            output_summary: out_sum,
            static_load_metrics: None,
        })
        .expect("capture replay bundle");

        let bundle = insurance_core::load_replay_bundle(&out_dir, "run-toctou-849").unwrap();
        let art = bundle
            .artifacts
            .iter()
            .find(|a| a.artifact_id == "contract_snapshot")
            .expect("contract_snapshot pinned");
        let want_sha = actuarial_math::common::sha256_hex(original);
        assert_eq!(
            art.blob_sha256, want_sha,
            "must pin original 2800 bytes, not replaced 4800"
        );
        let blob_bytes =
            std::fs::read(insurance_core::replay_blobs_dir(&out_dir).join(&art.blob_sha256))
                .unwrap();
        assert_eq!(blob_bytes.as_slice(), original);
    }

    #[test]
    fn open_time_static_assets_survive_live_replacement_before_capture() {
        fn copy_dir_all(src: &Path, dst: &Path) {
            std::fs::create_dir_all(dst).unwrap();
            for entry in std::fs::read_dir(src).unwrap() {
                let entry = entry.unwrap();
                let sp = entry.path();
                let dp = dst.join(entry.file_name());
                if sp.is_dir() {
                    copy_dir_all(&sp, &dp);
                } else {
                    std::fs::copy(&sp, &dp).unwrap();
                }
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let data_dir = dir.path().join("data");
        let out_dir = dir.path().join("out");
        for sub in ["products", "assumptions", "valuation-methods", "tables"] {
            copy_dir_all(&root.join("starter/data").join(sub), &data_dir.join(sub));
        }
        let comp_dir = data_dir.join("assumption-components/mortality");
        std::fs::create_dir_all(&comp_dir).unwrap();
        std::fs::write(
            comp_dir.join("starter_mort.toml"),
            "name = \"starter_mort\"\ntable = \"synth_mort\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        let pm_path = dir.path().join("config/product_mappings.toml");
        std::fs::copy(root.join("starter/config/product_mappings.toml"), &pm_path).unwrap();

        std::fs::create_dir_all(data_dir.join("inforce")).unwrap();
        let contract_csv = data_dir.join("inforce/one_ul.csv");
        std::fs::write(
            &contract_csv,
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n\
             1,ul_starter,35,M,NS,250000,2800,Monthly,2021-11-01\n",
        )
        .unwrap();

        let cfg = RunConfig {
            projection_date: chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            contract_source: "csv".into(),
            contract_file: Some("inforce/one_ul.csv".into()),
            products: vec!["ul_starter".into()],
            ..Default::default()
        };

        let mut cache = EngineCache::new_single_shot();
        let writer = ProgressWriter::new();
        let loaded = load_projection_inputs(&cfg, &data_dir, &writer, false, &mut cache)
            .expect("load projection inputs");

        let prod_path = data_dir.join("products/ul_starter.toml");
        let bundle_path = data_dir.join("assumptions/use-cases/starter_ul_best_estimate.toml");
        let comp_path = data_dir.join("assumption-components/mortality/starter_mort.toml");
        let method_path = data_dir.join("valuation-methods/library.toml");
        let table_path = data_dir.join("tables/lapse/lapse_starter.csv");

        let expected: Vec<(&str, PathBuf, Vec<u8>)> = vec![
            (
                "products/ul_starter.toml",
                prod_path.clone(),
                std::fs::read(&prod_path).unwrap(),
            ),
            (
                "assumptions/use-cases/starter_ul_best_estimate.toml",
                bundle_path.clone(),
                std::fs::read(&bundle_path).unwrap(),
            ),
            (
                "assumption-components/mortality/starter_mort.toml",
                comp_path.clone(),
                std::fs::read(&comp_path).unwrap(),
            ),
            (
                "valuation-methods/library.toml",
                method_path.clone(),
                std::fs::read(&method_path).unwrap(),
            ),
            (
                "tables/lapse/lapse_starter.csv",
                table_path.clone(),
                std::fs::read(&table_path).unwrap(),
            ),
            (
                "product_mappings",
                pm_path.clone(),
                std::fs::read(&pm_path).unwrap(),
            ),
        ];

        // Atomically replace every file after load — reproducing Stage 4's
        // product replacement (plus every sibling static directory and mappings).
        let prod_text = String::from_utf8(expected[0].2.clone()).unwrap();
        let prod_mutated = prod_text.replace("amount = 0.05", "amount = 0.01");
        assert_ne!(
            prod_text, prod_mutated,
            "expected ul_starter.toml to contain amount = 0.05"
        );
        for (target, replacement) in [
            (&prod_path, prod_mutated.into_bytes()),
            (&bundle_path, b"not = [valid toml".to_vec()),
            (&comp_path, b"not = [valid toml".to_vec()),
            (&method_path, b"not = [valid toml".to_vec()),
            (&table_path, b"Duration,Rate\n1,0.99\n".to_vec()),
            (&pm_path, b"not = [valid toml".to_vec()),
        ] {
            let tmp = target.with_extension("tmp");
            std::fs::write(&tmp, replacement).unwrap();
            std::fs::rename(&tmp, target).unwrap();
        }

        let policy = actuarial_math::common::NumericalPolicy::default_policy();
        let out_sum = crate::replay::output_summary_from_scenarios(1, 1, 0, 1, &[], None);
        crate::replay::capture_carrier_replay_bundle(crate::replay::CaptureReplayBundleArgs {
            run_id: "run-static-toctou-849",
            run_mode: "scenarios",
            raw_run_config_json: &serde_json::json!({
                "projection_date": "2026-01-01",
                "contract_source": "csv",
                "contract_file": "inforce/one_ul.csv",
                "products": ["ul_starter"]
            })
            .to_string(),
            run_config: &cfg,
            data_dir: &data_dir,
            output_dir: &out_dir,
            scenario_dir: None,
            contracts: &loaded.contracts,
            db_vul_alloc_map: None,
            recorded_inputs: loaded.recorded_inputs,
            narrow_static_blobs: loaded
                .static_replay_catalog
                .all_blobs()
                .into_iter()
                .cloned()
                .collect(),
            numerical_policy: &policy,
            gpu_dispatch: None,
            post_march_evidence: &PostMarchEvidence {
                outer_scenario_count: 1,
                ..Default::default()
            },
            scenario_credit_spread: Some(0.01),
            control_evidence_digest: Some("0".repeat(64)),
            output_summary: out_sum,
            static_load_metrics: None,
        })
        .expect("capture replay bundle after live static mutation");

        let verified =
            insurance_core::verify_replay_bundle_on_disk(&out_dir, "run-static-toctou-849");
        assert_eq!(
            verified.outcome,
            actuarial_math::common::ReplayOutcome::ExactReproduction,
            "captured bundle must verify cleanly: {verified:?}"
        );
        assert!(
            verified.anomalies.is_empty(),
            "unexpected replay anomalies: {:?}",
            verified.anomalies
        );
        let bundle = insurance_core::load_replay_bundle(&out_dir, "run-static-toctou-849").unwrap();
        for (art_id, _path, orig_bytes) in expected {
            let art = bundle
                .artifacts
                .iter()
                .find(|a| a.artifact_id == art_id)
                .unwrap_or_else(|| panic!("missing pinned artifact {art_id}"));
            let want_sha = actuarial_math::common::sha256_hex(&orig_bytes);
            assert_eq!(
                art.blob_sha256, want_sha,
                "artifact {art_id} must pin pre-mutation open-time bytes"
            );
            let got_bytes =
                std::fs::read(insurance_core::replay_blobs_dir(&out_dir).join(&art.blob_sha256))
                    .unwrap();
            assert_eq!(got_bytes, orig_bytes, "blob bytes mismatch for {art_id}");
        }
    }

    #[test]
    fn setup_alm_assets_rejects_unknown_asset_model() {
        let cfg = RunConfig {
            asset_model: "bond_porfolio".to_string(),
            ..Default::default()
        };
        let writer = ProgressWriter::new();
        let mut rec = crate::replay::RecordedInputDependencies::default();
        let err = setup_alm_assets_and_diagnostics(
            &cfg,
            Path::new("data"),
            &[],
            &BTreeMap::new(),
            &[],
            None,
            &writer,
            &mut rec,
        )
        .err()
        .expect("unknown asset_model must fail");
        assert!(err.to_string().contains("unsupported asset_model"));
    }

    #[test]
    fn prepared_manifest_context_assembles_shared_provenance_consistently() {
        use actuarial_math::common::manifest::ManifestInputs;
        use actuarial_math::hedging::{BlockHedgeSummary, DynamicHedgeConfig, HedgeGreekTarget};
        use actuarial_math::interest::KeyRateMethod;
        use insurance_core::ChartOfAccounts;
        use insurance_core::diagnostics::{
            Diagnostic, DiagnosticCategory, DiagnosticContext, Severity,
        };

        let mut run_config = RunConfig {
            run_name: Some("Shared Manifest Golden".to_string()),
            projection_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            ..Default::default()
        };
        run_config.dynamic_hedging = Some(DynamicHedgeConfig {
            enabled: true,
            greek_target: Some(HedgeGreekTarget::Cte70),
            target_delta_ratio: 0.85,
            target_rho_ratio: 0.0,
            error_factor_e: Some(0.15),
            ..Default::default()
        });

        let mut product_hashes = BTreeMap::new();
        product_hashes.insert("VA_01".to_string(), "sha-va-01".to_string());
        let manifest_inputs = Arc::new(ManifestInputs {
            product_hashes,
            assumption_hashes: BTreeMap::new(),
            rate_table_hashes: BTreeMap::new(),
            lineage_fingerprints: BTreeMap::new(),
        });

        let mut load_degradations = BTreeMap::new();
        load_degradations.insert("ContractLoadFallback".to_string(), 2);
        let mut setup_degradations = BTreeMap::new();
        setup_degradations.insert("SetupFallback".to_string(), 1);

        let mut ctx = PreparedManifestContext {
            run_id: "run-shared-001".to_string(),
            run_config: &run_config,
            data_dir: Path::new("data"),
            total_start: Instant::now(),
            chart: Arc::new(ChartOfAccounts::from_standard_accounts()),
            manifest_inputs: Ok(manifest_inputs),
            product_mapping_bytes: None,
            solved_premiums: Vec::new(),
            per_outer: BTreeMap::new(),
            basis_bundle_refs: BTreeMap::new(),
            reinvestment_modes: BTreeMap::from([(
                "VA_01".to_string(),
                "duration_target(7.0y)".to_string(),
            )]),
            phny_flags: BTreeMap::new(),
            stochastic_duration: None,
            gpu_dispatch: None,
            reinsurance: None,
            reinsurance_report: None,
            load_degradations,
            setup_degradations,
            admin_mismatches_count: 1,
            naer_divergences_count: 2,
            phny_count: 1,
            assumption_dispositions: None,
            unsupported_warnings: Vec::new(),
            resolved_valuation_rules: BTreeMap::new(),
            valuation_seed: Arc::default(),
            numerical_policy: actuarial_math::common::NumericalPolicy::default_policy(),
        };

        let mut hedge_summary = BTreeMap::new();
        hedge_summary.insert("VA_01".to_string(), BlockHedgeSummary::default());
        let mut runtime_degradations = BTreeMap::new();
        runtime_degradations.insert("KernelFallback".to_string(), 3);
        let phny_diag = vec![Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::PhnyReviewThreshold,
            context: DiagnosticContext::alm("VA_01", 12),
            message: "VA_01/HighYield@120mo: net_spread 3.5% > 3.0%".to_string(),
        }];
        let ev_shared = PostMarchEvidence {
            krd_method: Some(KeyRateMethod::AdSinglePass),
            runtime_degradations,
            ..Default::default()
        };

        let m_single = ctx
            .build_manifest(ManifestOutcome {
                total_policies: 10,
                blocks_processed: 1,
                captured_tables: Some(vec!["block_asset_monthly".to_string()]),
                threshold_breaches: Vec::new(),
                aggregate_stochastic_reserve: BTreeMap::new(),
                phny_diagnostics: vec![(0, phny_diag.as_slice())],
                va_greeks: Vec::new(),
                ul_greeks: Vec::new(),
                krd_optimization: BTreeMap::new(),
                hedge_summary: actuarial_math::common::HedgeSummaryOutcome::SingleScenario(
                    hedge_summary.clone(),
                ),
                reinsurance_summary:
                    actuarial_math::common::ReinsuranceSummaryOutcome::SingleScenario(
                        BTreeMap::new(),
                    ),
                include_setup_warning_counts: false,
                post_march_evidence: &ev_shared,
                replay_provenance: None,
                assurance: None,
            })
            .expect("single manifest must build");

        let multi_hedge = actuarial_math::hedging::aggregate_multi_scenario_hedging(
            2,
            [&hedge_summary, &hedge_summary],
        );
        let m_scenarios = ctx
            .build_manifest(ManifestOutcome {
                total_policies: 20,
                blocks_processed: 2,
                captured_tables: None,
                threshold_breaches: Vec::new(),
                aggregate_stochastic_reserve: BTreeMap::new(),
                phny_diagnostics: vec![(0, phny_diag.as_slice())],
                va_greeks: Vec::new(),
                ul_greeks: Vec::new(),
                krd_optimization: BTreeMap::new(),
                hedge_summary: actuarial_math::common::HedgeSummaryOutcome::MultiScenario(
                    multi_hedge,
                ),
                reinsurance_summary:
                    actuarial_math::common::ReinsuranceSummaryOutcome::MultiScenario(
                        BTreeMap::new(),
                    ),
                include_setup_warning_counts: true,
                post_march_evidence: &ev_shared,
                replay_provenance: None,
                assurance: None,
            })
            .expect("scenario manifest must build");

        // Shared provenance fields must match identically across single and scenario paths,
        // while single vs. multi-scenario block summaries populate distinct fields.
        assert_eq!(m_single.product_hashes, m_scenarios.product_hashes);
        assert_eq!(
            m_single.account_mapping_hash,
            m_scenarios.account_mapping_hash
        );
        assert!(m_single.account_mapping_hash.is_some());
        assert_eq!(m_single.reinvestment_modes, m_scenarios.reinvestment_modes);
        let dh_single = m_single.dynamic_hedging.as_ref().expect("single dh");
        let dh_scen = m_scenarios.dynamic_hedging.as_ref().expect("scenarios dh");
        assert_eq!(dh_single.greek_target, dh_scen.greek_target);
        assert_eq!(dh_single.target_basis, dh_scen.target_basis);
        assert!(!dh_single.blocks.is_empty());
        assert!(dh_single.multi_scenario_blocks.is_empty());
        assert!(dh_scen.blocks.is_empty());
        assert_eq!(
            dh_scen.multi_scenario_blocks["VA_01"]
                .execution_totals
                .scenarios_executed,
            2
        );
        assert_eq!(m_single.krd_method, Some(KeyRateMethod::AdSinglePass));
        assert_eq!(m_single.krd_method, m_scenarios.krd_method);
        assert!(m_single.engine_build.is_some());

        // Single path keeps setup warnings out (already inside collector); scenario path includes them.
        assert_eq!(
            m_single.degradation_counts.get("ContractLoadFallback"),
            Some(&2)
        );
        assert_eq!(m_single.degradation_counts.get("SetupFallback"), Some(&1));
        assert_eq!(m_single.degradation_counts.get("KernelFallback"), Some(&3));
        assert_eq!(m_single.degradation_counts.get("AdminValueMismatch"), None);
        assert_eq!(
            m_scenarios.degradation_counts.get("AdminValueMismatch"),
            Some(&1)
        );
        assert_eq!(
            m_scenarios.degradation_counts.get("AssumptionOutOfRange"),
            Some(&2)
        );
        assert_eq!(
            m_scenarios.degradation_counts.get("PhnyReviewThreshold"),
            Some(&1)
        );
        assert!(m_single.gpu_routing.is_none() && m_scenarios.gpu_routing.is_none());
        let leg_s = serde_json::to_string(&m_single).unwrap();
        assert!(!leg_s.contains("gpu_routing"));
        use actuarial_math::common::{GpuRoutingBucket as B, GpuRoutingReport};
        let empty = GpuRoutingReport::default();
        assert_eq!(assemble_gpu_routing(std::iter::empty()), Ok(None));
        assert_eq!(
            assemble_gpu_routing([GpuRoutingInput::Absent, GpuRoutingInput::Absent]),
            Ok(None)
        );
        assert_eq!(
            assemble_gpu_routing([GpuRoutingInput::Absent, GpuRoutingInput::Available(&empty)]),
            Ok(Some(empty))
        );
        let (mut s0, mut s1) = (GpuRoutingReport::default(), GpuRoutingReport::default());
        s0.record("stat", "ul_standard", B::Dispatched("local".into()));
        s1.record("stat", "ul_standard", B::Dispatched("local".into()));
        s1.record("va", "variable_annuity", B::CpuMirror);
        let m = assemble_gpu_routing([
            GpuRoutingInput::Available(&s0),
            GpuRoutingInput::Absent,
            GpuRoutingInput::Available(&s1),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(m.total_units(), 3);
        let loc_c = m.bases["stat"]["ul_standard"].dispatched.get("local");
        assert_eq!(
            (loc_c, m.bases["va"]["variable_annuity"].cpu_mirror),
            (Some(&2), 1)
        );
        assert!(
            assemble_gpu_routing([
                GpuRoutingInput::Available(&s0),
                GpuRoutingInput::Unavailable,
                GpuRoutingInput::Available(&s1),
            ])
            .is_err()
        );
        assert!(assemble_gpu_routing([GpuRoutingInput::from_outcome(None, true)]).is_err());
        assert_eq!(
            assemble_gpu_routing([GpuRoutingInput::from_outcome(None, false)]),
            Ok(None)
        );
        // Single-scenario Failed evidence blocks POP-01 with family + [0] attribution (#855).
        let ev = PostMarchEvidence {
            population_verification: single_family_evidence("population", None),
            ..Default::default()
        };
        let (mut p_l, mut s_l) = (
            actuarial_math::common::IdCoverageLedger::freeze(["P1".into()]).unwrap(),
            actuarial_math::common::IdCoverageLedger::freeze([0u32]).unwrap(),
        );
        p_l.record_completed("P1".into());
        s_l.record_completed(0);
        let p_cov = actuarial_math::common::PolicyCoverageSummary {
            run: p_l.finalize(),
            by_block: BTreeMap::new(),
        };
        let (s_cov, rules, diag) = (s_l.finalize(), BTreeMap::new(), Default::default());
        let pre = prepare_pre_replay_controls(PreReplayControlInput {
            run_config: &run_config,
            total_policies: 1,
            policy_coverage: &p_cov,
            scenario_coverage: &s_cov,
            diagnostic_rollup: &diag,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &rules,
            valuation_seed: &ctx.valuation_seed,
            numerical_policy: Some(&ctx.numerical_policy),
            post_march_evidence: &ev,
        });
        let (_, ps, rep) = finalize_post_march_controls(pre, None, true, None);
        assert_eq!(ps, actuarial_math::common::PublicationStatus::Blocked);
        let pop = rep
            .evaluations
            .iter()
            .find(|e| e.control_id == "POP-01")
            .unwrap();
        assert!(matches!(
            &pop.outcome,
            actuarial_math::common::ControlOutcome::NotEvaluated { reason }
                if reason.contains("population") && reason.contains("[0]")
        ));
    }

    #[test]
    fn post_march_controls_block_when_population_missing_or_failing() {
        use actuarial_math::common::{
            ControlOutcome, DecrementTiming, NumericalPolicy, PolicyCoverageSummary,
            PolicyMonthPopulationObservation, PostExitCashFlowKind, PublicationStatus,
            ReportedBlockMonthTotals, ResultQuality, reconcile_population,
        };
        let cfg = RunConfig::default();
        let ledger = actuarial_math::common::IdCoverageLedger::freeze(["P1".to_string()]).unwrap();
        let mut p_ledger = ledger.clone();
        p_ledger.record_completed("P1".to_string());
        let policy_coverage = PolicyCoverageSummary {
            run: p_ledger.finalize(),
            by_block: BTreeMap::new(),
        };
        let mut s_ledger = actuarial_math::common::IdCoverageLedger::freeze([0_u32]).unwrap();
        s_ledger.record_completed(0);
        let scenario_coverage = s_ledger.finalize();
        let rollup = actuarial_math::common::DiagnosticRollup::default();
        let val_rules = BTreeMap::new();
        let val_seed = Arc::default();
        let np = NumericalPolicy::default_policy();

        // 1. Missing verification reports -> POP/AV/RSV/AST NotEvaluated -> Blocked (single & multi-scenario).
        let (_, pub_missing, rep_missing) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        assert_eq!(pub_missing, PublicationStatus::Blocked);
        let check_missing = |rep: &actuarial_math::common::ControlEvaluationReport, tag: &str| {
            for cid in [
                "POP-01", "POP-02", "POP-03", "AV-01", "AV-02", "AV-03", "RSV-01", "RSV-02",
                "RSV-03", "AST-01", "AST-02", "AST-03",
            ] {
                let ev = rep
                    .evaluations
                    .iter()
                    .find(|e| e.control_id == cid)
                    .unwrap();
                assert!(
                    matches!(ev.outcome, ControlOutcome::NotEvaluated { .. }),
                    "{tag} {cid}: {:?}",
                    ev.outcome
                );
            }
        };
        check_missing(&rep_missing, "single");
        let (_, pub_m, rep_m) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: true,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        assert_eq!(pub_m, PublicationStatus::Blocked);
        check_missing(&rep_m, "multi");

        // 2. Deliberately failing observation (double termination + post-exit active flow) -> Failed -> Blocked.
        let obs = PolicyMonthPopulationObservation {
            scenario_id: 0,
            block_id: "blk".into(),
            month: 1,
            policy_id: "P_BAD".into(),
            product_family: "fixed".into(),
            timing: DecrementTiming::ExplicitCounts,
            is_anniversary: false,
            is_issue_month: true,
            bom_inforce: 0.0,
            entries: 0.0,
            reinstatements: 0.0,
            mortality_rate: 0.0,
            lapse_rate: 0.0,
            explicit_deaths: None,
            explicit_lapses: Some(1.0),
            maturities: 0.0,
            other_exits: 0.0,
            other_exit_kind: None,
            adjustment: 0.0,
            adjustment_kind: None,
            observed_eom_inforce: 0.0,
            bom_active_contracts: 0,
            entry_contracts: 0,
            reinstatement_contracts: 0,
            terminated_contracts: 1,
            eom_active_contracts: 0,
            has_exit_settlement_flow: false,
            post_exit_cash_flow_kind: PostExitCashFlowKind::NewActiveCashFlow,
            post_exit_active_flow_amount: 100.0,
        };
        let rep = vec![ReportedBlockMonthTotals {
            scenario_id: 0,
            block_id: "blk".into(),
            month: 1,
            reported_policy_count: 0,
            reported_total_eom_inforce: 0.0,
        }];
        let pv = reconcile_population(&[obs], &rep, &np).unwrap();
        assert!(!pv.pop02_passed);
        let (q, pub_fail, rep_fail) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: Some(&pv),
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        assert_eq!(q, ResultQuality::Completed);
        assert_eq!(pub_fail, PublicationStatus::Blocked);
        let pop02 = rep_fail
            .evaluations
            .iter()
            .find(|e| e.control_id == "POP-02")
            .unwrap();
        assert!(matches!(pop02.outcome, ControlOutcome::Failed { .. }));
    }

    #[test]
    fn post_march_controls_block_on_missing_or_failing_contract_value_verification() {
        use actuarial_math::common::{
            AccountRollForwardObservation, BalanceKind, ContractValueProductFamily, ControlOutcome,
            NumericalPolicy, PolicyCoverageSummary, PolicyMonthContractValueObservation,
            PublicationStatus, ReportedBlockValueTotals, ResultQuality, reconcile_contract_values,
        };

        let cfg = RunConfig::default();
        let mut p_ledger =
            actuarial_math::common::IdCoverageLedger::freeze(["P_BAD".to_string()]).unwrap();
        p_ledger.record_completed("P_BAD".to_string());
        let policy_coverage = PolicyCoverageSummary {
            run: p_ledger.finalize(),
            by_block: BTreeMap::new(),
        };
        let mut s_ledger = actuarial_math::common::IdCoverageLedger::freeze([0_u32]).unwrap();
        s_ledger.record_completed(0);
        let scenario_coverage = s_ledger.finalize();
        let rollup = actuarial_math::common::DiagnosticRollup::default();
        let val_rules = BTreeMap::new();
        let val_seed = Arc::default();
        let np = NumericalPolicy::default_policy();

        // 1. Missing contract_value_verification -> AV-01..03 NotEvaluated -> Blocked.
        let (_, pub_missing, rep_missing) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        assert_eq!(pub_missing, PublicationStatus::Blocked);
        for cid in ["AV-01", "AV-02", "AV-03"] {
            let ev = rep_missing
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .unwrap();
            assert!(matches!(ev.outcome, ControlOutcome::NotEvaluated { .. }));
        }

        // 2. Roll-forward mismatch + post-exit active balance retention -> AV-01 & AV-03 Failed -> Blocked.
        let obs = PolicyMonthContractValueObservation {
            scenario_id: 0,
            block_id: "blk".into(),
            month: 1,
            policy_id: "P_BAD".into(),
            product_family: ContractValueProductFamily::UniversalLife,
            is_exited: true,
            eom_inforce: 0.0,
            expected_presence: None,
            accounts: vec![AccountRollForwardObservation {
                balance_id: "account_value".into(),
                balance_kind: BalanceKind::AccountValue,
                opening: 100.0,
                allocated_premium: 20.0,
                closing: 110.0,
                inforce_weight: 0.0,
                inforce_weighted_closing: 110.0,
                unit_basis: false,
                ..Default::default()
            }],
            loan: None,
            guarantees: Vec::new(),
            lapse_prevention: None,
            transfers: Vec::new(),
        };
        let rep = vec![ReportedBlockValueTotals {
            scenario_id: 0,
            block_id: "blk".into(),
            month: 1,
            reported_account_value: 110.0,
            reported_policy_loans: 0.0,
            reported_side_fund: 0.0,
        }];
        let cv = reconcile_contract_values(&[obs], &rep, &np).unwrap();
        assert!(!cv.av01_passed && !cv.av03_passed);

        let (q, pub_fail, rep_fail) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: Some(&cv),
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        assert_eq!(q, ResultQuality::Completed);
        assert_eq!(pub_fail, PublicationStatus::Blocked);
        for cid in ["AV-01", "AV-03"] {
            let ev = rep_fail
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .unwrap();
            assert!(matches!(ev.outcome, ControlOutcome::Failed { .. }));
        }
    }

    #[test]
    fn post_march_controls_block_on_missing_or_failing_reinsurance_verification() {
        use actuarial_math::common::{
            ControlOutcome, GrossCededNetLine, MultiScenarioReinsuranceAuditInput, NumericalPolicy,
            PolicyCoverageSummary, PolicyMonthReinsuranceObservation, PublicationStatus,
            ReinsuranceFlowKind, ResultQuality, ScenarioReinsuranceSnapshot,
            audit_multi_scenario_reinsurance, merge_scenario_reinsurance_reports,
            reconcile_reinsurance,
        };
        use actuarial_math::reinsurance::{
            BlockReinsuranceSummary, aggregate_multi_scenario_reinsurance,
        };

        let mut p_ledger =
            actuarial_math::common::IdCoverageLedger::freeze(["P_REI".to_string()]).unwrap();
        p_ledger.record_completed("P_REI".to_string());
        let policy_coverage = PolicyCoverageSummary {
            run: p_ledger.finalize(),
            by_block: BTreeMap::new(),
        };
        let mut s_ledger = actuarial_math::common::IdCoverageLedger::freeze([0_u32]).unwrap();
        s_ledger.record_completed(0);
        let scenario_coverage = s_ledger.finalize();
        let rollup = actuarial_math::common::DiagnosticRollup::default();
        let val_rules = BTreeMap::new();
        let val_seed = Arc::default();
        let np = NumericalPolicy::default_policy();

        // 1. Unceded run (`reinsurance_config: None`) -> REI-01..03 NotApplicable.
        let cfg_unceded = RunConfig::default();
        let (_, _, rep_unceded) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg_unceded,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        for cid in ["REI-01", "REI-02", "REI-03"] {
            let ev = rep_unceded
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .unwrap();
            assert!(matches!(ev.outcome, ControlOutcome::NotApplicable { .. }));
        }

        // 2. Ceded run with missing reinsurance_verification -> REI-01..03 NotEvaluated -> Blocked.
        let cfg_ceded = RunConfig {
            reinsurance_config: Some("reinsurance/example.toml".into()),
            ..RunConfig::default()
        };
        let (_, pub_missing, rep_missing) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg_ceded,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: true,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        assert_eq!(pub_missing, PublicationStatus::Blocked);
        for cid in ["REI-01", "REI-02", "REI-03"] {
            let ev = rep_missing
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .unwrap();
            assert!(matches!(ev.outcome, ControlOutcome::NotEvaluated { .. }));
        }

        // 3. Failing REI-01 (gross - ceded != net) + failing REI-03 (100x stock summation) -> Blocked.
        let bad_obs = PolicyMonthReinsuranceObservation {
            scenario_id: 0,
            block_id: "blk".into(),
            month: 1,
            policy_id: "P_REI".into(),
            product_id: "ul_standard".into(),
            treaty_id: "COINS_001".into(),
            treaty_kind: "coinsurance".into(),
            treaty_order: 1,
            expected_applicable: true,
            active_on_date: true,
            coverage_excluded: false,
            bom_inforce: 1.0,
            death_benefit_unit: 100_000.0,
            reserve_or_av_unit: 10_000.0,
            retention: None,
            ..Default::default()
        };
        // Populate lines on bad_obs via assign to satisfy clippy cleanly.
        let mut bad_obs = bad_obs;
        bad_obs.lines = vec![GrossCededNetLine {
            flow_kind: ReinsuranceFlowKind::Premium,
            coverage_id: "base".into(),
            basis: None,
            gross: 100.0,
            ceded: 30.0,
            net: 80.0,
            expected_share: Some(0.30),
            ceded_limit: None,
            is_treaty_only: false,
        }];
        let rv_single = reconcile_reinsurance(&[bad_obs], &[], &[], &np).unwrap();
        let mut s_map = BTreeMap::new();
        let mut blk = BlockReinsuranceSummary::default();
        blk.ending_reserve_credit.insert("statutory".into(), 1000.0);
        s_map.insert("blk".to_string(), blk);
        let mut ms = aggregate_multi_scenario_reinsurance(100, std::iter::repeat_n(&s_map, 100));
        // Deliberately simulate the old 100x summation bug on closing reserve credit:
        ms.get_mut("blk")
            .unwrap()
            .expected
            .ending_reserve_credit
            .insert("statutory".into(), 100_000.0);
        let snapshots: Vec<ScenarioReinsuranceSnapshot> = (0..100)
            .map(|sid| ScenarioReinsuranceSnapshot {
                scenario_id: sid,
                blocks: s_map.clone(),
            })
            .collect();
        let audit_bad = audit_multi_scenario_reinsurance(
            &MultiScenarioReinsuranceAuditInput {
                expected_scenarios: 100,
                snapshots,
                reported: ms,
            },
            &np,
        )
        .unwrap();
        let rv_fail =
            merge_scenario_reinsurance_reports(&[&rv_single], Some(&audit_bad), &np).unwrap();
        assert!(!rv_fail.rei01_passed && !rv_fail.rei03_passed);

        let (q, pub_fail, rep_fail) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg_ceded,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: true,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: Some(&rv_fail),
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        assert_eq!(q, ResultQuality::Completed);
        assert_eq!(pub_fail, PublicationStatus::Blocked);
        for cid in ["REI-01", "REI-03"] {
            let ev = rep_fail
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .unwrap();
            assert!(matches!(ev.outcome, ControlOutcome::Failed { .. }));
        }

        // 4. Passing reinsurance verification passes REI-01..03.
        let rv_ok = reconcile_reinsurance(&[], &[], &[], &np).unwrap();
        let (_, _, rep_ok) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg_ceded,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: true,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: Some(&rv_ok),
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        for cid in ["REI-01", "REI-02", "REI-03"] {
            let ev = rep_ok
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .unwrap();
            assert!(matches!(ev.outcome, ControlOutcome::Passed));
        }
    }

    #[test]
    fn post_march_controls_block_on_missing_or_failing_reserve_coverage_verification() {
        use actuarial_math::common::{
            ControlOutcome, ExpectedReserveKind, ExpectedReserveUnit, NumericalPolicy,
            PolicyCoverageSummary, PublicationStatus, ReportedBlockReserveBridge, ResultQuality,
            reconcile_reserve_coverage,
        };
        let cfg = RunConfig::default();
        let mut p_ledger =
            actuarial_math::common::IdCoverageLedger::freeze(["P_RSV".to_string()]).unwrap();
        p_ledger.record_completed("P_RSV".to_string());
        let policy_coverage = PolicyCoverageSummary {
            run: p_ledger.finalize(),
            by_block: BTreeMap::new(),
        };
        let mut s_ledger = actuarial_math::common::IdCoverageLedger::freeze([0_u32]).unwrap();
        s_ledger.record_completed(0);
        let scenario_coverage = s_ledger.finalize();
        let rollup = actuarial_math::common::DiagnosticRollup::default();
        let val_rules = BTreeMap::new();
        let val_seed = Arc::default();
        let np = NumericalPolicy::default_policy();

        // 1. Missing reserve_coverage_verification -> RSV-01..03 NotEvaluated -> Blocked.
        let (_, pub_missing, rep_missing) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        assert_eq!(pub_missing, PublicationStatus::Blocked);
        for cid in ["RSV-01", "RSV-02", "RSV-03"] {
            let ev = rep_missing
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .unwrap();
            assert!(matches!(ev.outcome, ControlOutcome::NotEvaluated { .. }));
        }

        // 2. Missing produced observation + matching block total -> RSV-02 Failed -> Blocked.
        let rsv_fail = reconcile_reserve_coverage(
            &[ExpectedReserveUnit {
                scenario_id: 0,
                block_id: "blk".into(),
                month: 0,
                policy_id: "P_RSV".into(),
                basis: "statutory".into(),
                expected_kind: ExpectedReserveKind::FreshValuation,
                expected_source_month: Some(0),
                expected_source_date: None,
                expected_method: String::new(),
                expected_edition: String::new(),
                expected_execution_path: String::new(),
                exemption_reason: None,
                allow_zero: true,
                allow_negative: false,
            }],
            &[],
            &[ReportedBlockReserveBridge {
                scenario_id: 0,
                block_id: "blk".into(),
                month: 0,
                basis: "statutory".into(),
                reported_block_total: 0.0,
                overlays: Vec::new(),
            }],
            &[],
            &np,
        )
        .unwrap();
        assert!(!rsv_fail.rsv02_passed);
        let (q, pub_fail, rep_fail) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: Some(&rsv_fail),
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        assert_eq!(q, ResultQuality::Completed);
        assert_eq!(pub_fail, PublicationStatus::Blocked);
        let ev2 = rep_fail
            .evaluations
            .iter()
            .find(|e| e.control_id == "RSV-02")
            .unwrap();
        assert!(matches!(ev2.outcome, ControlOutcome::Failed { .. }));

        // 3. Passing reserve_coverage_verification passes RSV-01..03.
        let rsv_ok = reconcile_reserve_coverage(&[], &[], &[], &[], &np).unwrap();
        let (_, _, rep_ok) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: Some(&rsv_ok),
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        for cid in ["RSV-01", "RSV-02", "RSV-03"] {
            let ev = rep_ok
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .unwrap();
            assert!(matches!(ev.outcome, ControlOutcome::Passed));
        }
    }

    #[test]
    fn post_march_controls_block_on_missing_or_failing_asset_verification() {
        use actuarial_math::common::{
            BlockMonthCashObservation, ControlOutcome, NumericalPolicy, PolicyCoverageSummary,
            PublicationStatus, ResultQuality, reconcile_assets,
        };
        let cfg = RunConfig::default();
        let mut p_ledger =
            actuarial_math::common::IdCoverageLedger::freeze(["P_AST".to_string()]).unwrap();
        p_ledger.record_completed("P_AST".to_string());
        let policy_coverage = PolicyCoverageSummary {
            run: p_ledger.finalize(),
            by_block: BTreeMap::new(),
        };
        let mut s_ledger = actuarial_math::common::IdCoverageLedger::freeze([0_u32]).unwrap();
        s_ledger.record_completed(0);
        let scenario_coverage = s_ledger.finalize();
        let rollup = actuarial_math::common::DiagnosticRollup::default();
        let val_rules = BTreeMap::new();
        let val_seed = Arc::default();
        let np = NumericalPolicy::default_policy();

        // 1. Missing asset_verification -> AST-01..03 NotEvaluated -> Blocked.
        let (_, pub_missing, rep_missing) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        assert_eq!(pub_missing, PublicationStatus::Blocked);
        for cid in ["AST-01", "AST-02", "AST-03"] {
            let ev = rep_missing
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .unwrap();
            assert!(matches!(ev.outcome, ControlOutcome::NotEvaluated { .. }));
        }

        // 2. Failing cash bridge -> AST-02 Failed -> Blocked.
        let av_fail = reconcile_assets(
            &[],
            &[BlockMonthCashObservation {
                scenario_id: 0,
                block_id: "blk".into(),
                month: 1,
                opening_cash: 100.0,
                closing_cash: 150.0,
                reported_book_value: 150.0,
                reported_market_value: 150.0,
                ..Default::default()
            }],
            &[],
            &np,
        )
        .unwrap();
        assert!(!av_fail.ast02_passed);
        let (q, pub_fail, rep_fail) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: Some(&av_fail),
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        assert_eq!(q, ResultQuality::Completed);
        assert_eq!(pub_fail, PublicationStatus::Blocked);
        let ev2 = rep_fail
            .evaluations
            .iter()
            .find(|e| e.control_id == "AST-02")
            .unwrap();
        assert!(matches!(ev2.outcome, ControlOutcome::Failed { .. }));

        // 3. Passing asset_verification passes AST-01..03.
        let av_ok = reconcile_assets(&[], &[], &[], &np).unwrap();
        let (_, _, rep_ok) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: Some(&av_ok),
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        for cid in ["AST-01", "AST-02", "AST-03"] {
            let ev = rep_ok
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .unwrap();
            assert!(matches!(ev.outcome, ControlOutcome::Passed));
        }
    }

    #[test]
    fn post_march_controls_block_on_missing_or_failing_accounting_verification() {
        use actuarial_math::common::{
            AccountingReconciliationInput, ControlOutcome, ExternalBridgeState, NumericalPolicy,
            PolicyCoverageSummary, PublicationStatus, ResultQuality, reconcile_accounting,
        };
        let cfg = RunConfig::default();
        let mut p_ledger =
            actuarial_math::common::IdCoverageLedger::freeze(["P_ACC".to_string()]).unwrap();
        p_ledger.record_completed("P_ACC".to_string());
        let policy_coverage = PolicyCoverageSummary {
            run: p_ledger.finalize(),
            by_block: BTreeMap::new(),
        };
        let mut s_ledger = actuarial_math::common::IdCoverageLedger::freeze([0_u32]).unwrap();
        s_ledger.record_completed(0);
        let scenario_coverage = s_ledger.finalize();
        let rollup = actuarial_math::common::DiagnosticRollup::default();
        let val_rules = BTreeMap::new();
        let val_seed = Arc::default();
        let np = NumericalPolicy::default_policy();

        let empty_input = || AccountingReconciliationInput {
            minor_unit_scale: 2,
            suspense_account_codes: vec!["00110190".into()],
            expected_events: Vec::new(),
            journal_groups: Vec::new(),
            roll_forwards: Vec::new(),
            presentation_rules: Vec::new(),
            working_store_state: ExternalBridgeState::Unavailable,
            working_store_reason: Some("offline".into()),
            working_store_rows: Vec::new(),
            permanent_rollup_state: ExternalBridgeState::Unavailable,
            permanent_rollup_reason: Some("offline".into()),
            permanent_rollup_rows: Vec::new(),
            require_working_store: false,
            require_permanent_rollup: false,
            statement_lines: Vec::new(),
        };

        // 1. Missing accounting_verification -> ACC-01..03 NotEvaluated -> Blocked.
        let (_, pub_missing, rep_missing) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        assert_eq!(pub_missing, PublicationStatus::Blocked);
        for cid in ["ACC-01", "ACC-02", "ACC-03"] {
            let ev = rep_missing
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .unwrap();
            assert!(matches!(ev.outcome, ControlOutcome::NotEvaluated { .. }));
        }

        // 2. Failing ACC-03 (required store unavailable) -> Failed -> Blocked.
        let mut fail_inp = empty_input();
        fail_inp.require_working_store = true;
        let acc_fail = reconcile_accounting(&fail_inp, &np);
        assert!(!acc_fail.acc03_passed);
        let (q, pub_fail, rep_fail) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: Some(&acc_fail),
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        assert_eq!(q, ResultQuality::Completed);
        assert_eq!(pub_fail, PublicationStatus::Blocked);
        let ev3 = rep_fail
            .evaluations
            .iter()
            .find(|e| e.control_id == "ACC-03")
            .unwrap();
        assert!(matches!(ev3.outcome, ControlOutcome::Failed { .. }));

        // 3. Passing accounting_verification passes ACC-01..03.
        let acc_ok = reconcile_accounting(&empty_input(), &np);
        let (_, _, rep_ok) = evaluate_post_march_controls(PostMarchControlInput {
            run_config: &cfg,
            is_multi_scenario: false,
            total_policies: 1,
            policy_coverage: &policy_coverage,
            scenario_coverage: &scenario_coverage,
            diagnostic_rollup: &rollup,
            threshold_breaches: &[],
            failed_policies: 0,
            incomplete_scenario_ids: &[],
            has_reinsurance_provenance: false,
            assumption_dispositions: None,
            resolved_valuation_rules: &val_rules,
            valuation_seed: &val_seed,
            valuation_verification: None,
            numerical_policy: Some(&np),
            numerical_verification: None,
            population_verification: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: Some(&acc_ok),
            replay_provenance: None,
            is_dry_run_no_manifest: true,
        });
        for cid in ["ACC-01", "ACC-02", "ACC-03"] {
            let ev = rep_ok
                .evaluations
                .iter()
                .find(|e| e.control_id == cid)
                .unwrap();
            assert!(matches!(ev.outcome, ControlOutcome::Passed));
        }
    }

    #[test]
    fn timing_breakdown_scales_reserve_share_of_march() {
        use std::time::Duration;
        let tb = timing_breakdown(&PhaseTimings {
            data_loading: Duration::ZERO,
            setup: Duration::ZERO,
            march: Duration::from_millis(1000),
            reserve_firing: Duration::from_millis(30),
            block_month: Duration::from_millis(60),
            reconcile: Duration::ZERO,
            output: Duration::ZERO,
            ledger_write: Duration::ZERO,
            teardown: Duration::ZERO,
        });
        assert_eq!(tb.projection_ms, 1000);
        assert_eq!(tb.reserve_ms, 500);

        // Full-precision ratio before ms conversion (sub-ms numerator/denominator).
        let sub_ms = timing_breakdown(&PhaseTimings {
            data_loading: Duration::ZERO,
            setup: Duration::ZERO,
            march: Duration::from_millis(1000),
            reserve_firing: Duration::from_micros(300),
            block_month: Duration::from_micros(600),
            reconcile: Duration::ZERO,
            output: Duration::ZERO,
            ledger_write: Duration::ZERO,
            teardown: Duration::ZERO,
        });
        assert_eq!(sub_ms.reserve_ms, 500);
    }

    #[test]
    fn timing_breakdown_zero_block_month_yields_zero_reserve() {
        use std::time::Duration;
        let tb = timing_breakdown(&PhaseTimings {
            data_loading: Duration::ZERO,
            setup: Duration::ZERO,
            march: Duration::from_millis(1000),
            reserve_firing: Duration::from_millis(30),
            block_month: Duration::ZERO,
            reconcile: Duration::ZERO,
            output: Duration::ZERO,
            ledger_write: Duration::ZERO,
            teardown: Duration::ZERO,
        });
        assert_eq!(tb.reserve_ms, 0);
    }

    #[test]
    fn timing_breakdown_maps_each_phase_one_to_one() {
        use std::time::Duration;
        let tb = timing_breakdown(&PhaseTimings {
            data_loading: Duration::from_millis(11),
            setup: Duration::from_millis(22),
            march: Duration::from_millis(100),
            reserve_firing: Duration::from_millis(33),
            block_month: Duration::from_millis(100),
            reconcile: Duration::from_millis(44),
            output: Duration::from_millis(55),
            ledger_write: Duration::from_millis(16),
            teardown: Duration::from_millis(66),
        });
        assert_eq!(tb.data_loading_ms, 11);
        assert_eq!(tb.setup_ms, 22);
        assert_eq!(tb.projection_ms, 100);
        assert_eq!(tb.reserve_ms, 33);
        assert_eq!(tb.reconcile_ms, 44);
        assert_eq!(tb.output_ms, 55);
        assert_eq!(tb.ledger_write_ms, 16);
        assert_eq!(tb.teardown_ms, 66);
    }

    #[test]
    fn assurance_timing_breakdown_maps_one_to_one_and_teardown_sum() {
        use insurance_core::alm::{
            AssuranceComponentTimings, ComponentTiming, CpuTimeSample, FamilyAssuranceTiming,
            RetainedEvidence,
        };
        use std::time::Duration;

        let pre = ComponentTiming {
            wall: Duration::from_micros(600),
            cpu: CpuTimeSample::Measured(Duration::from_micros(400)),
        };
        let post = ComponentTiming {
            wall: Duration::from_micros(700),
            cpu: CpuTimeSample::Measured(Duration::from_micros(500)),
        };
        let parent_teardown = pre.wall + post.wall;
        let out = assurance_timing_breakdown(&AssuranceTimingInputs {
            orchestrator: AssuranceComponentTimings {
                capture_worker_elapsed: Duration::from_millis(9),
                population: FamilyAssuranceTiming {
                    drain: ComponentTiming {
                        wall: Duration::from_millis(2),
                        cpu: CpuTimeSample::Measured(Duration::from_millis(1)),
                    },
                    reconcile: ComponentTiming {
                        wall: Duration::from_millis(3),
                        cpu: CpuTimeSample::Measured(Duration::from_millis(2)),
                    },
                    retained: vec![RetainedEvidence::new("policy_month_observations", 42)],
                    evaluated: vec![RetainedEvidence::new("policy_month_observations", 42)],
                    mode: Some(
                        actuarial_math::common::FamilyReconciliationMode::batch_only(
                            actuarial_math::common::ReconciliationMode::InlineInvariants,
                        ),
                    ),
                },
                ..Default::default()
            },
            accounting_timing: ComponentTiming {
                wall: Duration::from_millis(4),
                cpu: CpuTimeSample::Measured(Duration::from_millis(3)),
            },
            accounting_evaluated: vec![
                RetainedEvidence::new("journal_lines", 10),
                RetainedEvidence::new("account_period_roll_forwards", 2),
            ],
            accounting_retained: vec![
                RetainedEvidence::new("journal_lines", 10),
                RetainedEvidence::new("account_period_roll_forwards", 2),
            ],
            accounting_mode: Some(
                actuarial_math::common::FamilyReconciliationMode::batch_only(
                    actuarial_math::common::ReconciliationMode::InlineInvariants,
                ),
            ),
            post_march: ComponentTiming {
                wall: Duration::from_millis(5),
                cpu: CpuTimeSample::Measured(Duration::ZERO),
            },
            teardown_pre_output: pre,
            teardown_post_output: post,
        });
        assert_eq!(out.cpu_clock, "thread_cpu_time");
        assert_eq!(out.capture_cpu_method, "external_profile");
        assert_eq!(out.capture_worker_elapsed_ms, 9);
        let keys: Vec<&str> = out.families.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "accounting",
                "asset",
                "contract_value",
                "population",
                "reinsurance",
                "reserve_coverage",
            ]
        );
        assert_eq!(out.families["accounting"].drain_wall_ms, 0);
        assert_eq!(out.families["accounting"].drain_cpu_ms, None);
        assert_eq!(out.families["accounting"].reconcile_wall_ms, 4);
        assert_eq!(out.families["accounting"].retained[0].count, 10);
        assert_eq!(out.families["accounting"].evaluated[0].count, 10);
        assert!(out.families["accounting"].mode.unwrap().inline_unavailable);
        assert_eq!(out.families["population"].retained[0].count, 42);
        assert_eq!(out.families["population"].evaluated[0].count, 42);
        assert!(out.families["population"].mode.unwrap().inline_unavailable);
        assert!(out.families["asset"].mode.is_none());
        assert_eq!(out.post_march_cpu_ms, Some(0));
        assert_eq!(parent_teardown, Duration::from_micros(1300));
        assert!(
            out.teardown_pre_output_wall_ms + out.teardown_post_output_wall_ms
                <= parent_teardown.as_millis() as u64
        );
    }

    #[test]
    fn pre_replay_control_evidence_digest_changes_with_evidence_under_same_policy() {
        use actuarial_math::common::{
            CONTROL_EVIDENCE_DIGEST_UNAVAILABLE, DiagnosticRollup, IdCoverageLedger,
            NumericalPolicy, PolicyCoverageSummary,
        };
        let raw = r#"{"projection_date":"2026-01-01","contract_source":"csv","contract_file":"c.csv","projection_months":12}"#;
        let cfg: RunConfig = serde_json::from_str(raw).unwrap();
        let policy = NumericalPolicy::default_policy();
        let mut p_led = IdCoverageLedger::freeze(["1".to_string()]).unwrap();
        p_led.record_completed("1".to_string());
        let p_cov = PolicyCoverageSummary {
            run: p_led.finalize(),
            by_block: BTreeMap::new(),
        };
        let mut s_led = IdCoverageLedger::freeze([0u32]).unwrap();
        s_led.record_completed(0u32);
        let (s_cov, rules) = (s_led.finalize(), BTreeMap::new());
        let val_seed = crate::valuation_cohorts::ValuationVerificationSeed::default();
        let warn = DiagnosticRollup {
            warning_count: 1,
            ..Default::default()
        };
        let empty_ev = PostMarchEvidence::default();
        let eval_with = |diag: &DiagnosticRollup| {
            prepare_pre_replay_controls(PreReplayControlInput {
                run_config: &cfg,
                total_policies: 1,
                policy_coverage: &p_cov,
                scenario_coverage: &s_cov,
                diagnostic_rollup: diag,
                threshold_breaches: &[],
                failed_policies: 0,
                incomplete_scenario_ids: &[],
                has_reinsurance_provenance: false,
                assumption_dispositions: None,
                resolved_valuation_rules: &rules,
                valuation_seed: &val_seed,
                numerical_policy: Some(&policy),
                post_march_evidence: &empty_ev,
            })
            .control_evidence_digest
        };
        let (d1, d2) = (eval_with(&DiagnosticRollup::default()), eval_with(&warn));
        assert_eq!(d1, eval_with(&DiagnosticRollup::default()));
        assert!(d1 != policy.policy_hash && d2 != policy.policy_hash);
        assert!(d1 != CONTROL_EVIDENCE_DIGEST_UNAVAILABLE && d1 != d2);
    }
}
