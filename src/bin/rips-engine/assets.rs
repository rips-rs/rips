//! Asset model, credited rate strategy, and credit spread builders.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use actuarial_math::interest::{
    FitOpts, NelsonSiegel, NelsonSiegelSvensson, SmithWilsonConfig, SpotCurve, fit_smith_wilson,
};
use insurance_core::alm::{
    BlockProduct, BondPortfolioAssetModel, CreditSpreadTable, CreditedRateStrategy,
    CreditedRateStrategySpec, DeclaredSchedule, DynamicStrategyConfig, GradedCreditSpreads,
    GradingMethod, LEGACY_THRESHOLD_LABEL, NewMoneyProductConfig, NewMoneyStrategy,
    PriorMonthEarned, ReinvestmentConfig, SimpleAssetModel,
};

use rips::engine::{ProgressWriter, RunConfig};

use super::affinity::AffinityGroup;

// ── Asset model builder ──────────────────────────────────────────

/// Build one affinity group's bond-portfolio model: credit spreads, then the
/// group's resolved reinvestment strategy (override → default → none = legacy
/// fixed-threshold reinvestment). Concrete return type so wiring is
/// unit-testable (reinvest-config REQ-020/021).
pub(crate) fn build_bond_model(
    product_key: &str,
    credit_spreads: &Option<GradedCreditSpreads>,
    reinvestment: Option<&ReinvestmentConfig>,
) -> BondPortfolioAssetModel {
    let mut m = BondPortfolioAssetModel::new();
    if let Some(spreads) = credit_spreads {
        m = m.with_credit_spreads(spreads.clone());
    }
    if let Some(cfg) = reinvestment {
        if let Some(strategy) = cfg.resolve_for(product_key) {
            m = m.with_strategy(strategy.clone());
        }
        // Asset-class registry for class-dimensioned buckets
        // (reinvest-asset-classes R2, REQ-112 wiring).
        if !cfg.asset_classes.is_empty() {
            m = m.with_asset_classes(cfg.asset_classes.clone());
            // Purchase-time PHNY thresholds (reinvest-scenario-yields R3).
            m = m.with_phny_thresholds(cfg.phny.clone().unwrap_or_default());
        }
        // Market-value forced sales (reinvest-liquidation R5, REQ-402).
        if let Some(liq) = &cfg.liquidation {
            m = m.with_liquidation(liq.clone());
        }
        // Dynamic allocation strategy (reinvest-dynamic-strategy R6, REQ-510):
        // scenario-state rules + liability-duration targeting steer where new
        // money goes. Absent ⇒ static ladder, byte-identical (NFR-001).
        if let Some(dynamic) = &cfg.dynamic {
            m = m.with_dynamic(dynamic.clone());
        }
    }
    m
}

pub(crate) fn build_asset_models(
    groups: &[AffinityGroup],
    use_bonds: bool,
    credit_spreads: Option<GradedCreditSpreads>,
    reinvestment: Option<&ReinvestmentConfig>,
) -> HashMap<String, Box<dyn insurance_core::alm::AssetModel>> {
    let mut models: HashMap<String, Box<dyn insurance_core::alm::AssetModel>> = HashMap::new();
    for g in groups {
        if models.contains_key(&g.block_id) {
            continue;
        }
        let block_id = g.block_id.clone();
        let model: Box<dyn insurance_core::alm::AssetModel> = if use_bonds {
            Box::new(build_bond_model(&block_id, &credit_spreads, reinvestment))
        } else {
            Box::new(SimpleAssetModel)
        };
        models.insert(block_id, model);
    }
    models
}

/// Pre-flight check of the run config's `reinvestment` section, shared by the
/// single-projection and scenario-sweep paths (reinvest-config REQ-011/012).
/// `Ok(())` when the section is absent. Configuring reinvestment without the
/// bond-portfolio asset model is an error, not a silent no-op.
pub(crate) fn check_reinvestment_config(
    reinvestment: Option<&ReinvestmentConfig>,
    use_bonds: bool,
) -> anyhow::Result<()> {
    let Some(cfg) = reinvestment else {
        return Ok(());
    };
    if !use_bonds {
        anyhow::bail!(
            "reinvestment config requires the bond-portfolio asset model \
             (set asset_model = \"bond_portfolio\")"
        );
    }
    cfg.validate()
        .map_err(|errors| anyhow::anyhow!("invalid reinvestment config: {}", errors.join("; ")))
}

/// Resolved reinvestment-strategy label per affinity group for audit
/// surfacing (reinvest-config REQ-030/031): `product_key` → `mode_label()`,
/// with unresolved groups recorded as [`LEGACY_THRESHOLD_LABEL`]. Empty on
/// non-bond-portfolio runs (no reinvestment concept to record). Takes the
/// group keys (not `&[AffinityGroup]`) so it is unit-testable without
/// constructing full products.
pub(crate) fn reinvestment_mode_labels(
    product_keys: impl IntoIterator<Item = String>,
    use_bonds: bool,
    reinvestment: Option<&ReinvestmentConfig>,
) -> BTreeMap<String, String> {
    if !use_bonds {
        return BTreeMap::new();
    }
    product_keys
        .into_iter()
        .map(|product_key| {
            let label = reinvestment
                .and_then(|cfg| {
                    cfg.resolve_for(&product_key).map(|s| {
                        let mut label = s.mode_label_with_classes(&cfg.asset_classes);
                        // Forced-sale annotation (reinvest-liquidation R5,
                        // REQ-450); unconfigured labels byte-stable.
                        if let Some(liq) = &cfg.liquidation {
                            label.push_str(&format!(", sale={}", liq.priority.as_str()));
                        }
                        // Dynamic-strategy annotation (reinvest-dynamic-strategy
                        // R6, REQ-541): `, dynamic=<n>rules` / `+dur` / `=dur`.
                        // Unconfigured labels byte-stable with R5.
                        if let Some(dyn_cfg) = &cfg.dynamic {
                            label.push_str(&dynamic_label_suffix(dyn_cfg));
                        }
                        label
                    })
                })
                .unwrap_or_else(|| LEGACY_THRESHOLD_LABEL.to_string());
            (product_key, label)
        })
        .collect()
}

/// Audit-label suffix for a dynamic allocation config (reinvest-dynamic-strategy
/// R6, REQ-541). `, dynamic=<n>rules` when only scenario rules are configured,
/// `+dur` appended when liability-duration targeting is also present, and
/// `, dynamic=dur` when duration targeting is configured without any rules.
pub(crate) fn dynamic_label_suffix(cfg: &DynamicStrategyConfig) -> String {
    let n = cfg.rules.len();
    let has_dur = cfg.duration_targeting.is_some();
    // stochastic-liability-duration (REQ-308): `+sdur` when the targeted
    // duration is the stochastic mean; labels without the block byte-stable.
    let stochastic = cfg
        .duration_targeting
        .as_ref()
        .and_then(|dt| dt.stochastic.as_ref());
    let sdur = if stochastic.is_some() { "+sdur" } else { "" };
    // stochastic-effective-duration (REQ-436): `+edur` inside the `+sdur`
    // segment when the par-shift effective leg is on. The shift size lives in
    // the manifest, not here — the label says which statistics a run reports,
    // not how they were parameterised.
    let edur = if stochastic.is_some_and(|s| s.effective.is_some()) {
        "+edur"
    } else {
        ""
    };
    // key-rate-duration: `+krd` when the per-tenor vector is on.
    let krd = if stochastic.is_some_and(|s| s.key_rate.is_some()) {
        "+krd"
    } else {
        ""
    };
    let sdur = format!("{sdur}{edur}{krd}");
    let has_krd_opt = cfg.krd_immunization.is_some();
    match (n, has_dur, has_krd_opt) {
        (0, true, _) => format!(", dynamic=dur{sdur}"),
        (n, true, _) => format!(", dynamic={n}rules+dur{sdur}"),
        (0, false, true) => ", dynamic=krd_opt".to_string(),
        (n, false, true) => format!(", dynamic={n}rules+krd_opt"),
        (n, false, false) => format!(", dynamic={n}rules"),
    }
}

/// Override keys in the `reinvestment` section that match no affinity group
/// in this run — surfaced as warnings, not errors (a run-set config may
/// legitimately cover more products than one run loads). Sorted for
/// deterministic output (reinvest-config design §5).
pub(crate) fn unknown_reinvestment_override_keys(
    product_keys: impl IntoIterator<Item = String>,
    reinvestment: Option<&ReinvestmentConfig>,
) -> Vec<String> {
    let Some(cfg) = reinvestment else {
        return Vec::new();
    };
    let group_keys: std::collections::HashSet<String> = product_keys.into_iter().collect();
    let mut unknown: Vec<String> = cfg
        .overrides
        .keys()
        .filter(|k| !group_keys.contains(*k))
        .cloned()
        .collect();
    unknown.sort();
    unknown
}

/// Parse a purchase-time PHNY diagnostic message back into a (key, summary)
/// pair for the manifest's `phny_flags` map (reinvest-scenario-yields
/// REQ-222). Stable message shape, produced by the ALM month-end drain:
/// `purchase-time PHNY[<key>]: <summary> — AG 53 review threshold`.
pub(crate) fn parse_purchase_phny(message: &str) -> Option<(String, String)> {
    let rest = message.strip_prefix("purchase-time PHNY[")?;
    let (key, rest) = rest.split_once("]: ")?;
    let summary = rest.strip_suffix(" — AG 53 review threshold")?;
    Some((key.to_string(), summary.to_string()))
}

/// Merge purchase-time PHNY diagnostics into the manifest flags map
/// (reinvest-scenario-yields REQ-222). Multi-scenario form: the same key
/// collapses to one entry when every scenario's summary agrees; disagreeing
/// summaries get an `s<idx>:` prefix per scenario. The single-projection
/// path passes one pseudo-scenario.
pub(crate) fn merge_purchase_phny_flags(
    flags: &mut BTreeMap<String, String>,
    per_scenario: &[(u32, &[insurance_core::diagnostics::Diagnostic])],
) {
    use insurance_core::diagnostics::DiagnosticCategory;
    let mut seen: BTreeMap<String, Vec<(u32, String)>> = BTreeMap::new();
    for (idx, diags) in per_scenario {
        for d in diags
            .iter()
            .filter(|d| d.category == DiagnosticCategory::PhnyReviewThreshold)
        {
            if let Some((key, summary)) = parse_purchase_phny(&d.message) {
                seen.entry(key).or_default().push((*idx, summary));
            }
        }
    }
    for (key, values) in seen {
        if values.iter().all(|(_, v)| v == &values[0].1) {
            flags.insert(key, values[0].1.clone());
        } else {
            for (idx, v) in values {
                flags.insert(format!("s{idx}:{key}"), v);
            }
        }
    }
}

/// One side of a NAER-consistency divergence (reinvest-scenario-yields R3,
/// REQ-230/231): a basis's `EarnedRateSpec::Naer` charge vs the
/// allocation-weighted class charge of the reinvestment mix. Warn-only.
pub(crate) struct NaerDivergence {
    pub basis: String,
    pub side: &'static str,
    pub naer_value: f64,
    pub weighted_class_value: f64,
    pub tolerance: f64,
}

impl NaerDivergence {
    pub(crate) fn warning_message(&self) -> String {
        format!(
            "Warning: NAER consistency — basis '{}' {} {:.4} vs \
             allocation-weighted class value {:.4} (tolerance {:.4}); \
             the reserve-side NAER assumption diverges from the outer-loop \
             reinvestment mix",
            self.basis, self.side, self.naer_value, self.weighted_class_value, self.tolerance
        )
    }
}

/// Compare each NAER basis's charges against the allocation-weighted class
/// charges of one resolved strategy (weights renormalized over classed
/// buckets). No classed buckets ⇒ no comparisons. Strictly `>` tolerance.
pub(crate) fn check_naer_consistency(
    strategy: &insurance_core::alm::ReinvestmentStrategy,
    asset_classes: &BTreeMap<String, insurance_core::alm::AssetClassSpec>,
    naer_bases: &[(String, f64, f64)],
    tolerance: f64,
) -> Vec<NaerDivergence> {
    let classed: Vec<(f64, &insurance_core::alm::AssetClassSpec)> = strategy
        .allocation
        .iter()
        .filter_map(|b| {
            b.class
                .as_deref()
                .and_then(|c| asset_classes.get(c))
                .map(|s| (b.weight, s))
        })
        .collect();
    let total_w: f64 = classed.iter().map(|(w, _)| w).sum();
    if classed.is_empty() || total_w <= 0.0 {
        return Vec::new();
    }
    let weighted_default: f64 = classed
        .iter()
        .map(|(w, s)| w / total_w * s.default_charge())
        .sum();
    let weighted_expense: f64 = classed
        .iter()
        .map(|(w, s)| w / total_w * s.investment_expense)
        .sum();
    let mut out = Vec::new();
    for (basis, naer_default, naer_expense) in naer_bases {
        // Note: `expense_charge` here names `EarnedRateSpec::Naer::expense_charge`
        // (AG 53 asset-side investment expense in assumption bundles, pinned by
        // `engine_naer_consistency_warning_surfaces`), NOT `[alm.accounts] block_overhead`.
        for (side, naer_value, weighted) in [
            ("default_charge", *naer_default, weighted_default),
            ("expense_charge", *naer_expense, weighted_expense),
        ] {
            if (naer_value - weighted).abs() > tolerance {
                out.push(NaerDivergence {
                    basis: basis.clone(),
                    side,
                    naer_value,
                    weighted_class_value: weighted,
                    tolerance,
                });
            }
        }
    }
    out
}

// ── Strategy builder ─────────────────────────────────────────────

/// Build per-block credited-rate strategies, keyed by BLOCK id.
///
/// Default crediting is `PriorMonthEarned` (credit last month's asset earned
/// rate). When `credited_rate_override` is set, every block instead uses a
/// `DeclaredSchedule` pinned to that single rate (its out-of-range fallback
/// repeats the only entry), so the override holds for ALL months — month 0
/// already comes from `AlmRunConfig.seed_credited_rate`. Without this the
/// override only reached month 0 and was washed out by `PriorMonthEarned` from
/// month 1 (issue #98). NOTE: this only affects policies whose interest is
/// credited from the declared rate; bucketed (IUL fund-bucket) policies credit
/// from their own bucket rates and are unaffected — see #98.
///
/// Precedence per product: an explicit per-product `CreditedRateStrategySpec`
/// (from `RunConfig.credited_rate_strategies`) wins; else the global
/// `credited_rate_override` (a pinned `DeclaredSchedule`); else the default
/// `PriorMonthEarned`.
///
/// **A fixed annuity's block must state one** (spec/fixed-annuity T-303,
/// ruled 2026-11-12). After the guarantee period its whole crediting is the
/// block's rate, so a block holding one with neither a per-block spec nor the
/// global override is refused, naming the block and the product, rather than
/// renewing silently at `PriorMonthEarned`.
pub(crate) fn build_strategies(
    groups: &[AffinityGroup],
    credited_rate_override: Option<f64>,
    strategies: &HashMap<String, CreditedRateStrategySpec>,
) -> anyhow::Result<HashMap<String, Box<dyn CreditedRateStrategy>>> {
    let mut built: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
    for g in groups {
        // Validate every fixed annuity group even if its block already has a
        // strategy entry (a mixed block could list another product first).
        if !strategies.contains_key(&g.block_id)
            && credited_rate_override.is_none()
            && let BlockProduct::DeferredAnnuity(d) = &g.product
            && d.template.as_fixed().is_some()
        {
            return Err(anyhow::anyhow!(
                "block '{}' holds fixed annuity '{}' but has no \
                 credited-rate strategy: add \
                 credited_rate_strategies.{} to the run config \
                 (the rate it renews at after the guarantee period)",
                g.block_id,
                d.product_code,
                g.block_id
            ));
        }
        if built.contains_key(&g.block_id) {
            continue;
        }
        let block_id = g.block_id.clone();
        let strategy: Box<dyn CreditedRateStrategy> = if let Some(spec) = strategies.get(&block_id)
        {
            spec.build()
        } else {
            match credited_rate_override {
                Some(rate) => Box::new(DeclaredSchedule { rates: vec![rate] }),
                None => Box::new(PriorMonthEarned),
            }
        };
        built.insert(block_id, strategy);
    }
    Ok(built)
}

/// Build new-money crediting strategies, keyed by BLOCK id, materializing each
/// configured block's `NewMoneyProductConfig`. Blocks without an entry are
/// absent (no new-money crediting).
pub(crate) fn build_new_money_strategies(
    groups: &[AffinityGroup],
    new_money: &HashMap<String, NewMoneyProductConfig>,
) -> HashMap<String, NewMoneyStrategy> {
    let mut built = HashMap::new();
    for g in groups {
        if built.contains_key(&g.block_id) {
            continue;
        }
        if let Some(cfg) = new_money.get(&g.block_id) {
            built.insert(g.block_id.clone(), cfg.build());
        }
    }
    built
}

// ── Credit spread loading ────────────────────────────────────────

pub(crate) fn load_credit_spreads(
    run_config: &RunConfig,
    data_dir: &Path,
    writer: &ProgressWriter,
    recorded_inputs: &mut crate::replay::RecordedInputDependencies,
) -> anyhow::Result<Option<GradedCreditSpreads>> {
    let current_path = run_config
        .credit_spread_file
        .as_ref()
        .map(|p| crate::util::resolve_relative(data_dir, p));

    let Some(current_path) = current_path else {
        if run_config.credit_spread_ultimate_file.is_some() {
            anyhow::bail!(
                "credit_spread_ultimate_file requires credit_spread_file to be configured"
            );
        }
        return Ok(None);
    };

    let current_bytes = std::fs::read(&current_path).map_err(|e| {
        anyhow::anyhow!(
            "Failed to read credit_spread_file {}: {e}",
            current_path.display()
        )
    })?;
    let current = CreditSpreadTable::from_csv_bytes(&current_bytes).map_err(|e| {
        anyhow::anyhow!(
            "Failed to load credit_spread_file {}: {e}",
            current_path.display()
        )
    })?;
    recorded_inputs.record_bytes(
        "credit_spread_file",
        actuarial_math::common::ArtifactRole::MarketData,
        &["credit_spread_file"],
        "credit_spread_file",
        current_path.clone(),
        current_bytes,
        "content-addressed copy for credit_spread_file",
    );
    writer.phase(
        "loading_data",
        &format!(
            "Loaded {} credit spread curves from {:?}",
            current.curve_count(),
            current_path.file_name().unwrap_or_default()
        ),
    );

    // Check for ultimate spreads
    let ultimate_path = run_config
        .credit_spread_ultimate_file
        .as_ref()
        .map(|p| crate::util::resolve_relative(data_dir, p));

    if let Some(ult_path) = ultimate_path {
        let ult_bytes = std::fs::read(&ult_path).map_err(|e| {
            anyhow::anyhow!(
                "Failed to read credit_spread_ultimate_file {}: {e}",
                ult_path.display()
            )
        })?;
        let ultimate = CreditSpreadTable::from_csv_bytes(&ult_bytes).map_err(|e| {
            anyhow::anyhow!(
                "Failed to load credit_spread_ultimate_file {}: {e}",
                ult_path.display()
            )
        })?;
        recorded_inputs.record_bytes(
            "credit_spread_ultimate_file",
            actuarial_math::common::ArtifactRole::MarketData,
            &["credit_spread_ultimate_file"],
            "credit_spread_ultimate_file",
            ult_path,
            ult_bytes,
            "content-addressed copy for credit_spread_ultimate_file",
        );
        let grading = GradingMethod::Linear {
            grading_months: run_config.credit_spread_grading_months,
        };
        writer.phase(
            "loading_data",
            &format!(
                "Graded spreads: current → ultimate over {} months",
                run_config.credit_spread_grading_months
            ),
        );
        Ok(Some(GradedCreditSpreads::new(current, ultimate, grading)))
    } else {
        // Current only, no grading
        let flat_ultimate = current.clone();
        Ok(Some(GradedCreditSpreads::new(
            current,
            flat_ultimate,
            GradingMethod::Linear { grading_months: 0 },
        )))
    }
}

// ── Spot-rate curve loading (spot-rate-discount Mode 1b: ConstantCurveFile) ──

/// Load a spot-rate curve from a two-column CSV (`tenor_months,spot_rate`).
///
/// The header row (any row whose first column does not parse as an integer) is
/// skipped, as are blank and `#`-comment lines. `path` is resolved relative to
/// `data_dir` unless absolute. Spot rates are annual-effective decimals
/// (e.g. `0.0425`). Returns the parsed [`SpotCurve`] or a human-readable error.
pub(crate) fn load_spot_curve_file(path: &str, data_dir: &Path) -> anyhow::Result<SpotCurve> {
    let resolved = crate::util::resolve_relative(data_dir, path);
    let bytes = std::fs::read(&resolved)
        .map_err(|e| anyhow::anyhow!("cannot read spot curve file {resolved:?}: {e}"))?;
    load_spot_curve_from_bytes(&resolved, &bytes)
}

pub(crate) fn load_spot_curve_from_bytes(
    resolved: &Path,
    bytes: &[u8],
) -> anyhow::Result<SpotCurve> {
    let content = std::str::from_utf8(bytes)
        .map_err(|e| anyhow::anyhow!("cannot read spot curve file {resolved:?}: {e}"))?;

    let mut nodes: Vec<(u32, f64)> = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut cols = line.split(',');
        let tenor_raw = cols.next().unwrap_or("").trim();
        let rate_raw = cols.next().unwrap_or("").trim();
        // Header / non-numeric first column → skip (lets the header row pass).
        let tenor: u32 = match tenor_raw.parse() {
            Ok(t) => t,
            Err(_) => continue,
        };
        let rate: f64 = rate_raw.parse().map_err(|_| {
            anyhow::anyhow!("spot curve file {resolved:?}: bad spot_rate {rate_raw:?}")
        })?;
        nodes.push((tenor, rate));
    }

    if nodes.is_empty() {
        return Err(anyhow::anyhow!(
            "spot curve file {resolved:?}: no data rows (expected `tenor_months,spot_rate`)"
        ));
    }
    Ok(SpotCurve::new(nodes))
}

// ── Curve-construction sources (esg-curve-construction S1) ──────────────

/// Standard sampling tenors (months) for NS/NSS curves: `1,3,6` plus an annual
/// grid out to 121 years (matches the projection-horizon omega).
fn ns_sample_tenors() -> Vec<u32> {
    let mut v = vec![1u32, 3, 6];
    let mut m = 12;
    while m <= 1452 {
        v.push(m);
        m += 12;
    }
    v
}

/// Resolve a `smith_wilson` discount source: read observed liquid nodes from the
/// two-column CSV (same format as [`load_spot_curve_file`]) and extrapolate to
/// the UFR (esg-curve-construction S1, REQ-002/020).
pub(crate) fn load_smith_wilson_curve(
    curve_file: &str,
    data_dir: &Path,
    ufr: f64,
    last_liquid_point_months: u32,
    convergence_period_months: u32,
    alpha: Option<f64>,
) -> anyhow::Result<SpotCurve> {
    let resolved = crate::util::resolve_relative(data_dir, curve_file);
    let bytes = std::fs::read(&resolved)
        .map_err(|e| anyhow::anyhow!("cannot read spot curve file {resolved:?}: {e}"))?;
    load_smith_wilson_curve_from_bytes(
        &resolved,
        &bytes,
        ufr,
        last_liquid_point_months,
        convergence_period_months,
        alpha,
    )
}

pub(crate) fn load_smith_wilson_curve_from_bytes(
    resolved: &Path,
    bytes: &[u8],
    ufr: f64,
    last_liquid_point_months: u32,
    convergence_period_months: u32,
    alpha: Option<f64>,
) -> anyhow::Result<SpotCurve> {
    let observed = load_spot_curve_from_bytes(resolved, bytes)?;
    let cfg = SmithWilsonConfig {
        ufr,
        last_liquid_point_months,
        convergence_period_months,
        alpha,
    };
    Ok(fit_smith_wilson(observed.nodes(), &cfg)
        .map_err(|e| anyhow::anyhow!("smith_wilson discount source: {e}"))?
        .into_spot_curve())
}

/// Resolve a `nelson_siegel` / `nelson_siegel_svensson` discount source: read
/// observed nodes and fit a parametric curve, sampled at the standard tenor set
/// (esg-curve-construction S1, REQ-012/013/020).
pub(crate) fn load_nelson_siegel_curve(
    curve_file: &str,
    data_dir: &Path,
    svensson: bool,
) -> anyhow::Result<SpotCurve> {
    let resolved = crate::util::resolve_relative(data_dir, curve_file);
    let bytes = std::fs::read(&resolved)
        .map_err(|e| anyhow::anyhow!("cannot read spot curve file {resolved:?}: {e}"))?;
    load_nelson_siegel_curve_from_bytes(&resolved, &bytes, svensson)
}

pub(crate) fn load_nelson_siegel_curve_from_bytes(
    resolved: &Path,
    bytes: &[u8],
    svensson: bool,
) -> anyhow::Result<SpotCurve> {
    let observed = load_spot_curve_from_bytes(resolved, bytes)?;
    let tenors = ns_sample_tenors();
    let curve = if svensson {
        NelsonSiegelSvensson::fit(observed.nodes(), FitOpts::default()).to_spot_curve(&tenors)
    } else {
        NelsonSiegel::fit(observed.nodes(), FitOpts::default()).to_spot_curve(&tenors)
    };
    Ok(curve)
}

// ── Per-valuation-step curves (spot-rate-discount Mode 2: CurvesPerStep) ──

/// Load per-valuation-step spot curves from a three-column CSV
/// (`valuation_month,tenor_months,spot_rate`), grouped into one [`SpotCurve`]
/// per distinct `valuation_month` (the ALM month at which the inner-loop
/// valuation fires). Header / blank / `#`-comment lines are skipped; `path` is
/// resolved relative to `data_dir` unless absolute.
#[cfg(test)]
pub(crate) fn load_curves_per_step_file(
    path: &str,
    data_dir: &Path,
) -> anyhow::Result<HashMap<u32, SpotCurve>> {
    let resolved = crate::util::resolve_relative(data_dir, path);
    let bytes = std::fs::read(&resolved)
        .map_err(|e| anyhow::anyhow!("cannot read curves-per-step file {resolved:?}: {e}"))?;
    load_curves_per_step_from_bytes(&resolved, &bytes)
}

pub(crate) fn load_curves_per_step_from_bytes(
    resolved: &Path,
    bytes: &[u8],
) -> anyhow::Result<HashMap<u32, SpotCurve>> {
    let content = std::str::from_utf8(bytes)
        .map_err(|e| anyhow::anyhow!("cannot read curves-per-step file {resolved:?}: {e}"))?;

    // Accumulate nodes per valuation_month, preserving file order within a group.
    let mut by_step: HashMap<u32, Vec<(u32, f64)>> = HashMap::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut cols = line.split(',');
        let vm_raw = cols.next().unwrap_or("").trim();
        let tenor_raw = cols.next().unwrap_or("").trim();
        let rate_raw = cols.next().unwrap_or("").trim();
        // Header / non-numeric first column → skip.
        let valuation_month: u32 = match vm_raw.parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let tenor: u32 = tenor_raw.parse().map_err(|_| {
            anyhow::anyhow!("curves-per-step file {resolved:?}: bad tenor_months {tenor_raw:?}")
        })?;
        let rate: f64 = rate_raw.parse().map_err(|_| {
            anyhow::anyhow!("curves-per-step file {resolved:?}: bad spot_rate {rate_raw:?}")
        })?;
        by_step
            .entry(valuation_month)
            .or_default()
            .push((tenor, rate));
    }

    if by_step.is_empty() {
        return Err(anyhow::anyhow!(
            "curves-per-step file {resolved:?}: no data rows \
             (expected `valuation_month,tenor_months,spot_rate`)"
        ));
    }

    Ok(by_step
        .into_iter()
        .map(|(vm, nodes)| (vm, SpotCurve::new(nodes)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use insurance_core::alm::{CashTargetMethod, ReinvestmentStrategy};

    fn annuity_group(code: &str, section: &str) -> AffinityGroup {
        use actuarial_math::annuity::{
            DeferredAnnuityTemplate, FixedAnnuityTemplate, VaProductTemplate,
        };
        let section: actuarial_math::product::mappings::ProductSection =
            toml::from_str(section).unwrap();
        let template = if section.kind == "fixed_annuity" {
            DeferredAnnuityTemplate::Fixed(
                FixedAnnuityTemplate::from_section(code, &section)
                    .unwrap()
                    .unwrap(),
            )
        } else {
            DeferredAnnuityTemplate::Variable(Box::new(
                VaProductTemplate::from_section(code, &section)
                    .unwrap()
                    .unwrap(),
            ))
        };
        let key = crate::affinity::AffinityKey {
            product_id: code.to_string(),
            issue_age: 60,
            gender: "M".to_string(),
            risk_class: "NS".to_string(),
            db_option: None,
            valuation_cohort: None,
        };
        AffinityGroup {
            block_id: key.default_block_id(),
            product: BlockProduct::DeferredAnnuity(
                insurance_core::alm::DeferredAnnuityBlockProduct::new(
                    code.to_string(),
                    60,
                    template,
                    HashMap::new(),
                ),
            ),
            contracts: vec![],
            key,
        }
    }

    const MYGA: &str = r#"
kind = "fixed_annuity"
[params]
declared_rate = 0.0445
gmir = 0.0025
guarantee_years = 5
nonforfeiture_rate = 0.028
surrender_charge = [0.09, 0.08, 0.07, 0.06, 0.05]
"#;

    const VA: &str = r#"
kind = "variable_annuity"
[params]
me_rate = 0.012
surrender_charge = [0.07, 0.06]
[[params.investment_option]]
class = "Equity"
expense = 0.0065
return = 0.08
[params.allocation]
Equity = 1.0
"#;

    /// spec/fixed-annuity T-303 (ruled 2026-11-12): a fixed annuity's block
    /// with no credited-rate strategy is refused, naming the block and the
    /// product; a stated one, or the global override, is accepted, and every
    /// other block keeps the `PriorMonthEarned` default.
    #[test]
    fn a_fixed_annuity_block_must_state_its_credited_rate_strategy() {
        let groups = [annuity_group("MYGA_T", MYGA), annuity_group("VA_T", VA)];

        let err = match build_strategies(&groups, None, &HashMap::new()) {
            Err(e) => e,
            Ok(_) => panic!("an FA block with no strategy must be refused"),
        };
        assert!(
            err.to_string().contains("block 'MYGA_T'")
                && err.to_string().contains("fixed annuity 'MYGA_T'")
                && err.to_string().contains("credited_rate_strategies.MYGA_T"),
            "{err}"
        );

        let stated = HashMap::from([(
            "MYGA_T".to_string(),
            CreditedRateStrategySpec::DeclaredSchedule { rates: vec![0.03] },
        )]);
        let built = build_strategies(&groups, None, &stated).unwrap();
        assert_eq!(built.len(), 2, "the VA keeps its default");

        assert!(build_strategies(&groups, Some(0.03), &HashMap::new()).is_ok());
        assert!(build_strategies(&groups[1..], None, &HashMap::new()).is_ok());
    }

    fn reinvestment_config(
        default: Option<ReinvestmentStrategy>,
        overrides: &[(&str, ReinvestmentStrategy)],
    ) -> ReinvestmentConfig {
        ReinvestmentConfig {
            default,
            overrides: overrides
                .iter()
                .map(|(k, s)| (k.to_string(), s.clone()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn build_bond_model_without_config_keeps_legacy_threshold() {
        // NFR-001 structural check: no section → strategy stays None and the
        // legacy defaults are exactly BondPortfolioAssetModel::new()'s.
        let m = build_bond_model("ul_standard", &None, None);
        assert!(m.strategy.is_none());
        let fresh = BondPortfolioAssetModel::new();
        assert_eq!(m.reinvestment_threshold, fresh.reinvestment_threshold);
        assert_eq!(m.reinvestment_rating, fresh.reinvestment_rating);
        assert_eq!(m.reinvestment_asset_class, fresh.reinvestment_asset_class);
    }

    #[test]
    fn build_bond_model_applies_default_to_any_group() {
        let cfg = reinvestment_config(Some(ReinvestmentStrategy::standard()), &[]);
        for key in ["ul_standard", "gul_lifetime"] {
            let m = build_bond_model(key, &None, Some(&cfg));
            let strategy = m.strategy.expect("default should apply to every group");
            assert_eq!(strategy, ReinvestmentStrategy::standard());
            // with_strategy copies purchase quality onto the model.
            assert_eq!(m.reinvestment_rating, "2");
        }
    }

    #[test]
    fn build_bond_model_override_beats_default_for_its_group_only() {
        let cfg = reinvestment_config(
            Some(ReinvestmentStrategy::standard()),
            &[("gul_lifetime", ReinvestmentStrategy::conservative())],
        );
        let overridden = build_bond_model("gul_lifetime", &None, Some(&cfg));
        assert_eq!(
            overridden.strategy.unwrap().cash_target,
            CashTargetMethod::MonthsOfOutflow { months: 6.0 }
        );
        let defaulted = build_bond_model("ul_standard", &None, Some(&cfg));
        assert_eq!(
            defaulted.strategy.unwrap().cash_target,
            CashTargetMethod::MonthsOfOutflow { months: 3.0 }
        );
    }

    #[test]
    fn build_bond_model_overrides_only_leaves_other_groups_legacy() {
        let cfg = reinvestment_config(
            None,
            &[("gul_lifetime", ReinvestmentStrategy::conservative())],
        );
        assert!(
            build_bond_model("gul_lifetime", &None, Some(&cfg))
                .strategy
                .is_some()
        );
        assert!(
            build_bond_model("ul_standard", &None, Some(&cfg))
                .strategy
                .is_none()
        );
    }

    fn keys(ks: &[&str]) -> Vec<String> {
        ks.iter().map(|k| k.to_string()).collect()
    }

    // ── reinvest-dynamic-strategy R6 (REQ-510/541) ─────────────────────

    fn dyn_rule(name: &str) -> insurance_core::alm::AllocationRule {
        use insurance_core::alm::{Trigger, TriggerMetric, TriggerOp};
        insurance_core::alm::AllocationRule {
            name: name.to_string(),
            when: Trigger {
                metric: TriggerMetric::RateLevel,
                op: TriggerOp::Gt,
                threshold: 0.05,
            },
            allocation: Vec::new(),
        }
    }

    fn dyn_duration() -> insurance_core::alm::DurationTargeting {
        insurance_core::alm::DurationTargeting {
            statistic: Default::default(),
            band: 0.5,
            lengthen: Vec::new(),
            shorten: Vec::new(),
            stochastic: None,
        }
    }

    #[test]
    fn dynamic_label_suffix_covers_each_shape() {
        // rules only
        let cfg = DynamicStrategyConfig {
            rules: vec![dyn_rule("a"), dyn_rule("b")],
            duration_targeting: None,
            krd_immunization: None,
        };
        assert_eq!(dynamic_label_suffix(&cfg), ", dynamic=2rules");
        // rules + duration
        let cfg = DynamicStrategyConfig {
            rules: vec![dyn_rule("a")],
            duration_targeting: Some(dyn_duration()),
            krd_immunization: None,
        };
        assert_eq!(dynamic_label_suffix(&cfg), ", dynamic=1rules+dur");
        // duration only
        let cfg = DynamicStrategyConfig {
            rules: vec![],
            duration_targeting: Some(dyn_duration()),
            krd_immunization: None,
        };
        assert_eq!(dynamic_label_suffix(&cfg), ", dynamic=dur");
        // stochastic duration (REQ-308): `+sdur` both ways
        let mut dt = dyn_duration();
        dt.stochastic = Some(insurance_core::alm::StochasticDurationConfig {
            tolerance_years: 0.05,
            min_scenarios: 10,
            max_scenarios: 200,
            from_month: 12,
            effective: None,
            key_rate: None,
        });
        let cfg = DynamicStrategyConfig {
            rules: vec![],
            duration_targeting: Some(dt.clone()),
            krd_immunization: None,
        };
        assert_eq!(dynamic_label_suffix(&cfg), ", dynamic=dur+sdur");
        let cfg = DynamicStrategyConfig {
            rules: vec![dyn_rule("a")],
            duration_targeting: Some(dt),
            krd_immunization: None,
        };
        assert_eq!(dynamic_label_suffix(&cfg), ", dynamic=1rules+dur+sdur");

        // stochastic-effective-duration (REQ-436): `+edur` inside the `+sdur`
        // segment, both ways.
        let mut dt_eff = dyn_duration();
        dt_eff.stochastic = Some(insurance_core::alm::StochasticDurationConfig {
            tolerance_years: 0.05,
            min_scenarios: 10,
            max_scenarios: 200,
            from_month: 12,
            effective: Some(flexible_engine::duration_stats::EffectiveDurationConfig {
                par_shift_bp: 10.0,
            }),
            key_rate: None,
        });
        let cfg = DynamicStrategyConfig {
            rules: vec![],
            duration_targeting: Some(dt_eff.clone()),
            krd_immunization: None,
        };
        assert_eq!(dynamic_label_suffix(&cfg), ", dynamic=dur+sdur+edur");
        let cfg = DynamicStrategyConfig {
            rules: vec![dyn_rule("a")],
            duration_targeting: Some(dt_eff),
            krd_immunization: None,
        };
        assert_eq!(dynamic_label_suffix(&cfg), ", dynamic=1rules+dur+sdur+edur");

        // key-rate-duration: `+krd` inside the same segment, both ways.
        let mut dt_krd = dyn_duration();
        dt_krd.stochastic = Some(insurance_core::alm::StochasticDurationConfig {
            tolerance_years: 0.05,
            min_scenarios: 10,
            max_scenarios: 200,
            from_month: 12,
            effective: None,
            key_rate: Some(flexible_engine::duration_stats::KeyRateConfig::bump_and_revalue(10.0)),
        });
        let cfg = DynamicStrategyConfig {
            rules: vec![],
            duration_targeting: Some(dt_krd),
            krd_immunization: None,
        };
        assert_eq!(dynamic_label_suffix(&cfg), ", dynamic=dur+sdur+krd");

        // KRD reinvestment optimizer (`spec/krd-reinvestment-optimizer` REQ-404).
        let krd_opt = insurance_core::alm::KrdImmunizationConfig {
            candidates: vec![insurance_core::alm::KrdCandidate {
                tenor_months: 60,
                class: None,
                min_weight: None,
                max_weight: None,
            }],
            key_rate: None,
            yield_weight: 0.0,
            regularization: 1e-10,
            tenor_weights: BTreeMap::new(),
            max_rating_weights: BTreeMap::new(),
            max_class_weights: BTreeMap::new(),
            max_single_class_weight: None,
            min_liquid_weight: None,
            max_illiquid_weight: None,
            min_net_yield: None,
            max_krd_age_months: Some(12),
            allow_partial_coverage: false,
        };
        let cfg = DynamicStrategyConfig {
            rules: vec![],
            duration_targeting: None,
            krd_immunization: Some(krd_opt.clone()),
        };
        assert_eq!(dynamic_label_suffix(&cfg), ", dynamic=krd_opt");
        let cfg = DynamicStrategyConfig {
            rules: vec![dyn_rule("a")],
            duration_targeting: None,
            krd_immunization: Some(krd_opt),
        };
        assert_eq!(dynamic_label_suffix(&cfg), ", dynamic=1rules+krd_opt");
    }

    #[test]
    fn build_bond_model_threads_dynamic_and_label_surfaces() {
        let mut cfg = reinvestment_config(Some(ReinvestmentStrategy::standard()), &[]);
        cfg.dynamic = Some(DynamicStrategyConfig {
            rules: vec![dyn_rule("recession")],
            duration_targeting: Some(dyn_duration()),
            krd_immunization: None,
        });
        // Model carries the dynamic config (REQ-510 wiring).
        let m = build_bond_model("ul_standard", &None, Some(&cfg));
        assert!(m.dynamic.is_some());
        // Label surfaces the annotation (REQ-541).
        let labels = reinvestment_mode_labels(keys(&["ul_standard"]), true, Some(&cfg));
        assert!(
            labels["ul_standard"].ends_with(", dynamic=1rules+dur"),
            "got {}",
            labels["ul_standard"]
        );

        // No dynamic ⇒ label byte-stable with R5 (no suffix).
        let cfg_no_dyn = reinvestment_config(Some(ReinvestmentStrategy::standard()), &[]);
        let labels = reinvestment_mode_labels(keys(&["ul_standard"]), true, Some(&cfg_no_dyn));
        assert!(!labels["ul_standard"].contains("dynamic="));
        assert!(
            build_bond_model("ul_standard", &None, Some(&cfg_no_dyn))
                .dynamic
                .is_none()
        );
    }

    #[test]
    fn reinvestment_mode_labels_cover_resolved_and_legacy_groups() {
        let cfg = reinvestment_config(
            Some(ReinvestmentStrategy::standard()),
            &[("gul_lifetime", ReinvestmentStrategy::conservative())],
        );
        let labels =
            reinvestment_mode_labels(keys(&["ul_standard", "gul_lifetime"]), true, Some(&cfg));
        assert!(labels["ul_standard"].starts_with("months_of_outflow(3)"));
        assert!(labels["gul_lifetime"].starts_with("months_of_outflow(6)"));

        // Overrides-only: unmatched groups record the legacy label.
        let cfg = reinvestment_config(
            None,
            &[("gul_lifetime", ReinvestmentStrategy::conservative())],
        );
        let labels =
            reinvestment_mode_labels(keys(&["ul_standard", "gul_lifetime"]), true, Some(&cfg));
        assert_eq!(
            labels["ul_standard"],
            insurance_core::alm::LEGACY_THRESHOLD_LABEL
        );

        // No section: every bond group is legacy (REQ-031).
        let labels = reinvestment_mode_labels(keys(&["ul_standard"]), true, None);
        assert_eq!(
            labels["ul_standard"],
            insurance_core::alm::LEGACY_THRESHOLD_LABEL
        );

        // Simple asset model: no reinvestment concept, empty map.
        let labels = reinvestment_mode_labels(keys(&["ul_standard"]), false, None);
        assert!(labels.is_empty());
    }

    #[test]
    fn unknown_reinvestment_override_keys_sorted_and_scoped() {
        let cfg = reinvestment_config(
            None,
            &[
                ("zzz_product", ReinvestmentStrategy::standard()),
                ("gul_lifetime", ReinvestmentStrategy::standard()),
                ("aaa_product", ReinvestmentStrategy::standard()),
            ],
        );
        let unknown =
            unknown_reinvestment_override_keys(keys(&["gul_lifetime", "ul_standard"]), Some(&cfg));
        assert_eq!(unknown, vec!["aaa_product", "zzz_product"]);

        assert!(unknown_reinvestment_override_keys(keys(&["x"]), None).is_empty());
    }

    #[test]
    fn build_bond_model_attaches_asset_class_registry() {
        use insurance_core::alm::{AssetClassSpec, LiquidityTier, TenorSpread};
        let mut cfg = reinvestment_config(Some(ReinvestmentStrategy::standard()), &[]);
        cfg.asset_classes.insert(
            "direct_lending".to_string(),
            AssetClassSpec {
                rating: "3".to_string(),
                entry_spreads: vec![TenorSpread {
                    tenor_months: 60,
                    spread: 0.0225,
                }],
                p_default: 0.02,
                recovery: 0.55,
                investment_expense: 0.0035,
                equity_like: false,
                liquidity_tier: LiquidityTier::Restricted,
                spread_beta: 0.0,
                spread_floor: None,
                spread_cap: None,
                structure: Default::default(),
                pik: None,
            },
        );
        let m = build_bond_model("ul_standard", &None, Some(&cfg));
        assert!(m.asset_classes.contains_key("direct_lending"));

        // No registry in the config (R1 shape) or no config: empty registry.
        let r1 = reinvestment_config(Some(ReinvestmentStrategy::standard()), &[]);
        assert!(
            build_bond_model("ul_standard", &None, Some(&r1))
                .asset_classes
                .is_empty()
        );
        assert!(
            build_bond_model("ul_standard", &None, None)
                .asset_classes
                .is_empty()
        );
    }

    #[test]
    fn parse_and_merge_purchase_phny_flags() {
        use insurance_core::diagnostics::{
            Component, Diagnostic, DiagnosticCategory, DiagnosticContext, Severity,
        };
        fn diag(category: DiagnosticCategory, message: &str) -> Diagnostic {
            Diagnostic {
                severity: Severity::Warning,
                category,
                context: DiagnosticContext {
                    component: Some(Component::AlmAssetModel),
                    ..Default::default()
                },
                message: message.to_string(),
            }
        }
        let msg = "purchase-time PHNY[block_0/hot@60mo (month 2)]: net_spread 4% > 3% — AG 53 review threshold";
        assert_eq!(
            parse_purchase_phny(msg),
            Some((
                "block_0/hot@60mo (month 2)".to_string(),
                "net_spread 4% > 3%".to_string()
            ))
        );
        assert!(parse_purchase_phny("some other warning").is_none());

        // Agreeing scenarios collapse to one entry; disagreeing summaries
        // for the SAME key get the s<idx>: prefix; other categories ignored.
        let d_a = diag(DiagnosticCategory::PhnyReviewThreshold, msg);
        let d_b = diag(
            DiagnosticCategory::PhnyReviewThreshold,
            "purchase-time PHNY[block_0/hot@60mo (month 2)]: net_spread 5% > 3% — AG 53 review threshold",
        );
        let noise = diag(DiagnosticCategory::AssumptionOutOfRange, msg);

        let mut flags = BTreeMap::new();
        let s0 = vec![d_a.clone(), noise];
        let s1 = vec![d_a.clone()];
        merge_purchase_phny_flags(&mut flags, &[(0, s0.as_slice()), (1, s1.as_slice())]);
        assert_eq!(flags.len(), 1);
        assert_eq!(flags["block_0/hot@60mo (month 2)"], "net_spread 4% > 3%");

        let mut flags = BTreeMap::new();
        let s1b = vec![d_b];
        merge_purchase_phny_flags(&mut flags, &[(0, s0.as_slice()), (1, s1b.as_slice())]);
        assert_eq!(flags.len(), 2);
        assert_eq!(flags["s0:block_0/hot@60mo (month 2)"], "net_spread 4% > 3%");
        assert_eq!(flags["s1:block_0/hot@60mo (month 2)"], "net_spread 5% > 3%");
    }

    #[test]
    fn naer_consistency_weights_and_tolerance() {
        use insurance_core::alm::{AllocationBucket, AssetClassSpec, LiquidityTier, TenorSpread};
        fn class(p_default: f64, recovery: f64, expense: f64) -> AssetClassSpec {
            AssetClassSpec {
                rating: "3".to_string(),
                entry_spreads: vec![TenorSpread {
                    tenor_months: 60,
                    spread: 0.02,
                }],
                p_default,
                recovery,
                investment_expense: expense,
                equity_like: false,
                liquidity_tier: LiquidityTier::Restricted,
                spread_beta: 0.0,
                spread_floor: None,
                spread_cap: None,
                structure: Default::default(),
                pik: None,
            }
        }
        fn bucket(tenor: u32, weight: f64, class: Option<&str>) -> AllocationBucket {
            AllocationBucket {
                tenor_months: tenor,
                weight,
                label: None,
                class: class.map(|c| c.to_string()),
            }
        }
        let mut classes = BTreeMap::new();
        // default charges: a = 0.01×0.0 = 0.01? p_default 0.01, recovery 0 → 0.01
        classes.insert("a".to_string(), class(0.01, 0.0, 0.002));
        classes.insert("b".to_string(), class(0.03, 0.0, 0.006));
        let mut strategy = ReinvestmentStrategy::standard();
        // classed weights 0.2 (a) and 0.2 (b) renormalize to 0.5/0.5;
        // the 0.6 legacy bucket is excluded.
        strategy.allocation = vec![
            bucket(60, 0.2, Some("a")),
            bucket(120, 0.2, Some("b")),
            bucket(240, 0.6, None),
        ];
        // weighted default = 0.5×0.01 + 0.5×0.03 = 0.02
        // weighted expense = 0.5×0.002 + 0.5×0.006 = 0.004
        let naer_bases = vec![("be".to_string(), 0.0150, 0.0035)];
        // |0.015−0.02| = 0.005 > 0.0025 → default diverges;
        // |0.0035−0.004| = 0.0005 ≤ 0.0025 → expense fine.
        let d = check_naer_consistency(&strategy, &classes, &naer_bases, 0.0025);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].side, "default_charge");
        assert!((d[0].weighted_class_value - 0.02).abs() < 1e-12);

        // Strictly > tolerance: exactly-at-tolerance does not warn.
        let at = vec![("be".to_string(), 0.0175, 0.004)]; // default diff = 0.0025
        assert!(check_naer_consistency(&strategy, &classes, &at, 0.0025).is_empty());

        // No classed buckets ⇒ no comparisons.
        let legacy = ReinvestmentStrategy::standard();
        assert!(check_naer_consistency(&legacy, &classes, &naer_bases, 0.0025).is_empty());
    }

    #[test]
    fn check_reinvestment_config_gates_misconfig() {
        // Absent section: always fine.
        assert!(check_reinvestment_config(None, false).is_ok());
        assert!(check_reinvestment_config(None, true).is_ok());

        let valid = reinvestment_config(Some(ReinvestmentStrategy::standard()), &[]);
        // Section + bond portfolio: ok.
        assert!(check_reinvestment_config(Some(&valid), true).is_ok());
        // Section + simple asset model: hard error (REQ-012).
        let err = check_reinvestment_config(Some(&valid), false)
            .unwrap_err()
            .to_string();
        assert!(err.to_string().contains("bond_portfolio"), "got: {err}");

        // Section + bond portfolio but invalid content: validation messages.
        let mut bad_strategy = ReinvestmentStrategy::standard();
        bad_strategy.allocation[0].weight = 0.9; // sum != 1.0
        let bad = reinvestment_config(Some(bad_strategy), &[]);
        let err = check_reinvestment_config(Some(&bad), true)
            .unwrap_err()
            .to_string();
        assert!(
            err.to_string().contains("weights must sum to 1.0"),
            "got: {err}"
        );
    }

    #[test]
    fn load_spot_curve_file_parses_and_validates() {
        let dir = std::env::temp_dir().join(format!("rips_spot_curve_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Valid 2-column CSV with header -> sorted nodes.
        let ok = dir.join("curve.csv");
        std::fs::write(&ok, "tenor_months,spot_rate\n12,0.03\n60,0.04\n120,0.05\n").unwrap();
        let curve = load_spot_curve_file("curve.csv", &dir).expect("valid curve should load");
        assert_eq!(curve.nodes(), &[(12, 0.03), (60, 0.04), (120, 0.05)]);

        // Missing file -> error.
        assert!(load_spot_curve_file("nope.csv", &dir).is_err());

        // Header-only (no data rows) -> error.
        let empty = dir.join("empty.csv");
        std::fs::write(&empty, "tenor_months,spot_rate\n").unwrap();
        assert!(load_spot_curve_file("empty.csv", &dir).is_err());

        // Bad spot_rate -> error.
        let bad = dir.join("bad.csv");
        std::fs::write(&bad, "tenor_months,spot_rate\n12,not_a_number\n").unwrap();
        assert!(load_spot_curve_file("bad.csv", &dir).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_curves_per_step_file_groups_by_valuation_month() {
        let dir = std::env::temp_dir().join(format!("rips_per_step_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let ok = dir.join("steps.csv");
        std::fs::write(
            &ok,
            "valuation_month,tenor_months,spot_rate\n\
             0,12,0.030\n0,120,0.045\n\
             12,12,0.035\n12,120,0.050\n",
        )
        .unwrap();
        let map = load_curves_per_step_file("steps.csv", &dir).expect("valid file should load");
        assert_eq!(map.len(), 2);
        assert_eq!(map[&0].nodes(), &[(12, 0.030), (120, 0.045)]);
        assert_eq!(map[&12].nodes(), &[(12, 0.035), (120, 0.050)]);

        // Missing file -> error.
        assert!(load_curves_per_step_file("nope.csv", &dir).is_err());

        // Header-only -> error.
        let empty = dir.join("empty.csv");
        std::fs::write(&empty, "valuation_month,tenor_months,spot_rate\n").unwrap();
        assert!(load_curves_per_step_file("empty.csv", &dir).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_smith_wilson_curve_fits_and_extrapolates() {
        let dir = std::env::temp_dir().join(format!("rips_sw_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("liquid.csv");
        std::fs::write(
            &f,
            "tenor_months,spot_rate\n12,0.020\n60,0.030\n120,0.034\n240,0.036\n",
        )
        .unwrap();

        let curve =
            load_smith_wilson_curve("liquid.csv", &dir, 0.036, 240, 480, None).expect("SW load");
        // Reproduces an observed liquid node's ZCB price (exact-fit property).
        let want = (1.0 + 0.030_f64).powf(-60.0 / 12.0);
        assert!(
            (curve.discount_factor(60) - want).abs() < 1e-6,
            "DF(60) = {}",
            curve.discount_factor(60)
        );
        // Extrapolates well past the last observed node (240mo) up to the horizon.
        assert!(curve.nodes().iter().any(|&(t, _)| t > 240));

        // Missing file -> error.
        assert!(load_smith_wilson_curve("nope.csv", &dir, 0.036, 240, 480, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_nelson_siegel_curve_fits_observed_nodes() {
        let dir = std::env::temp_dir().join(format!("rips_ns_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("obs.csv");
        std::fs::write(
            &f,
            "tenor_months,spot_rate\n12,0.020\n36,0.027\n60,0.030\n120,0.034\n240,0.036\n",
        )
        .unwrap();

        for svensson in [false, true] {
            let curve = load_nelson_siegel_curve("obs.csv", &dir, svensson).expect("NS load");
            // Fitted curve is close to the observed level at a sampled tenor.
            assert!(
                (curve.discount_factor(120) - (1.0 + 0.034_f64).powf(-10.0)).abs() < 5e-3,
                "svensson={svensson}: DF(120) = {}",
                curve.discount_factor(120)
            );
            assert!(!curve.nodes().is_empty());
        }

        assert!(load_nelson_siegel_curve("nope.csv", &dir, false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_credit_spreads_propagates_missing_current_and_ultimate_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let writer = ProgressWriter::new();

        // Missing current credit_spread_file must error instead of returning None.
        let cfg = RunConfig {
            credit_spread_file: Some("missing_spreads.csv".to_string()),
            ..Default::default()
        };
        let mut rec = crate::replay::RecordedInputDependencies::default();
        assert!(load_credit_spreads(&cfg, dir.path(), &writer, &mut rec).is_err());

        // Ultimate file configured without current file must error.
        let cfg_ult_only = RunConfig {
            credit_spread_ultimate_file: Some("missing_ult.csv".to_string()),
            ..Default::default()
        };
        assert!(load_credit_spreads(&cfg_ult_only, dir.path(), &writer, &mut rec).is_err());

        // Valid current file + missing ultimate file must error rather than falling back flat.
        let curr_csv = dir.path().join("current.csv");
        std::fs::write(
            &curr_csv,
            "asset_class,naic_designation,tenor_months,spread_bps\nCorporate,1,12,50\nCorporate,1,60,80\n",
        )
        .unwrap();
        let cfg_bad_ult = RunConfig {
            credit_spread_file: Some("current.csv".to_string()),
            credit_spread_ultimate_file: Some("missing_ult.csv".to_string()),
            ..Default::default()
        };
        assert!(load_credit_spreads(&cfg_bad_ult, dir.path(), &writer, &mut rec).is_err());
    }
}
