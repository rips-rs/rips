//! Shared pre-march assumption disposition & table-coverage gate and post-march
//! runtime reconciliation (`spec/assumption-disposition/`, `#628` Track 2B, `#635` ASM).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use actuarial_math::common::manifest::ManifestInputs;
use actuarial_math::common::{
    AssumptionDispositionReport, AssumptionPrecedenceTier, AssumptionProductFamily,
    DiagnosticRollup, RateTableRegistry,
};
use actuarial_math::fixed::FixedProductTemplate;
use actuarial_math::interest::SpotCurve;
use chrono::Datelike;
use flexible_engine::assumption_bundle::AssumptionBundle;
use flexible_engine::assumption_disposition::{
    AssumptionOverlayContext, BundleResolutionInput, CohortCellBounds, CohortCoverageBounds,
    ProductAssumptionCapabilities, TableCoverageInput, audit_bundle_table_coverage,
    resolve_bundle_dispositions,
};
use flexible_engine::discount_spec::DiscountSpec;
use flexible_engine::product_config::{CompanyExpense, InnerLoopBasis};
use flexible_engine::valuation_assumptions::{ValuationAssumptionRegistry, resolve_basis_set};
use insurance_core::alm::BlockProduct;
use rips::engine::{ProgressWriter, RunConfig};

use crate::affinity::AffinityGroup;
use crate::alm_setup::{
    PerProductAssumptions, PerProductOuter, initial_aging, parse_contract_issue_date,
};
use crate::product_catalog::ProductCatalog;

pub(crate) struct AssumptionPreflightOutcome {
    pub report: AssumptionDispositionReport,
    pub unsupported_warnings: Vec<String>,
}

struct ProductCohortSummary {
    block_ids: Vec<String>,
    outer: CohortCoverageBounds,
    valuation: CohortCoverageBounds,
}

fn build_product_cohorts(
    groups: &[AffinityGroup],
    run_config: &RunConfig,
) -> Result<BTreeMap<String, ProductCohortSummary>, String> {
    let proj_date = run_config.projection_date;
    let proj_months = run_config.projection_months.max(1);
    let base_cal_year = proj_date.year().max(0) as u32;

    type CohortAccum = (
        BTreeSet<String>,
        Vec<CohortCellBounds>,
        Vec<CohortCellBounds>,
    );
    let mut by_product: BTreeMap<String, CohortAccum> = BTreeMap::new();

    for g in groups {
        let entry = by_product
            .entry(g.key.product_id.clone())
            .or_insert_with(|| (BTreeSet::new(), Vec::new(), Vec::new()));
        entry.0.insert(g.block_id.clone());
        if g.contracts.is_empty() {
            continue;
        }
        let mut min_m = u32::MAX;
        let mut max_m = 1u32;
        for c in &g.contracts {
            let issue_date = parse_contract_issue_date(c.policy_id, &c.issue_date, proj_date)
                .map_err(|e| format!("{e:#}"))?;
            let (pm, _) = initial_aging(issue_date, proj_date, g.key.issue_age);
            min_m = min_m.min(pm);
            max_m = max_m.max(pm);
        }
        let min_py = ((min_m - 1) / 12 + 1).max(1);
        let marched_py = ((max_m + proj_months.saturating_sub(1) - 1) / 12 + 1).max(min_py);
        let (outer_py, val_py) = match &g.product {
            BlockProduct::UniversalLife(ul) => {
                let cap = ul.maturity_age.saturating_sub(ul.issue_age).max(min_py);
                (cap, cap)
            }
            BlockProduct::Fixed(f) => match &f.template {
                FixedProductTemplate::Term { term_years, .. } => {
                    let cap = (*term_years).max(min_py);
                    (marched_py.min(cap).max(min_py), cap)
                }
                FixedProductTemplate::WholeLife { .. } => {
                    let cap = 121u32.saturating_sub(f.issue_age).max(min_py);
                    (marched_py.min(cap).max(min_py), cap)
                }
            },
            BlockProduct::DeferredAnnuity(a) => {
                let cap = 121u32.saturating_sub(a.issue_age).max(min_py);
                let va_py = ((max_m + 360 - 1) / 12 + 1).min(cap).max(min_py);
                (marched_py.min(cap).max(min_py), va_py)
            }
            BlockProduct::Iswl(i) => {
                let cap = 121u32.saturating_sub(i.issue_age).max(min_py);
                (marched_py.min(cap).max(min_py), cap)
            }
            BlockProduct::ParWl(p) => {
                let cap = 121u32.saturating_sub(p.issue_age).max(min_py);
                (marched_py.min(cap).max(min_py), cap)
            }
        };
        let chars: BTreeMap<String, String> = g
            .product
            .characteristics()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let outer_cell = CohortCellBounds {
            characteristics: chars.clone(),
            issue_age: g.key.issue_age,
            min_policy_year: min_py,
            max_policy_year: outer_py,
            min_calendar_year: Some(base_cal_year),
            max_calendar_year: Some(base_cal_year + outer_py.saturating_sub(min_py)),
        };
        let val_cell = CohortCellBounds {
            characteristics: chars,
            issue_age: g.key.issue_age,
            min_policy_year: min_py,
            max_policy_year: val_py,
            min_calendar_year: Some(base_cal_year),
            max_calendar_year: Some(base_cal_year + val_py.saturating_sub(min_py)),
        };
        entry.1.push(outer_cell.clone());
        entry.2.push(val_cell.clone());
        if g.key.valuation_cohort.is_some() {
            let v_entry = by_product
                .entry(g.key.valuation_config_key())
                .or_insert_with(|| (BTreeSet::new(), Vec::new(), Vec::new()));
            v_entry.0.insert(g.block_id.clone());
            v_entry.1.push(outer_cell);
            v_entry.2.push(val_cell);
        }
    }

    Ok(by_product
        .into_iter()
        .map(|(pid, (bids, outer_cells, val_cells))| {
            (
                pid,
                ProductCohortSummary {
                    block_ids: bids.into_iter().collect(),
                    outer: CohortCoverageBounds {
                        lookup_dates: vec![proj_date],
                        cells: outer_cells,
                        discount_horizon_months: proj_months,
                    },
                    valuation: CohortCoverageBounds {
                        lookup_dates: vec![proj_date],
                        cells: val_cells,
                        discount_horizon_months: proj_months,
                    },
                },
            )
        })
        .collect())
}

fn load_constant_spot_curve_opt(bundle: &AssumptionBundle, data_dir: &Path) -> Option<SpotCurve> {
    match &bundle.discount {
        DiscountSpec::ConstantCurveFile { curve_file } => {
            crate::assets::load_spot_curve_file(curve_file, data_dir).ok()
        }
        DiscountSpec::SmithWilson {
            curve_file,
            ufr,
            last_liquid_point_months,
            convergence_period_months,
            alpha,
        } => crate::assets::load_smith_wilson_curve(
            curve_file,
            data_dir,
            *ufr,
            *last_liquid_point_months,
            *convergence_period_months,
            *alpha,
        )
        .ok(),
        DiscountSpec::NelsonSiegel { curve_file }
        | DiscountSpec::NelsonSiegelSvensson { curve_file } => {
            let sv = matches!(&bundle.discount, DiscountSpec::NelsonSiegelSvensson { .. });
            crate::assets::load_nelson_siegel_curve(curve_file, data_dir, sv).ok()
        }
        _ => None,
    }
}

fn lookup_bundle_hash<'a>(
    inputs: Option<&'a ManifestInputs>,
    bundle_id: &str,
    source_path: Option<&str>,
) -> Option<&'a str> {
    let hashes = &inputs?.assumption_hashes;
    if let Some(p) = source_path
        && let Some(h) = hashes.get(p)
    {
        return Some(h.as_str());
    }
    hashes
        .iter()
        .find(|(k, _)| k.ends_with(&format!("/{bundle_id}.toml")) || k.as_str() == bundle_id)
        .map(|(_, v)| v.as_str())
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn evaluate_assumption_preflight(
    run_config: &RunConfig,
    data_dir: &Path,
    is_multi_scenario: bool,
    catalog: &ProductCatalog,
    groups: &[AffinityGroup],
    per_outer: &PerProductOuter,
    per_product: &PerProductAssumptions<'_>,
    assumption_registry: &ValuationAssumptionRegistry,
    rate_tables: &RateTableRegistry,
    manifest_inputs: Option<&ManifestInputs>,
    proj_overlay: Option<&flexible_engine::ProjectionAssumptionsFile>,
    writer: &ProgressWriter,
) -> Result<AssumptionPreflightOutcome, u8> {
    let cohorts = match build_product_cohorts(groups, run_config) {
        Ok(c) => c,
        Err(msg) => {
            writer.validation_error(&msg);
            return Err(1);
        }
    };
    let empty_table_hashes = BTreeMap::new();
    let table_hashes = manifest_inputs.map_or(&empty_table_hashes, |m| &m.rate_table_hashes);
    let default_cohort = CohortCoverageBounds {
        lookup_dates: vec![run_config.projection_date],
        cells: Vec::new(),
        discount_horizon_months: run_config.projection_months.max(1),
    };

    let mut report = AssumptionDispositionReport::default();
    let mut conflict_errors = Vec::new();

    let mut audit_one = |pid: &str,
                         block_ids: &[String],
                         bundle: &AssumptionBundle,
                         source_path: Option<&str>,
                         tier: AssumptionPrecedenceTier,
                         caps: &ProductAssumptionCapabilities,
                         overlays: &AssumptionOverlayContext,
                         cohort: &CohortCoverageBounds,
                         preloaded_curve: Option<&SpotCurve>| {
        let b_hash = lookup_bundle_hash(manifest_inputs, &bundle.bundle_id, source_path);
        match resolve_bundle_dispositions(&BundleResolutionInput {
            product_id: pid,
            block_ids,
            effective_date: run_config.projection_date,
            bundle,
            bundle_hash: b_hash,
            bundle_tier: tier,
            capabilities: caps,
            overlays,
        }) {
            Ok(recs) => report.records.extend(recs),
            Err(e) => conflict_errors.push(e),
        }
        let owned_curve = if preloaded_curve.is_none() {
            load_constant_spot_curve_opt(bundle, data_dir)
        } else {
            None
        };
        report
            .table_coverage
            .extend(audit_bundle_table_coverage(&TableCoverageInput {
                product_id: pid,
                capabilities: caps,
                bundle,
                rate_tables,
                table_hashes,
                preloaded_spot_curve: preloaded_curve.or(owned_curve.as_ref()),
                cohort,
            }));
    };

    for (pid, po) in per_outer {
        let Some(outer_bundle) =
            assumption_registry.resolve_bundle(&po.set, run_config.projection_date)
        else {
            continue;
        };
        let coh = cohorts.get(pid);
        let block_ids = coh.map_or(&[][..], |c| c.block_ids.as_slice());
        let outer_coh = coh.map_or(&default_cohort, |c| &c.outer);
        let val_coh = coh.map_or(&default_cohort, |c| &c.valuation);

        let Some(decl) = catalog.declarations.get(pid) else {
            continue;
        };
        let outer_caps = decl.outer_assumption_capabilities();
        let family = outer_caps.family;
        let has_idx = outer_caps.has_indexed_crediting;
        let offers_loans = outer_caps.offers_policy_loans;
        let allows_wd = outer_caps.allows_elective_withdrawals;

        let explicit_strat = block_ids
            .iter()
            .find_map(|bid| run_config.credited_rate_strategies.get(bid))
            .or_else(|| run_config.credited_rate_strategies.get(pid))
            .map(|spec| serde_json::to_string(spec).unwrap_or_else(|_| format!("{spec:?}")));
        let uses_scen_eq = is_multi_scenario
            && decl
                .as_ul()
                .and_then(|c| c.indexed_crediting.as_ref())
                .is_some_and(|ic| !ic.index_map.is_empty());

        let is_ul = family == AssumptionProductFamily::UniversalLife;
        let outer_overlays = AssumptionOverlayContext {
            credited_rate_override: run_config.credited_rate_override_decimal(),
            explicit_credited_rate_strategy: explicit_strat,
            default_credited_rate_strategy: None,
            mortality_multiplier: run_config.mortality_multiplier,
            lapse_scale: run_config.lapse_scale,
            uses_outer_scenario_equity: uses_scen_eq,
            projection_lapse_prevention: proj_overlay
                .as_ref()
                .filter(|_| is_ul)
                .and_then(|pa| pa.lapse_prevention.as_ref().map(|_| true)),
            projection_premium_strategy: proj_overlay
                .as_ref()
                .filter(|_| is_ul)
                .and_then(|pa| pa.premium_strategy.as_ref().map(|s| format!("{s:?}"))),
            projection_withdrawal_rate: proj_overlay
                .as_ref()
                .filter(|_| is_ul)
                .and_then(|pa| pa.withdrawal_rate),
            projection_loan_utilization_rate: proj_overlay
                .as_ref()
                .filter(|_| is_ul)
                .and_then(|pa| pa.loan_utilization_rate),
        };
        let outer_tier = if run_config.outer_loop_assumption_bundle.is_some() {
            AssumptionPrecedenceTier::RunConfigOverride
        } else {
            AssumptionPrecedenceTier::ProductDefaultBundle
        };
        audit_one(
            pid,
            block_ids,
            outer_bundle,
            po.bundle_ref
                .as_ref()
                .and_then(|r| r.source_path.as_deref()),
            outer_tier,
            &outer_caps,
            &outer_overlays,
            outer_coh,
            None,
        );

        let val_overlays = AssumptionOverlayContext::default();
        let cohort_prefix = format!("{pid}@");
        let matching_ul: Vec<(&String, &_)> = if run_config.inner_loop.is_some() {
            per_product
                .iter()
                .filter(|(k, _)| *k == pid || k.starts_with(&cohort_prefix))
                .collect()
        } else {
            Vec::new()
        };
        let had_ul = !matching_ul.is_empty();
        for (vkey, pb) in matching_ul {
            let v_coh = cohorts.get(vkey).map_or(val_coh, |c| &c.valuation);
            let v_blocks = cohorts
                .get(vkey)
                .map_or(block_ids, |c| c.block_ids.as_slice());
            for basis_cfg in &pb.declared {
                let Some(&bundle) = pb.basis_data.get(&basis_cfg.name) else {
                    continue;
                };
                let mut caps =
                    ProductAssumptionCapabilities::valuation_basis(family, &basis_cfg.name);
                caps.has_indexed_crediting = has_idx;
                caps.requires_earned_rate = basis_cfg
                    .recipe
                    .as_ref()
                    .is_some_and(|r| r.requires_earned_rate);
                caps.company_expense_included =
                    matches!(basis_cfg.company_expense(), CompanyExpense::Include);
                caps.is_guaranteed_floor_projection = matches!(
                    basis_cfg.projection_basis_resolved(),
                    InnerLoopBasis::Guaranteed
                );
                let tier = if run_config.basis_overrides.contains_key(&basis_cfg.name) {
                    AssumptionPrecedenceTier::BasisOverrideBundle
                } else {
                    AssumptionPrecedenceTier::ProductDefaultBundle
                };
                let set = resolve_basis_set(
                    &basis_cfg.name,
                    &run_config.basis_overrides,
                    pb.valuation_bases,
                );
                let src_path = flexible_engine::manifest_inputs::resolved_bundle_ref_from_registry(
                    set,
                    run_config.projection_date,
                    assumption_registry,
                )
                .and_then(|r| r.source_path);
                audit_one(
                    vkey,
                    v_blocks,
                    bundle,
                    src_path.as_deref(),
                    tier,
                    &caps,
                    &val_overlays,
                    v_coh,
                    pb.discount_curves.constant.get(&basis_cfg.name),
                );
            }
        }
        if !had_ul && run_config.inner_loop.is_some() && allows_wd {
            for (basis_name, set) in &run_config.basis_overrides {
                if let Some(bundle) =
                    assumption_registry.resolve_bundle(set, run_config.projection_date)
                {
                    let mut caps =
                        ProductAssumptionCapabilities::valuation_basis(family, basis_name);
                    caps.allows_elective_withdrawals = true;
                    audit_one(
                        pid,
                        block_ids,
                        bundle,
                        None,
                        AssumptionPrecedenceTier::BasisOverrideBundle,
                        &caps,
                        &val_overlays,
                        val_coh,
                        None,
                    );
                }
            }
        }

        let audited_bases = decl.non_ul_audited_reserve_bases();
        if !audited_bases.is_empty() {
            let mut targets: Vec<(
                &str,
                &[flexible_engine::product_config::ValuationBasisConfig],
            )> = catalog
                .cohort_non_ul_bases
                .iter()
                .filter(|(k, _)| k.starts_with(&cohort_prefix))
                .map(|(k, v)| (k.as_str(), v.as_slice()))
                .collect();
            targets.sort_by_key(|(k, _)| *k);
            if targets.is_empty() {
                targets.push((pid.as_str(), decl.valuation_bases()));
            }
            for (vkey, vbs) in targets {
                let v_coh = cohorts.get(vkey).map_or(val_coh, |c| &c.valuation);
                let v_blocks = cohorts
                    .get(vkey)
                    .map_or(block_ids, |c| c.block_ids.as_slice());
                for &bname in audited_bases {
                    let Some(bcfg) = vbs.iter().find(|b| b.name == bname) else {
                        continue;
                    };
                    let Some(bundle) = assumption_registry
                        .resolve_bundle(bcfg.assumption_set_name(), run_config.projection_date)
                    else {
                        continue;
                    };
                    let mut caps = ProductAssumptionCapabilities::valuation_basis(family, bname);
                    caps.offers_policy_loans = offers_loans;
                    if bname == "dividend" {
                        caps.is_par_dividend_basis = true;
                        caps.is_formula_only_reserve = false;
                        caps.company_expense_included = true;
                    } else {
                        caps.is_formula_only_reserve = true;
                        caps.company_expense_included = false;
                    }
                    audit_one(
                        vkey,
                        v_blocks,
                        bundle,
                        None,
                        AssumptionPrecedenceTier::ProductDefaultBundle,
                        &caps,
                        &val_overlays,
                        v_coh,
                        None,
                    );
                }
            }
        }
    }

    if !conflict_errors.is_empty() {
        writer.validation_error(&format!(
            "assumption precedence validation failed:\n  {}",
            conflict_errors.join("\n  ")
        ));
        return Err(1);
    }

    if !report.coverage_gaps().is_empty() {
        writer.validation_error(&format!(
            "assumption preflight validation failed:\n  {}",
            report.format_preflight_errors().join("\n  ")
        ));
        return Err(1);
    }

    let unsupported = report.unsupported_records();
    if !unsupported.is_empty() {
        let research_permitted = run_config.research_exception.as_ref().is_some_and(|exc| {
            exc.validate().is_ok()
                && exc.allow_unsupported_assumptions
                && exc.covers_control("ASM-03")
        });
        if !research_permitted {
            writer.validation_error(&format!(
                "assumption preflight validation failed:\n  {}",
                report.format_preflight_errors().join("\n  ")
            ));
            return Err(1);
        }
        let warnings = report.format_preflight_errors();
        for w in &warnings {
            tracing::warn!("{w}");
            writer.phase("loading_data", &format!("research_exception (ASM-03): {w}"));
        }
        return Ok(AssumptionPreflightOutcome {
            report,
            unsupported_warnings: warnings,
        });
    }

    Ok(AssumptionPreflightOutcome {
        report,
        unsupported_warnings: Vec::new(),
    })
}

/// Reconcile pre-march assumption disposition provenance against post-march
/// runtime diagnostics (`ASM-02`, `REQ-202`).
pub(crate) fn reconcile_post_march_assumptions(
    report: &mut AssumptionDispositionReport,
    rollup: &DiagnosticRollup,
) {
    for cat in [
        "AssumptionsMissing",
        "CreditedRateStrategyMissing",
        "AssumptionOutOfRange",
        "ReserveCalculationFailed",
    ] {
        let Some(sum) = rollup.categories.get(cat) else {
            continue;
        };
        let errs = sum.error_count + sum.critical_count;
        if errs == 0 {
            continue;
        }
        let ex = sum.first_example.as_deref().unwrap_or("runtime failure");
        if cat == "ReserveCalculationFailed" {
            let low = ex.to_ascii_lowercase();
            if !low.contains("curve") && !low.contains("table") && !low.contains("assumption") {
                continue;
            }
        }
        report
            .runtime_substitutions
            .push(format!("{cat} × {errs} (first: {ex})"));
    }
    report.reconciled_post_march = true;
}
