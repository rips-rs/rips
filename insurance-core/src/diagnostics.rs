//! Unified diagnostic collector for the insurance projection system.
//!
//! Provides structured error and warning capture across engines (ALM
//! orchestrator, projection engine, accounting bridge). Uses the same
//! `Arc<Mutex<Vec<..>>>` pattern as `WarningCollector` so clones share
//! storage — critical for Rayon parallelism.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex};

// ============================================================================
// Severity
// ============================================================================

/// Severity level of a diagnostic event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Severity {
    Info,
    Warning,
    Error,
    Critical,
}

impl Severity {
    /// Static uppercase severity label matching `Display` without allocating.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warning => "WARN",
            Self::Error => "ERROR",
            Self::Critical => "CRITICAL",
        }
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// ============================================================================
// Component
// ============================================================================

/// System component that produced the diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Component {
    ProjectionEngine,
    AlmOrchestrator,
    AlmCreditedRate,
    AlmReserves,
    AlmAssetModel,
    AccountingBridge,
}

impl fmt::Display for Component {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProjectionEngine => write!(f, "ProjectionEngine"),
            Self::AlmOrchestrator => write!(f, "ALM:Orchestrator"),
            Self::AlmCreditedRate => write!(f, "ALM:CreditedRate"),
            Self::AlmReserves => write!(f, "ALM:Reserves"),
            Self::AlmAssetModel => write!(f, "ALM:AssetModel"),
            Self::AccountingBridge => write!(f, "AccountingBridge"),
        }
    }
}

// ============================================================================
// DiagnosticCategory
// ============================================================================

/// Category of diagnostic event.
///
/// Includes existing projection engine warning categories plus ALM-specific
/// categories for errors that were previously silently dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticCategory {
    // -- Projection engine categories (mirrors WarningCategory) --
    /// An assumption value fell outside the expected range.
    AssumptionOutOfRange,
    /// A calculation produced an unexpected result (NaN, Inf, negative premium).
    UnexpectedCalculationResult,
    /// A UL account value went negative and was clamped to zero.
    NegativeAccountValue,
    /// The projection was truncated before the expected horizon.
    ProjectionTruncated,
    /// A product cash flow category had no account mapping configured.
    UnmappedCashFlowCategory,

    // -- ALM-specific categories --
    /// Inner-loop config missing for a product key.
    MissingInnerLoopConfig,
    /// Product key not found in the product registry.
    MissingProductKey,
    /// `run_cycle` returned an error for a policy step.
    PolicyStepFailed,
    /// A policy left the books before the horizon, releasing the account value
    /// it still held (`spec/inforce-threshold` FR-3). Until 2026-09-17 two of
    /// the three departure rules were silent, which is why a policy could stop
    /// being counted with nobody the wiser.
    PolicyLeftTheBooks,
    /// Inner-loop reserve projection returned an error.
    ReserveCalculationFailed,
    /// A simplified GPU/IR reserve kernel was skipped or fell back to
    /// `FullEngine` or the `f64` CPU mirror (e.g. unmodeled mechanics,
    /// mixed-family block CTE, heterogeneous tables, or GPU runtime fallback)
    /// — kept distinct from true `ReserveCalculationFailed` errors (E13/E14).
    KernelFallback,
    /// Credited rate strategy not found for a block.
    CreditedRateStrategyMissing,
    /// Asset model not found for a block.
    AssetModelMissing,
    /// Required assumptions not found for a product key.
    AssumptionsMissing,
    /// Pre-run validation detected a fatal misconfiguration.
    ValidationFailed,
    /// A monitored signal (reserve, AV, earned rate, premium) moved more
    /// than the configured threshold between consecutive observations.
    DirectionChange,
    /// A No-Lapse-Guarantee test failed for a policy in this period
    /// (premium-funding shortfall, shadow-account negative balance, or
    /// CG-bucket exhaustion). Surfaced as a per-policy-per-month
    /// diagnostic so cross-run pattern fingerprinting can detect
    /// chronic failure hot-spots.
    NlgFailure,
    /// An IRC §7702 qualification test failed (CVAT cash-value
    /// limit exceeded, or GPT cumulative-premium limit exceeded).
    /// Diagnostic-only — the engine does not auto-correct.
    Tax7702Violation,
    /// A per-category rate threshold was exceeded at run completion.
    /// Recorded once per breached category at `Critical` severity by
    /// the engine's threshold-monitoring pass; surfaced as a banner
    /// on the run's diagnostics page in the Go server. Soft signal —
    /// the run does not fail.
    ThresholdExceeded,
    /// The lapse-prevention top-up was capped below the raw gap in a
    /// given policy-month. The cap (`max_annual_top_up / 12`) was
    /// insufficient to cover the full computed gap; the policy may still
    /// lapse because the capped top-up is insufficient (the lapse check
    /// is the sole termination authority — see impl-prsolve-008).
    ///
    /// Diagnostic payload includes: policy identifier, month, gap amount,
    /// cap amount, and shortfall (`gap - cap`).
    LapsePreventionCapBinding,
    /// The `SolveToMaturity` bisection solver hit the IRC §7702 GPT/CVAT
    /// premium cap without producing a projection where CV ≥ DB at maturity.
    /// This occurs for high-issue-age, high-charge, or low-credited-rate
    /// policies where the endowment target is mathematically unreachable
    /// within tax qualification.
    ///
    /// The solver falls back to `Level` (using the planned premium, even if
    /// zero). The run continues — this diagnostic is a soft warning, not an
    /// abort.
    ///
    /// Diagnostic payload includes: policy identifier, attempted upper bound
    /// (the §7702 cap), GPT/CVAT cap value, and the final CV-minus-DB
    /// residual at maturity under the cap premium.
    EndowmentNotAchievable,
    /// An AG 53 "Projected High Net Yield" review threshold was crossed by a
    /// configured reinvestment asset class (reinvest-asset-classes R2): net
    /// spread > 3% for non-equity-like classes, or all-in net yield > 7% for
    /// equity-like classes, evaluated at run setup against the month-0 base
    /// curve. A review trigger, never an error — the actuary may have
    /// documented rationale. Run-level (no block/month), so deliberately NOT
    /// in `persistable_category`; surfaced via progress warnings and the
    /// manifest's `phny_flags` map instead.
    PhnyReviewThreshold,
    /// A configured market-value forced sale executed (reinvest-liquidation
    /// R5). Info severity; block/month context; payload names the holding,
    /// par/book/proceeds, and the realized gain/(loss). Non-persistable —
    /// the sale_events audit record and the R4030 ledger line are the
    /// durable surfaces.
    ForcedSale,
    /// The sellable asset set + cash could not absorb a forced-sale
    /// shortfall (BMA unsellable constraint, R5 REQ-441). Warning; the run
    /// continues with negative cash — the projection shows the stress.
    LiquidationShortfall,
    /// The dynamic-allocation layer changed the effective purchase ladder
    /// for a block (reinvest-dynamic-strategy R6): default → rule:<name> →
    /// duration_lengthen / duration_shorten. Info; change-only (no monthly
    /// spam); non-persistable — the label + diagnostics are the audit
    /// surface.
    DynamicAllocationApplied,
    /// A best-estimate firing resolved the block liability duration under
    /// `[reinvestment.dynamic.duration_targeting.stochastic]`
    /// (stochastic-liability-duration REQ-307): the deterministic value, the
    /// stochastic mean / standard error / scenarios used / converged flag,
    /// and which of the two was written. Info; one per firing where the
    /// block is configured and a policy was eligible.
    StochasticDurationResolved,
    /// **stochastic-effective-duration PR-2 (REQ-419, REQ-420)** — the
    /// par-shift effective-duration leg was configured but refused for this
    /// firing: the best-estimate basis does not discount `derive_from_yield`
    /// (a shifted scenario would move the cash flows and not the discount
    /// factors), or its reserve is not linear in the cash flows (differencing
    /// a floored or selected reserve is not a derivative). Warning; one per
    /// firing. The Macaulay pass is unaffected either way.
    EffectiveDurationSkipped,
    /// **stochastic-effective-duration PR-3 (REQ-434)** — the par-shift
    /// effective duration for one firing, beside the Macaulay mean written
    /// back that month. Info; one per firing where the leg ran. A separate
    /// category from `StochasticDurationResolved` so that event stays
    /// byte-stable (REQ-435) and the two statistics keep separate provenance.
    ParShiftEffectiveDurationResolved,
    /// **key-rate-duration (REQ-523)** — the key-rate duration vector for one
    /// firing: one sensitivity per par tenor, decomposing the parallel
    /// statistic by where on the curve the exposure sits. Info; one per firing
    /// where the vector was computed.
    KeyRateDurationsResolved,
    /// **asset-effective-duration REQ-608a** — both duration gaps for one
    /// firing: liability minus asset under Macaulay and under par-shift
    /// effective, with the asset key-rate vector beside them. Info; one per
    /// firing where the liability effective block is configured. Shows the size
    /// of the `statistic` choice on a run that has not made it.
    DurationGapsResolved,
    /// An in-force value the model builds differs from the admin system's
    /// beyond tolerance (`spec/fixed-annuity` R-4: the MGSV and the cash
    /// surrender value). The model's value stands; the warning names the
    /// policy and both values.
    AdminValueMismatch,
    /// Multi-tenor dollar-KRD reinvestment optimization succeeded for a
    /// block-month (`spec/krd-reinvestment-optimizer` REQ-601). Info severity.
    KrdReinvestmentOptimized,
    /// Multi-tenor dollar-KRD reinvestment optimizer refused or failed and fell
    /// back to `rules > default` (`spec/krd-reinvestment-optimizer` REQ-601).
    /// Warning severity (folded into `RunManifest.degradation_counts`).
    KrdReinvestmentFallback,
    /// Multi-tenor dollar-KRD reinvestment optimizer consumed a discount-only
    /// VA `krd_profile` (`spec/krd-reinvestment-optimizer` REQ-504). Warning
    /// severity (one per block), disclosing fixed separate-account returns.
    KrdReinvestmentDiscountOnlyVa,
    /// End-of-run per-block summary of KRD reinvestment optimization
    /// (`spec/krd-reinvestment-optimizer` REQ-603). Info when zero fallbacks;
    /// Warning when fallbacks or multiple mid-run mode transitions occurred.
    KrdReinvestmentSummary,
    /// Dynamic VA hedge portfolio rebalanced at a firing month
    /// (`spec/va-dynamic-hedging` REQ-403). Info severity.
    HedgeRebalanced,
    /// Dynamic VA hedge rebalance halted, skipped, or fell back (missing/refused
    /// VA Greeks, missing outer equity return, flat curve, or non-VA block;
    /// `spec/va-dynamic-hedging` REQ-403). Warning severity; folded into
    /// `RunManifest.degradation_counts`.
    HedgeFallback,
    /// End-of-run per-block summary of dynamic VA hedging
    /// (`spec/va-dynamic-hedging` REQ-403). Info when zero skips/fallbacks;
    /// Warning otherwise.
    HedgeSummary,
    /// End-of-run per-block summary of reinsurance treaty application
    /// (`spec/reinsurance-engine-wiring` REQ-406). Info severity.
    ReinsuranceApplied,
    /// Reinsurance warning or programmatic error (unmatched config, Term YRT
    /// missing `fixed_reserves` schedule fallback, or runtime treaty failure;
    /// `spec/reinsurance-engine-wiring` REQ-406). Warning/Error severity;
    /// persisted to ClickHouse and folded into `RunManifest.degradation_counts`.
    ReinsuranceWarning,
    /// Schema-only or unimplemented assumption requested under an authorized
    /// `research_exception.allow_unsupported_assumptions` override (`#635` ASM-03).
    UnsupportedAssumption,
    /// A lapse table ended before the active projection or valuation horizon,
    /// so later policy years repeat the last tabulated rate (`#742`/`#746`).
    /// Info severity (accompanied by a `tracing::warn!` log line, persisted to
    /// ClickHouse, and folded into `RunManifest.degradation_counts` once per
    /// `(block, basis, table)` per scenario) so clean `#629` runs stay
    /// `eligible` while tail carry-forward is never silent.
    LapseTableTailCarryForward,
}

/// Which liability duration a firing wrote back (stochastic-liability-
/// duration design §2.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DurationSource {
    Deterministic,
    Stochastic,
}

impl fmt::Display for DurationSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Deterministic => write!(f, "deterministic"),
            Self::Stochastic => write!(f, "stochastic"),
        }
    }
}

impl DiagnosticCategory {
    /// Static category name matching `Display` without heap formatting.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AssumptionOutOfRange => "AssumptionOutOfRange",
            Self::UnexpectedCalculationResult => "UnexpectedCalculationResult",
            Self::NegativeAccountValue => "NegativeAccountValue",
            Self::ProjectionTruncated => "ProjectionTruncated",
            Self::UnmappedCashFlowCategory => "UnmappedCashFlowCategory",
            Self::MissingInnerLoopConfig => "MissingInnerLoopConfig",
            Self::MissingProductKey => "MissingProductKey",
            Self::PolicyStepFailed => "PolicyStepFailed",
            Self::PolicyLeftTheBooks => "PolicyLeftTheBooks",
            Self::ReserveCalculationFailed => "ReserveCalculationFailed",
            Self::KernelFallback => "KernelFallback",
            Self::CreditedRateStrategyMissing => "CreditedRateStrategyMissing",
            Self::AssetModelMissing => "AssetModelMissing",
            Self::AssumptionsMissing => "AssumptionsMissing",
            Self::ValidationFailed => "ValidationFailed",
            Self::DirectionChange => "DirectionChange",
            Self::NlgFailure => "NlgFailure",
            Self::Tax7702Violation => "Tax7702Violation",
            Self::ThresholdExceeded => "ThresholdExceeded",
            Self::LapsePreventionCapBinding => "LapsePreventionCapBinding",
            Self::EndowmentNotAchievable => "EndowmentNotAchievable",
            Self::PhnyReviewThreshold => "PhnyReviewThreshold",
            Self::ForcedSale => "ForcedSale",
            Self::LiquidationShortfall => "LiquidationShortfall",
            Self::DynamicAllocationApplied => "DynamicAllocationApplied",
            Self::StochasticDurationResolved => "StochasticDurationResolved",
            Self::EffectiveDurationSkipped => "EffectiveDurationSkipped",
            Self::ParShiftEffectiveDurationResolved => "ParShiftEffectiveDurationResolved",
            Self::KeyRateDurationsResolved => "KeyRateDurationsResolved",
            Self::DurationGapsResolved => "DurationGapsResolved",
            Self::AdminValueMismatch => "AdminValueMismatch",
            Self::KrdReinvestmentOptimized => "KrdReinvestmentOptimized",
            Self::KrdReinvestmentFallback => "KrdReinvestmentFallback",
            Self::KrdReinvestmentDiscountOnlyVa => "KrdReinvestmentDiscountOnlyVa",
            Self::KrdReinvestmentSummary => "KrdReinvestmentSummary",
            Self::HedgeRebalanced => "HedgeRebalanced",
            Self::HedgeFallback => "HedgeFallback",
            Self::HedgeSummary => "HedgeSummary",
            Self::ReinsuranceApplied => "ReinsuranceApplied",
            Self::ReinsuranceWarning => "ReinsuranceWarning",
            Self::UnsupportedAssumption => "UnsupportedAssumption",
            Self::LapseTableTailCarryForward => "LapseTableTailCarryForward",
        }
    }
}

impl fmt::Display for DiagnosticCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// ============================================================================
// DiagnosticContext
// ============================================================================

/// Contextual location where a diagnostic was produced.
#[derive(Debug, Clone, Default)]
pub struct DiagnosticContext {
    /// Which system component produced this diagnostic.
    pub component: Option<Component>,
    /// Block identifier (if applicable).
    pub block_id: Option<String>,
    /// Singular policy identifier (if applicable).
    pub policy_id: Option<String>,
    /// Additional or batch-affected policy identifiers (`spec/result-quality-controls`
    /// REQ-302, `#632` QLT-01) so subgroup/block batch failures attribute all
    /// affected policies without emitting thousands of duplicate diagnostics.
    pub affected_policy_ids: Vec<String>,
    /// ALM month index (if applicable).
    pub month: Option<u32>,
    /// Processing phase (e.g. "Phase2:StepLiabilities").
    pub phase: Option<String>,
}

impl DiagnosticContext {
    pub fn alm(block_id: &str, month: u32) -> Self {
        Self {
            component: Some(Component::AlmOrchestrator),
            block_id: Some(block_id.to_string()),
            month: Some(month),
            ..Default::default()
        }
    }

    pub fn alm_policy(block_id: &str, policy_id: &str, month: u32) -> Self {
        Self {
            component: Some(Component::AlmOrchestrator),
            block_id: Some(block_id.to_string()),
            policy_id: Some(policy_id.to_string()),
            month: Some(month),
            ..Default::default()
        }
    }

    pub fn alm_reserves(block_id: &str, policy_id: &str, month: u32) -> Self {
        Self {
            component: Some(Component::AlmReserves),
            block_id: Some(block_id.to_string()),
            policy_id: Some(policy_id.to_string()),
            month: Some(month),
            ..Default::default()
        }
    }

    /// Context for a projection engine diagnostic.
    pub fn projection(policy_id: &str, block_id: &str) -> Self {
        Self {
            component: Some(Component::ProjectionEngine),
            block_id: Some(block_id.to_string()),
            policy_id: Some(policy_id.to_string()),
            ..Default::default()
        }
    }

    /// Attach an iterator of policy identifiers affected by a batch, subgroup,
    /// or block-level diagnostic (`#632` QLT-01).
    pub fn with_affected_policies<I, S>(mut self, policy_ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut seen = std::collections::BTreeSet::new();
        if let Some(ref p) = self.policy_id {
            seen.insert(p.clone());
        }
        for raw in policy_ids {
            let id = raw.into();
            if !id.is_empty() && seen.insert(id.clone()) {
                self.affected_policy_ids.push(id);
            }
        }
        if self.policy_id.is_none() && self.affected_policy_ids.len() == 1 {
            self.policy_id = self.affected_policy_ids.pop();
        }
        self
    }

    /// Visit every distinct policy identifier explicitly attached to this context.
    pub fn for_each_affected_policy<'a>(&'a self, mut visit: impl FnMut(&'a str)) {
        if let Some(ref p) = self.policy_id
            && !p.is_empty()
        {
            visit(p.as_str());
        }
        for id in &self.affected_policy_ids {
            if !id.is_empty() && self.policy_id.as_deref() != Some(id.as_str()) {
                visit(id.as_str());
            }
        }
    }
}

impl fmt::Display for DiagnosticContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(c) = &self.component {
            write!(f, "[{c}]")?;
        }
        if let Some(b) = &self.block_id {
            write!(f, " block={b}")?;
        }
        if let Some(p) = &self.policy_id {
            write!(f, " policy={p}")?;
        }
        if let Some(m) = self.month {
            write!(f, " month={m}")?;
        }
        if let Some(ph) = &self.phase {
            write!(f, " phase={ph}")?;
        }
        Ok(())
    }
}

// ============================================================================
// Diagnostic
// ============================================================================

/// A single diagnostic event (error, warning, or info).
#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub severity: Severity,
    pub category: DiagnosticCategory,
    pub context: DiagnosticContext,
    pub message: String,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{}] {}{}: {}",
            self.severity, self.category, self.context, self.message
        )
    }
}

// ============================================================================
// DiagnosticSummary
// ============================================================================

/// Summary counts from a diagnostic collection.
#[derive(Debug, Clone, Default)]
pub struct DiagnosticSummary {
    pub info_count: usize,
    pub warning_count: usize,
    pub error_count: usize,
    pub critical_count: usize,
    pub by_category: HashMap<DiagnosticCategory, usize>,
}

impl DiagnosticSummary {
    /// Total number of diagnostics across all severities.
    pub fn total(&self) -> usize {
        self.info_count + self.warning_count + self.error_count + self.critical_count
    }

    /// Build a summary from a slice of diagnostics.
    pub fn from_diagnostics(diagnostics: &[Diagnostic]) -> Self {
        let mut summary = Self::default();
        for d in diagnostics {
            match d.severity {
                Severity::Info => summary.info_count += 1,
                Severity::Warning => summary.warning_count += 1,
                Severity::Error => summary.error_count += 1,
                Severity::Critical => summary.critical_count += 1,
            }
            *summary.by_category.entry(d.category).or_insert(0) += 1;
        }
        summary
    }
}

impl fmt::Display for DiagnosticSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Diagnostics: {} total ({} info, {} warning, {} error, {} critical)",
            self.total(),
            self.info_count,
            self.warning_count,
            self.error_count,
            self.critical_count,
        )?;
        if !self.by_category.is_empty() {
            write!(f, "\n  By category:")?;
            // Sort categories for deterministic output
            let mut cats: Vec<_> = self.by_category.iter().collect();
            cats.sort_by_key(|(cat, _)| format!("{cat}"));
            for (cat, count) in cats {
                write!(f, "\n    {cat}: {count}")?;
            }
        }
        Ok(())
    }
}

/// Build a severity-preserving [`actuarial_math::common::DiagnosticRollup`] and
/// the distinct set of failed `policy_id`s for a single scenario's diagnostics
/// (`spec/result-quality-controls` REQ-302, REQ-401, `#632` QLT-01..02).
///
/// When an `Error` or `Critical` diagnostic names explicit `policy_id` /
/// `affected_policy_ids`, those policies are marked failed. When a block-scoped
/// `Error` or `Critical` diagnostic carries `block_id` without explicit policy
/// IDs and `block_policies` is supplied, every policy in that block is marked
/// failed so whole-block failures never report `failed_policies == 0`.
pub fn rollup_scenario_diagnostics(
    diagnostics: &[Diagnostic],
    block_policies: Option<&HashMap<String, Vec<String>>>,
) -> (
    actuarial_math::common::DiagnosticRollup,
    std::collections::BTreeSet<String>,
) {
    use actuarial_math::common::{CategoryDiagnosticSummary, DiagnosticRollup};
    use std::collections::{BTreeMap, BTreeSet};

    struct CatAcc {
        warning_count: usize,
        error_count: usize,
        critical_count: usize,
        blocks: BTreeSet<String>,
        policies: BTreeSet<String>,
        first_example: Option<String>,
        first_error_example: Option<String>,
    }

    let mut info_count = 0usize;
    let mut warning_count = 0usize;
    let mut error_count = 0usize;
    let mut critical_count = 0usize;
    let mut failed_policy_ids = BTreeSet::new();
    let mut by_cat: BTreeMap<String, CatAcc> = BTreeMap::new();

    for d in diagnostics {
        match d.severity {
            Severity::Info => {
                info_count += 1;
                continue;
            }
            Severity::Warning => warning_count += 1,
            Severity::Error => error_count += 1,
            Severity::Critical => critical_count += 1,
        }

        let acc = by_cat
            .entry(d.category.as_str().to_string())
            .or_insert_with(|| CatAcc {
                warning_count: 0,
                error_count: 0,
                critical_count: 0,
                blocks: BTreeSet::new(),
                policies: BTreeSet::new(),
                first_example: None,
                first_error_example: None,
            });
        match d.severity {
            Severity::Warning => acc.warning_count += 1,
            Severity::Error => acc.error_count += 1,
            Severity::Critical => acc.critical_count += 1,
            Severity::Info => {}
        }
        if acc.first_example.is_none() {
            acc.first_example = Some(d.message.clone());
        }
        if matches!(d.severity, Severity::Error | Severity::Critical)
            && acc.first_error_example.is_none()
        {
            acc.first_error_example = Some(d.message.clone());
        }
        if let Some(ref bid) = d.context.block_id
            && !bid.is_empty()
        {
            acc.blocks.insert(bid.clone());
        }

        let is_error = matches!(d.severity, Severity::Error | Severity::Critical);
        let mut saw_explicit_policy = false;
        d.context.for_each_affected_policy(|pid| {
            saw_explicit_policy = true;
            acc.policies.insert(pid.to_string());
            if is_error {
                failed_policy_ids.insert(pid.to_string());
            }
        });
        if !saw_explicit_policy && is_error {
            if let Some(ref bid) = d.context.block_id {
                if let Some(pols) = block_policies.and_then(|m| m.get(bid)) {
                    for pid in pols {
                        acc.policies.insert(pid.clone());
                        failed_policy_ids.insert(pid.clone());
                    }
                }
            } else if let Some(bp) = block_policies {
                for pols in bp.values() {
                    for pid in pols {
                        acc.policies.insert(pid.clone());
                        failed_policy_ids.insert(pid.clone());
                    }
                }
            }
        }
    }

    let categories = by_cat
        .into_iter()
        .map(|(cat, acc)| {
            (
                cat,
                CategoryDiagnosticSummary {
                    warning_count: acc.warning_count,
                    error_count: acc.error_count,
                    critical_count: acc.critical_count,
                    affected_blocks: acc.blocks.into_iter().collect(),
                    affected_policy_scenario_pairs: acc.policies.len(),
                    first_example: acc.first_error_example.or(acc.first_example),
                },
            )
        })
        .collect();

    (
        DiagnosticRollup {
            info_count,
            warning_count,
            error_count,
            critical_count,
            categories,
        },
        failed_policy_ids,
    )
}

/// Merge per-scenario [`actuarial_math::common::DiagnosticRollup`]s into a
/// single run-wide rollup across distinct scenarios (`#632` QLT-01..02).
///
/// Because each input rollup represents a distinct `scenario_index`, summing
/// per-scenario distinct affected policy counts yields the exact run-wide count
/// of distinct `(policy_id, scenario_index)` pairs in $O(1)$ memory per scenario.
pub fn merge_scenario_rollups<'a, I>(rollups: I) -> actuarial_math::common::DiagnosticRollup
where
    I: IntoIterator<Item = &'a actuarial_math::common::DiagnosticRollup>,
{
    use actuarial_math::common::{CategoryDiagnosticSummary, DiagnosticRollup};
    use std::collections::{BTreeMap, BTreeSet};

    let mut out = DiagnosticRollup::default();
    let mut blocks_by_cat: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for r in rollups {
        out.info_count += r.info_count;
        out.warning_count += r.warning_count;
        out.error_count += r.error_count;
        out.critical_count += r.critical_count;
        for (cat, src) in &r.categories {
            let dst = out
                .categories
                .entry(cat.clone())
                .or_insert_with(CategoryDiagnosticSummary::default);
            let dst_had_errors = dst.error_count + dst.critical_count > 0;
            let src_has_errors = src.error_count + src.critical_count > 0;
            dst.warning_count += src.warning_count;
            dst.error_count += src.error_count;
            dst.critical_count += src.critical_count;
            dst.affected_policy_scenario_pairs += src.affected_policy_scenario_pairs;
            if dst.first_example.is_none() || (!dst_had_errors && src_has_errors) {
                dst.first_example.clone_from(&src.first_example);
            }
            blocks_by_cat
                .entry(cat.clone())
                .or_default()
                .extend(src.affected_blocks.iter().cloned());
        }
    }
    for (cat, blocks) in blocks_by_cat {
        if let Some(dst) = out.categories.get_mut(&cat) {
            dst.affected_blocks = blocks.into_iter().collect();
        }
    }
    out
}

// ============================================================================
// DiagnosticCollector
// ============================================================================

/// Thread-safe collector for diagnostic events.
///
/// Uses `Arc<Mutex<Vec<..>>>` so that clones share the same storage — this is
/// critical for Rayon parallelism where each thread gets a clone.
///
/// When created with [`DiagnosticCollector::with_tracing()`], each recorded
/// diagnostic is also emitted as a structured `tracing` event in real time.
const KRD_METHOD_BUMP_BIT: u8 = 0b01;
const KRD_METHOD_AD_BIT: u8 = 0b10;

/// Compact per-`(block_id, month, category)` diagnostic counter preserving
/// exact monthly threshold and variance counts without retaining one
/// `Diagnostic` struct per policy-month (`#781`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonthlyDiagnosticBucket {
    pub count: u64,
    pub severity: Severity,
    pub sample_policy_ids: Vec<String>,
}

const MAX_MONTHLY_SAMPLE_POLICY_IDS: usize = 5;

/// Type alias for compact monthly diagnostic counters keyed by
/// `(block_id, month, category)`.
pub type MonthlyDiagnosticCounts =
    BTreeMap<(String, u32, DiagnosticCategory), MonthlyDiagnosticBucket>;

/// Fold compact monthly counts into a [`actuarial_math::common::DiagnosticRollup`]
/// so `evaluate_error_thresholds_from_rollup` sees exact monthly totals even
/// when per-policy diagnostics are deduplicated to first occurrence (`#781`).
pub fn apply_monthly_diagnostic_counts(
    rollup: &mut actuarial_math::common::DiagnosticRollup,
    monthly: &MonthlyDiagnosticCounts,
) {
    let mut totals: BTreeMap<DiagnosticCategory, (u64, Severity)> = BTreeMap::new();
    for ((_, _, cat), bucket) in monthly {
        totals
            .entry(*cat)
            .and_modify(|(c, s)| {
                *c += bucket.count;
                if bucket.severity > *s {
                    *s = bucket.severity;
                }
            })
            .or_insert((bucket.count, bucket.severity));
    }
    for (cat, (total, sev)) in totals {
        if sev == Severity::Info {
            rollup.info_count += total as usize;
            continue;
        }
        let entry = rollup
            .categories
            .entry(cat.as_str().to_string())
            .or_default();
        let existing = (entry.warning_count + entry.error_count + entry.critical_count) as u64;
        if total > existing {
            let delta = (total - existing) as usize;
            match sev {
                Severity::Info => unreachable!(),
                Severity::Warning => {
                    entry.warning_count += delta;
                    rollup.warning_count += delta;
                }
                Severity::Error => {
                    entry.error_count += delta;
                    rollup.error_count += delta;
                }
                Severity::Critical => {
                    entry.critical_count += delta;
                    rollup.critical_count += delta;
                }
            }
        }
    }
}

/// Fold compact monthly diagnostic counts into `degradation_counts` /
/// `runtime_degradations` maps using `max(existing, monthly_sum)` so
/// `RunManifest.degradation_counts` and replay `fallback_counts` preserve
/// exact monthly occurrence counts after per-policy diagnostic dedup (`#781`).
pub fn apply_monthly_counts_to_degradations(
    counts: &mut BTreeMap<String, usize>,
    monthly: &MonthlyDiagnosticCounts,
) {
    let mut sums: BTreeMap<DiagnosticCategory, u64> = BTreeMap::new();
    for ((_, _, cat), bucket) in monthly {
        if bucket.severity >= Severity::Warning {
            *sums.entry(*cat).or_insert(0) += bucket.count;
        }
    }
    for (cat, total) in sums {
        let entry = counts.entry(cat.as_str().to_string()).or_insert(0);
        *entry = (*entry).max(total as usize);
    }
}

#[derive(Clone)]
pub struct DiagnosticCollector {
    diagnostics: Arc<Mutex<Vec<Diagnostic>>>,
    monthly_category_counts: Arc<Mutex<MonthlyDiagnosticCounts>>,
    emit_tracing: bool,
    krd_method_bits: Arc<std::sync::atomic::AtomicU8>,
    #[cfg(test)]
    instance_id: u64,
}

impl DiagnosticCollector {
    #[cfg(test)]
    fn next_instance_id() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    /// Create a new empty diagnostic collector.
    pub fn new() -> Self {
        Self {
            diagnostics: Arc::new(Mutex::new(Vec::new())),
            monthly_category_counts: Arc::new(Mutex::new(BTreeMap::new())),
            emit_tracing: false,
            krd_method_bits: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            #[cfg(test)]
            instance_id: Self::next_instance_id(),
        }
    }

    /// Create a diagnostic collector that also emits each recorded diagnostic
    /// as a structured `tracing` event. Opt-in because high-volume parallel
    /// workloads may produce thousands of diagnostics.
    pub fn with_tracing() -> Self {
        Self {
            diagnostics: Arc::new(Mutex::new(Vec::new())),
            monthly_category_counts: Arc::new(Mutex::new(BTreeMap::new())),
            emit_tracing: true,
            krd_method_bits: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            #[cfg(test)]
            instance_id: Self::next_instance_id(),
        }
    }

    #[cfg(test)]
    pub fn instance_id(&self) -> u64 {
        self.instance_id
    }

    /// Record compact monthly failure counts (plus up to 5 deduplicated sample
    /// policy IDs) without allocating per-policy-month `Diagnostic` structs (`#781`).
    pub fn record_monthly_diagnostic_count(
        &self,
        block_id: &str,
        month: u32,
        category: DiagnosticCategory,
        severity: Severity,
        delta: u64,
        sample_policy_ids: &[String],
    ) {
        self.record_monthly_diagnostic_count_iter(
            block_id,
            month,
            category,
            severity,
            delta,
            sample_policy_ids.iter().map(String::as_str),
        );
    }

    /// Borrowed `&str` counterpart to [`Self::record_monthly_diagnostic_count`]
    /// for hot paths that resolve policy IDs without allocating `Vec<String>` (`#796`).
    pub fn record_monthly_diagnostic_count_strs(
        &self,
        block_id: &str,
        month: u32,
        category: DiagnosticCategory,
        severity: Severity,
        delta: u64,
        sample_policy_ids: &[&str],
    ) {
        self.record_monthly_diagnostic_count_iter(
            block_id,
            month,
            category,
            severity,
            delta,
            sample_policy_ids.iter().copied(),
        );
    }

    fn record_monthly_diagnostic_count_iter<'a>(
        &self,
        block_id: &str,
        month: u32,
        category: DiagnosticCategory,
        severity: Severity,
        delta: u64,
        sample_policy_ids: impl IntoIterator<Item = &'a str>,
    ) {
        if delta == 0 {
            return;
        }
        let mut counts = self
            .monthly_category_counts
            .lock()
            .expect("monthly diagnostic counts lock poisoned");
        let entry = counts
            .entry((block_id.to_string(), month, category))
            .or_insert_with(|| MonthlyDiagnosticBucket {
                count: 0,
                severity,
                sample_policy_ids: Vec::new(),
            });
        entry.count += delta;
        if severity > entry.severity {
            entry.severity = severity;
        }
        for pid in sample_policy_ids {
            if entry.sample_policy_ids.len() >= MAX_MONTHLY_SAMPLE_POLICY_IDS {
                break;
            }
            if !entry.sample_policy_ids.iter().any(|s| s == pid) {
                entry.sample_policy_ids.push(pid.to_string());
            }
        }
    }

    /// Clone all compact monthly diagnostic buckets without consuming them.
    pub fn snapshot_monthly_counts(&self) -> MonthlyDiagnosticCounts {
        self.monthly_category_counts
            .lock()
            .expect("monthly diagnostic counts lock poisoned")
            .clone()
    }

    /// The liability Key-Rate Duration method actually executed across resolved
    /// firings collected by this collector, or `None` if no KRD vector resolved.
    ///
    /// Conservative worst-method provenance: if any firing ran (or fell back to)
    /// `BumpAndRevalue`, returns `Some(KeyRateMethod::BumpAndRevalue)` so a mixed
    /// or fallback run never claims `AdSinglePass`.
    pub fn executed_krd_method(&self) -> Option<actuarial_math::interest::KeyRateMethod> {
        let bits = self
            .krd_method_bits
            .load(std::sync::atomic::Ordering::Relaxed);
        if bits & KRD_METHOD_BUMP_BIT != 0 {
            Some(actuarial_math::interest::KeyRateMethod::BumpAndRevalue)
        } else if bits & KRD_METHOD_AD_BIT != 0 {
            Some(actuarial_math::interest::KeyRateMethod::AdSinglePass)
        } else {
            None
        }
    }

    /// Record a diagnostic event.
    pub fn record(&self, diagnostic: Diagnostic) {
        if self.emit_tracing {
            Self::emit_tracing_event(&diagnostic);
        }
        self.diagnostics
            .lock()
            .expect("diagnostic lock poisoned")
            .push(diagnostic);
    }

    /// Record a batch of diagnostic events under a single lock acquisition.
    ///
    /// Used by parallel policy chunks to avoid per-policy-month mutex contention.
    pub fn record_batch(&self, batch: Vec<Diagnostic>) {
        if batch.is_empty() {
            return;
        }
        if self.emit_tracing {
            for d in &batch {
                Self::emit_tracing_event(d);
            }
        }
        self.diagnostics
            .lock()
            .expect("diagnostic lock poisoned")
            .extend(batch);
    }

    /// Emit all collected diagnostics as tracing events.
    ///
    /// Useful for post-run batch emission when `with_tracing()` was not used.
    pub fn emit_to_tracing(&self) {
        let diags = self.diagnostics.lock().expect("diagnostic lock poisoned");
        for d in diags.iter() {
            Self::emit_tracing_event(d);
        }
    }

    fn emit_tracing_event(d: &Diagnostic) {
        let component = d
            .context
            .component
            .map(|c| c.to_string())
            .unwrap_or_default();
        let category = d.category.to_string();
        let block_id = d.context.block_id.as_deref().unwrap_or("");
        let policy_id = d.context.policy_id.as_deref().unwrap_or("");
        let month = d.context.month.unwrap_or(0);

        match d.severity {
            Severity::Info => tracing::info!(
                component = %component,
                category = %category,
                block_id,
                policy_id,
                month,
                "{}",
                d.message,
            ),
            Severity::Warning => tracing::warn!(
                component = %component,
                category = %category,
                block_id,
                policy_id,
                month,
                "{}",
                d.message,
            ),
            Severity::Error | Severity::Critical => tracing::error!(
                severity = %d.severity,
                component = %component,
                category = %category,
                block_id,
                policy_id,
                month,
                "{}",
                d.message,
            ),
        }
    }

    /// Return the number of diagnostics collected so far.
    pub fn count(&self) -> usize {
        self.diagnostics
            .lock()
            .expect("diagnostic lock poisoned")
            .len()
    }

    /// Return the number of diagnostics at a specific severity.
    pub fn count_at_severity(&self, severity: Severity) -> usize {
        self.diagnostics
            .lock()
            .expect("diagnostic lock poisoned")
            .iter()
            .filter(|d| d.severity == severity)
            .count()
    }

    /// Returns `true` if any Error or Critical diagnostics have been recorded.
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .lock()
            .expect("diagnostic lock poisoned")
            .iter()
            .any(|d| d.severity >= Severity::Error)
    }

    /// Consume the collector and return all collected diagnostics.
    ///
    /// Panics if there are outstanding clones still holding references.
    pub fn into_diagnostics(self) -> Vec<Diagnostic> {
        Arc::try_unwrap(self.diagnostics)
            .expect("DiagnosticCollector still has outstanding Arc references")
            .into_inner()
            .expect("diagnostic lock poisoned")
    }

    /// Take a snapshot of all diagnostics collected so far (non-consuming).
    pub fn snapshot(&self) -> Vec<Diagnostic> {
        self.diagnostics
            .lock()
            .expect("diagnostic lock poisoned")
            .clone()
    }

    /// Count diagnostics per category under the lock without cloning the
    /// underlying `Vec<Diagnostic>`. For categories tracked in compact monthly
    /// buckets (`#781`), returns `max(vec_count, monthly_sum)` so threshold
    /// monitors see exact monthly policy-month totals.
    pub fn counts_by_category(&self) -> HashMap<DiagnosticCategory, u64> {
        let mut counts: HashMap<DiagnosticCategory, u64> = HashMap::new();
        {
            let diags = self.diagnostics.lock().expect("diagnostic lock poisoned");
            for d in diags.iter() {
                *counts.entry(d.category).or_insert(0) += 1;
            }
        }
        let mut monthly_totals: HashMap<DiagnosticCategory, u64> = HashMap::new();
        {
            let monthly = self
                .monthly_category_counts
                .lock()
                .expect("monthly diagnostic counts lock poisoned");
            for ((_, _, cat), bucket) in monthly.iter() {
                *monthly_totals.entry(*cat).or_insert(0) += bucket.count;
            }
        }
        for (cat, total) in monthly_totals {
            counts
                .entry(cat)
                .and_modify(|cur| *cur = (*cur).max(total))
                .or_insert(total);
        }
        counts
    }

    /// Drain all diagnostics out of the collector without cloning (leaving it
    /// empty). Use at run end when flushing diagnostics to ClickHouse / logs.
    pub fn take_diagnostics(&self) -> Vec<Diagnostic> {
        let mut diags = self.diagnostics.lock().expect("diagnostic lock poisoned");
        std::mem::take(&mut *diags)
    }

    /// Build a summary of all diagnostics collected so far.
    pub fn summary(&self) -> DiagnosticSummary {
        let diags = self.diagnostics.lock().expect("diagnostic lock poisoned");
        DiagnosticSummary::from_diagnostics(&diags)
    }

    // -- ALM convenience methods --

    /// Record a missing product key error during reserve computation.
    pub fn alm_missing_product_key(
        &self,
        block_id: &str,
        policy_id: &str,
        product_key: &str,
        month: u32,
    ) {
        self.record(Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::MissingProductKey,
            context: DiagnosticContext::alm_reserves(block_id, policy_id, month),
            message: format!("Product key '{product_key}' not found in registry"),
        });
    }

    /// Record a missing inner-loop config warning.
    pub fn alm_missing_config(
        &self,
        block_id: &str,
        policy_id: &str,
        product_key: &str,
        month: u32,
    ) {
        self.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::MissingInnerLoopConfig,
            context: DiagnosticContext::alm_reserves(block_id, policy_id, month),
            message: format!("No inner-loop config for product key '{product_key}'"),
        });
    }

    /// Record a failed policy step.
    pub fn alm_policy_step_failed(
        &self,
        block_id: &str,
        policy_id: &str,
        product_key: &str,
        month: u32,
        reason: &str,
    ) {
        self.record(Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::PolicyStepFailed,
            context: DiagnosticContext::alm_policy(block_id, policy_id, month),
            message: format!(
                "step failed for product '{product_key}': {reason}; policy terminated"
            ),
        });
    }

    /// Record a policy leaving the books mid-projection, naming the rule that
    /// took it and the account value released on the way out
    /// (`spec/inforce-threshold` FR-3).
    ///
    /// `Warning`, not `Error`: a policy running out of account value is a
    /// modelled outcome, not an engine failure. The step-failure case keeps
    /// its own `Error` severity through [`Self::alm_policy_step_failed`].
    pub fn alm_policy_departed(
        &self,
        block_id: &str,
        policy_id: &str,
        month: u32,
        reason: &str,
        released: f64,
    ) {
        self.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::PolicyLeftTheBooks,
            context: DiagnosticContext::alm_policy(block_id, policy_id, month),
            message: format!("left the books ({reason}); released {released:.2} of account value"),
        });
    }

    /// Record a No-Lapse-Guarantee failure for a policy (first occurrence per
    /// policy per block per scenario; monthly totals are tracked in compact
    /// buckets via [`Self::record_monthly_diagnostic_count`], `#781`). Severity
    /// `Warning` because NLG inactivity is a regulatory/business signal, not an
    /// engine failure.
    pub fn alm_nlg_failure(&self, block_id: &str, policy_id: &str, month: u32) {
        self.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::NlgFailure,
            context: DiagnosticContext::alm_policy(block_id, policy_id, month),
            message: format!(
                "NLG inactive (first observed at month {month}; premium-funding, shadow account, or CG bucket failed)"
            ),
        });
    }

    /// Record an IRC §7702 qualification violation for a policy (first
    /// occurrence per policy per block per scenario; monthly totals are tracked
    /// in compact buckets via [`Self::record_monthly_diagnostic_count`], `#781`).
    /// Severity `Warning` — diagnostic-only; the engine does not auto-correct.
    pub fn alm_tax7702_violation(&self, block_id: &str, policy_id: &str, month: u32) {
        self.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::Tax7702Violation,
            context: DiagnosticContext::alm_policy(block_id, policy_id, month),
            message: format!(
                "IRC §7702 qualification test failed (first observed at month {month}; GPT or CVAT limit exceeded)"
            ),
        });
    }

    /// Record a `ThresholdExceeded` diagnostic at `Critical` severity.
    ///
    /// Recorded once per breached category at run completion by the
    /// engine's threshold-monitoring pass when a category's
    /// diagnostic count exceeds the configured fraction of total
    /// policy-months. Run-level signal — the context carries
    /// `Component::AlmOrchestrator` but no block_id / policy_id /
    /// month (the breach is a property of the whole run). The numeric
    /// details live in the message in a deterministic format so
    /// downstream consumers can parse them if needed.
    pub fn alm_threshold_exceeded(
        &self,
        category: DiagnosticCategory,
        count: u64,
        policy_months: u64,
        threshold: f64,
    ) {
        let rate = if policy_months == 0 {
            0.0
        } else {
            count as f64 / policy_months as f64
        };
        self.record(Diagnostic {
            severity: Severity::Critical,
            category: DiagnosticCategory::ThresholdExceeded,
            context: DiagnosticContext {
                component: Some(Component::AlmOrchestrator),
                phase: Some("ThresholdMonitor".to_string()),
                ..Default::default()
            },
            message: format!(
                "{}: {} occurrences in {} policy-months ({:.2}% > threshold {:.2}%)",
                category,
                count,
                policy_months,
                rate * 100.0,
                threshold * 100.0,
            ),
        });
    }

    /// Record a validation error as a Critical diagnostic.
    pub fn alm_validation_error(&self, message: &str) {
        self.record(Diagnostic {
            severity: Severity::Critical,
            category: DiagnosticCategory::ValidationFailed,
            context: DiagnosticContext {
                component: Some(Component::AlmOrchestrator),
                phase: Some("Validation".to_string()),
                ..Default::default()
            },
            message: message.to_string(),
        });
    }

    /// Record a validation warning.
    pub fn alm_validation_warning(&self, message: &str) {
        self.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::ValidationFailed,
            context: DiagnosticContext {
                component: Some(Component::AlmOrchestrator),
                phase: Some("Validation".to_string()),
                ..Default::default()
            },
            message: message.to_string(),
        });
    }

    // -- Projection engine convenience methods --

    /// Warn that an assumption value is outside the expected range.
    pub fn warn_assumption_out_of_range(
        &self,
        policy_id: uuid::Uuid,
        block_id: uuid::Uuid,
        assumption_name: &str,
        value: f64,
        expected_range: &str,
    ) {
        self.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::AssumptionOutOfRange,
            context: DiagnosticContext::projection(
                &policy_id.to_string(),
                &block_id.to_string(),
            ),
            message: format!(
                "Assumption '{assumption_name}' value {value} outside expected range {expected_range}"
            ),
        });
    }

    /// Warn that a calculation produced an unexpected result.
    pub fn warn_unexpected_result(
        &self,
        policy_id: uuid::Uuid,
        block_id: uuid::Uuid,
        calculation: &str,
        value: f64,
        expected_range: &str,
    ) {
        self.record(Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::UnexpectedCalculationResult,
            context: DiagnosticContext::projection(&policy_id.to_string(), &block_id.to_string()),
            message: format!(
                "Calculation '{calculation}' produced {value}, expected {expected_range}"
            ),
        });
    }

    /// Warn that a UL account value went negative and was clamped.
    pub fn warn_negative_account_value(
        &self,
        policy_id: uuid::Uuid,
        block_id: uuid::Uuid,
        month: u32,
        account_value: f64,
    ) {
        self.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::NegativeAccountValue,
            context: DiagnosticContext {
                component: Some(Component::ProjectionEngine),
                block_id: Some(block_id.to_string()),
                policy_id: Some(policy_id.to_string()),
                month: Some(month),
                ..Default::default()
            },
            message: format!(
                "Account value went negative ({account_value:.2}) at month {month}, clamped to zero"
            ),
        });
    }

    /// Warn that a projection was truncated before the expected horizon.
    pub fn warn_projection_truncated(
        &self,
        policy_id: uuid::Uuid,
        block_id: uuid::Uuid,
        reason: &str,
    ) {
        self.record(Diagnostic {
            severity: Severity::Info,
            category: DiagnosticCategory::ProjectionTruncated,
            context: DiagnosticContext::projection(&policy_id.to_string(), &block_id.to_string()),
            message: format!("Projection truncated: {reason}"),
        });
    }

    /// Warn that a product cash flow category had no account mapping.
    pub fn warn_unmapped_cash_flow(
        &self,
        policy_id: uuid::Uuid,
        block_id: uuid::Uuid,
        category: &str,
        product_code: &str,
        block_code: &str,
    ) {
        self.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::UnmappedCashFlowCategory,
            context: DiagnosticContext::projection(
                &policy_id.to_string(),
                &block_id.to_string(),
            ),
            message: format!(
                "Cash flow category '{category}' has no account mapping for product '{product_code}' in block '{block_code}'"
            ),
        });
    }

    // -- ALM convenience methods --

    /// Record a failed reserve calculation.
    /// Record the outcome of one best-estimate firing's liability-duration
    /// resolution under the stochastic block (stochastic-liability-duration
    /// REQ-307). `stochastic` is `None` before `from_month` (the pass did not
    /// run) or when every scenario was skipped.
    pub fn stochastic_duration_resolved(
        &self,
        block_id: &str,
        month: u32,
        deterministic: Option<f64>,
        stochastic: Option<&flexible_engine::duration_stats::StochasticDurationOutcome>,
        written: DurationSource,
    ) {
        // Shortest round-trip repr, not a rounded display: the diagnostic is
        // the audit record of the exact value written back.
        let fmt_opt = |v: Option<f64>| v.map_or("none".to_string(), |v| format!("{v}"));
        let stochastic_part = match stochastic {
            Some(o) => format!(
                "stochastic_mean={} standard_error={} scenarios_used={} converged={}",
                o.mean,
                fmt_opt(o.standard_error),
                o.scenarios_used,
                o.converged
            ),
            None => "stochastic_mean=none".to_string(),
        };
        self.record(Diagnostic {
            severity: Severity::Info,
            category: DiagnosticCategory::StochasticDurationResolved,
            context: DiagnosticContext::alm(block_id, month),
            message: format!(
                "liability duration: deterministic={} {stochastic_part} written={written}",
                fmt_opt(deterministic)
            ),
        });
    }

    /// Record the par-shift effective duration for one firing
    /// (stochastic-effective-duration REQ-434), with the Macaulay mean written
    /// back that month beside it.
    ///
    /// The message names the metric in full because a reader of the diagnostic
    /// stream should not need the spec to know what the number is: it is a
    /// sensitivity in years to a parallel shift of the **par** curve at
    /// constant credit spread — not the average time to payment the Macaulay
    /// value reports, and not interchangeable with it (REQ-438).
    ///
    /// `scenarios_used` can be lower than the Macaulay pass's: a scenario whose
    /// shifted legs failed is skipped for this statistic alone. `converged` is
    /// this statistic's own standard error against the same tolerance, never a
    /// stop condition — the pass ends when the Macaulay mean says so (NFR-401).
    pub fn par_shift_effective_duration_resolved(
        &self,
        block_id: &str,
        month: u32,
        par_shift_bp: f64,
        effective: &flexible_engine::duration_stats::StochasticDurationOutcome,
        macaulay_mean: f64,
    ) {
        let fmt_opt = |v: Option<f64>| v.map_or("none".to_string(), |v| format!("{v}"));
        self.record(Diagnostic {
            severity: Severity::Info,
            category: DiagnosticCategory::ParShiftEffectiveDurationResolved,
            context: DiagnosticContext::alm(block_id, month),
            message: format!(
                "par-shift effective duration (constant spread): effective={} \
                 standard_error={} scenarios_used={} converged={} par_shift_bp={par_shift_bp} \
                 macaulay={macaulay_mean}",
                effective.mean,
                fmt_opt(effective.standard_error),
                effective.scenarios_used,
                effective.converged,
            ),
        });
    }

    /// Record the key-rate duration vector for one firing (key-rate-duration
    /// REQ-523).
    ///
    /// `durations` is `(tenor_months, years)` in curve order.
    ///
    /// **`sum` and `parallel_mean` are on different bases and are not expected
    /// to match.** The vector is computed on one scenario per firing (D-1);
    /// `parallel_mean` is the converged mean over the scenarios the pass
    /// consumed. They reconcile only when both are taken on the same scenario,
    /// which is what `key-rate-duration` REQ-514 tests. The mean is carried
    /// here for context — an analyst reading one firing wants both numbers —
    /// and the field is named `parallel_mean` so nobody reads a 5% gap between
    /// them as a broken decomposition.
    ///
    /// A tenor reporting **zero** is information, not a gap: it means no cash
    /// flow is discounted at a tenor that node reaches. A **negative** entry is
    /// information too — on the short end it is the crediting response, which
    /// moves the liability the opposite way to discounting.
    pub fn key_rate_durations_resolved(
        &self,
        block_id: &str,
        month: u32,
        shift_bp: f64,
        durations: &[(u32, f64)],
        parallel_mean: Option<f64>,
        method: actuarial_math::interest::KeyRateMethod,
    ) {
        let (method_bit, method_label) = match method {
            actuarial_math::interest::KeyRateMethod::BumpAndRevalue => {
                (KRD_METHOD_BUMP_BIT, "bump_and_revalue")
            }
            actuarial_math::interest::KeyRateMethod::AdSinglePass => {
                (KRD_METHOD_AD_BIT, "ad_single_pass")
            }
        };
        self.krd_method_bits
            .fetch_or(method_bit, std::sync::atomic::Ordering::Relaxed);
        let vector = durations
            .iter()
            .map(|(t, d)| format!("{t}mo={d}"))
            .collect::<Vec<_>>()
            .join(" ");
        let sum: f64 = durations.iter().map(|(_, d)| d).sum();
        let parallel = parallel_mean.map_or("none".to_string(), |v| format!("{v}"));
        self.record(Diagnostic {
            severity: Severity::Info,
            category: DiagnosticCategory::KeyRateDurationsResolved,
            context: DiagnosticContext::alm(block_id, month),
            message: format!(
                "key-rate durations (par shift, constant spread): {vector} \
                 sum={sum} parallel_mean={parallel} key_rate_shift_bp={shift_bp} \
                 method={method_label} \
                 (sum is one scenario; parallel_mean is the converged mean — \
                 different bases)"
            ),
        });
    }

    /// Record both duration gaps for one firing (asset-effective-duration
    /// REQ-608a): liability minus asset under each measure, with the asset
    /// key-rate vector beside them.
    ///
    /// The point is to make the size of the `statistic` choice visible on a run
    /// that has **not** made it. A reader can see what the tilt would have been
    /// under the other measure without changing a config and re-running — and
    /// the two gaps can have opposite signs, which is the case worth catching
    /// before switching rather than after.
    ///
    /// `written` names which measure this firing actually wrote back, so the
    /// gap that drove the tilt is unambiguous.
    #[allow(clippy::too_many_arguments)]
    pub fn duration_gaps_resolved(
        &self,
        block_id: &str,
        month: u32,
        liability_macaulay: Option<f64>,
        liability_effective: Option<f64>,
        asset_macaulay: f64,
        asset_effective: f64,
        asset_key_rate: &[(u32, f64)],
        written: &str,
        hedge_gaps: &[(u32, f64)],
        unmatched_tenors: &[u32],
    ) {
        let gap = |l: Option<f64>, a: f64| l.map_or("none".to_string(), |l| format!("{}", l - a));
        let krd = asset_key_rate
            .iter()
            .map(|(t, d)| format!("{t}mo={d}"))
            .collect::<Vec<_>>()
            .join(" ");
        // The per-tenor hedge gap: liability minus asset at each shared tenor.
        // Where the two vectors disagree on which tenors exist, the odd ones
        // out are named rather than dropped — a hedge profile with silent holes
        // is worse than one that says where the holes are.
        let hedge = hedge_gaps
            .iter()
            .map(|(t, g)| format!("{t}mo={g}"))
            .collect::<Vec<_>>()
            .join(" ");
        let unmatched_note = if unmatched_tenors.is_empty() {
            String::new()
        } else {
            format!(
                " unmatched_tenors=[{}]",
                unmatched_tenors
                    .iter()
                    .map(|t| format!("{t}mo"))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        };
        self.record(Diagnostic {
            severity: Severity::Info,
            category: DiagnosticCategory::DurationGapsResolved,
            context: DiagnosticContext::alm(block_id, month),
            message: format!(
                "duration gaps: macaulay_gap={} effective_gap={} \
                 liability_macaulay={} liability_effective={} \
                 asset_macaulay={asset_macaulay} asset_effective={asset_effective} \
                 written={written} asset_key_rate=[{krd}] \
                 hedge_gap=[{hedge}]{unmatched_note}",
                gap(liability_macaulay, asset_macaulay),
                gap(liability_effective, asset_effective),
                liability_macaulay.map_or("none".to_string(), |v| format!("{v}")),
                liability_effective.map_or("none".to_string(), |v| format!("{v}")),
            ),
        });
    }

    /// Record that the par-shift effective-duration leg was configured but
    /// could not run for this firing (stochastic-effective-duration REQ-419,
    /// REQ-420). `reason` says which guard refused and why, so the reader does
    /// not have to open the spec to find out why a configured statistic is
    /// missing from the run.
    pub fn effective_duration_skipped(
        &self,
        block_id: &str,
        month: u32,
        basis: &str,
        reason: &str,
    ) {
        self.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::EffectiveDurationSkipped,
            context: DiagnosticContext::alm(block_id, month),
            message: format!(
                "par-shift effective duration skipped for basis '{basis}': {reason}; \
                 the Macaulay liability duration is unaffected"
            ),
        });
    }

    pub fn alm_reserve_failed(
        &self,
        block_id: &str,
        policy_id: &str,
        basis_name: &str,
        month: u32,
        error: &str,
    ) {
        self.record(Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::ReserveCalculationFailed,
            context: DiagnosticContext::alm_reserves(block_id, policy_id, month),
            message: format!("Inner-loop reserve failed for basis '{basis_name}': {error}"),
        });
    }

    /// Record that  bisection could not find an annual premium
    /// within the IRC §7702 GPT/CVAT cap that endows the policy (CV ≥ DB at
    /// maturity). The run continues; the projection uses the cap premium as a
    /// best-effort Level premium.
    ///
    /// Severity is  (not ) because the policy projection still
    /// completes — the solved premium is the highest §7702-permissible amount.
    pub fn warn_endowment_not_achievable(
        &self,
        block_id: &str,
        policy_id: &str,
        cap_premium: f64,
        final_residual: f64,
    ) {
        self.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::EndowmentNotAchievable,
            context: DiagnosticContext {
                component: Some(Component::ProjectionEngine),
                block_id: Some(block_id.to_string()),
                policy_id: Some(policy_id.to_string()),
                ..Default::default()
            },
            message: format!(
                "SolveToMaturity: endowment not achievable within §7702 cap                  (cap_premium={cap_premium:.2}, CV-DB residual at maturity={final_residual:.2}).                  Projection continues using cap premium as Level premium."
            ),
        });
    }

    /// Record that the lapse-prevention top-up was capped below the raw gap
    /// for a given policy-month.
    ///
    /// Emitted by callers that hold a [`DiagnosticCollector`] and have access
    /// to [`MonthlyPeriod`] data, by checking
    /// `period.lapse_prevention_gap > period.lapse_prevention_top_up`. The
    /// engine itself emits a structured `tracing::warn!` at each cap-binding
    /// month; this factory method is for callers that additionally want the
    /// signal in a collected [`DiagnosticCollector`] (e.g., integration tests
    /// and ALM-orchestrator post-processing).
    ///
    /// Severity `Warning`: the projection continues with the capped top-up;
    /// the policy may lapse if the shortfall is large enough (lapse check is
    /// the sole termination authority — impl-prsolve-008).
    ///
    /// # Arguments
    ///
    /// - `block_id`: the block identifier (empty string when called outside ALM).
    /// - `policy_id`: the policy identifier.
    /// - `month`: the 1-indexed projection month.
    /// - `gap`: the raw computed gap before the cap (>= cap).
    /// - `cap`: the monthly cap that was applied (`max_annual_top_up / 12`).
    /// - `shortfall`: `gap - cap`; the unmet portion of the premium needed.
    pub fn warn_lapse_prevention_cap_binding(
        &self,
        block_id: &str,
        policy_id: &str,
        month: u32,
        gap: f64,
        cap: f64,
        shortfall: f64,
    ) {
        self.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::LapsePreventionCapBinding,
            context: DiagnosticContext {
                component: Some(Component::ProjectionEngine),
                block_id: Some(block_id.to_string()),
                policy_id: Some(policy_id.to_string()),
                month: Some(month),
                ..Default::default()
            },
            message: format!(
                "Lapse-prevention cap binding at month {month}: \
                 gap={gap:.2} cap={cap:.2} shortfall={shortfall:.2}. \
                 Policy may lapse if shortfall is not funded externally."
            ),
        });
    }
}

impl Default for DiagnosticCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for DiagnosticCollector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let summary = self.summary();
        write!(f, "{}", summary)
    }
}

impl fmt::Debug for DiagnosticCollector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.count();
        f.debug_struct("DiagnosticCollector")
            .field("count", &count)
            .finish()
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_record_and_count() {
        let collector = DiagnosticCollector::new();
        assert_eq!(collector.count(), 0);
        assert!(!collector.has_errors());

        collector.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::MissingInnerLoopConfig,
            context: DiagnosticContext::default(),
            message: "test warning".to_string(),
        });

        assert_eq!(collector.count(), 1);
        assert!(!collector.has_errors());

        collector.record(Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::PolicyStepFailed,
            context: DiagnosticContext::default(),
            message: "test error".to_string(),
        });

        assert_eq!(collector.count(), 2);
        assert!(collector.has_errors());
    }

    #[test]
    fn count_at_severity() {
        let collector = DiagnosticCollector::new();

        collector.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::MissingInnerLoopConfig,
            context: DiagnosticContext::default(),
            message: "w1".to_string(),
        });
        collector.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::MissingInnerLoopConfig,
            context: DiagnosticContext::default(),
            message: "w2".to_string(),
        });
        collector.record(Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::PolicyStepFailed,
            context: DiagnosticContext::default(),
            message: "e1".to_string(),
        });

        assert_eq!(collector.count_at_severity(Severity::Warning), 2);
        assert_eq!(collector.count_at_severity(Severity::Error), 1);
        assert_eq!(collector.count_at_severity(Severity::Info), 0);
    }

    #[test]
    fn clone_shares_storage() {
        let collector = DiagnosticCollector::new();
        let clone = collector.clone();

        collector.record(Diagnostic {
            severity: Severity::Info,
            category: DiagnosticCategory::AssumptionOutOfRange,
            context: DiagnosticContext::default(),
            message: "from original".to_string(),
        });

        clone.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::NegativeAccountValue,
            context: DiagnosticContext::default(),
            message: "from clone".to_string(),
        });

        // Both see all diagnostics
        assert_eq!(collector.count(), 2);
        assert_eq!(clone.count(), 2);
    }

    #[test]
    fn thread_safety_with_rayon() {
        use rayon::prelude::*;

        let collector = DiagnosticCollector::new();
        let n = 1000;

        (0..n).into_par_iter().for_each(|i| {
            collector.record(Diagnostic {
                severity: if i % 2 == 0 {
                    Severity::Warning
                } else {
                    Severity::Error
                },
                category: DiagnosticCategory::PolicyStepFailed,
                context: DiagnosticContext {
                    policy_id: Some(format!("P{i}")),
                    ..Default::default()
                },
                message: format!("parallel diagnostic {i}"),
            });
        });

        assert_eq!(collector.count(), n);
        assert_eq!(collector.count_at_severity(Severity::Warning), n / 2);
        assert_eq!(collector.count_at_severity(Severity::Error), n / 2);
    }

    #[test]
    fn into_diagnostics_returns_all() {
        let collector = DiagnosticCollector::new();
        for i in 0..5 {
            collector.record(Diagnostic {
                severity: Severity::Info,
                category: DiagnosticCategory::AssumptionOutOfRange,
                context: DiagnosticContext::default(),
                message: format!("msg {i}"),
            });
        }

        let diagnostics = collector.into_diagnostics();
        assert_eq!(diagnostics.len(), 5);
    }

    #[test]
    fn snapshot_is_non_consuming() {
        let collector = DiagnosticCollector::new();
        collector.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::MissingProductKey,
            context: DiagnosticContext::default(),
            message: "snap".to_string(),
        });

        let snap = collector.snapshot();
        assert_eq!(snap.len(), 1);

        // Collector still usable
        collector.record(Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::ReserveCalculationFailed,
            context: DiagnosticContext::default(),
            message: "after snap".to_string(),
        });
        assert_eq!(collector.count(), 2);
    }

    #[test]
    fn summary_counts() {
        let collector = DiagnosticCollector::new();
        collector.record(Diagnostic {
            severity: Severity::Info,
            category: DiagnosticCategory::AssumptionOutOfRange,
            context: DiagnosticContext::default(),
            message: "i".to_string(),
        });
        collector.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::MissingInnerLoopConfig,
            context: DiagnosticContext::default(),
            message: "w".to_string(),
        });
        collector.record(Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::PolicyStepFailed,
            context: DiagnosticContext::default(),
            message: "e".to_string(),
        });
        collector.record(Diagnostic {
            severity: Severity::Critical,
            category: DiagnosticCategory::MissingProductKey,
            context: DiagnosticContext::default(),
            message: "c".to_string(),
        });

        let summary = collector.summary();
        assert_eq!(summary.info_count, 1);
        assert_eq!(summary.warning_count, 1);
        assert_eq!(summary.error_count, 1);
        assert_eq!(summary.critical_count, 1);
        assert_eq!(summary.total(), 4);
        assert_eq!(summary.by_category.len(), 4);
    }

    #[test]
    fn display_formatting() {
        let d = Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::PolicyStepFailed,
            context: DiagnosticContext::alm_policy("block_0", "P42", 6),
            message: "run_cycle failed".to_string(),
        };

        let s = d.to_string();
        assert!(s.contains("[ERROR]"));
        assert!(s.contains("PolicyStepFailed"));
        assert!(s.contains("block_0"));
        assert!(s.contains("P42"));
        assert!(s.contains("month=6"));
        assert!(s.contains("run_cycle failed"));
    }

    #[test]
    fn summary_display() {
        let summary = DiagnosticSummary {
            info_count: 0,
            warning_count: 3,
            error_count: 2,
            critical_count: 0,
            by_category: {
                let mut m = HashMap::new();
                m.insert(DiagnosticCategory::PolicyStepFailed, 2);
                m.insert(DiagnosticCategory::MissingInnerLoopConfig, 3);
                m
            },
        };

        let s = summary.to_string();
        assert!(s.contains("5 total"));
        assert!(s.contains("3 warning"));
        assert!(s.contains("2 error"));
    }

    #[test]
    fn alm_convenience_methods() {
        let collector = DiagnosticCollector::new();

        collector.alm_missing_product_key("b0", "P1", "UL_MISSING", 3);
        collector.alm_missing_config("b0", "P2", "UL_NOCONFIG", 3);
        collector.alm_policy_step_failed("b0", "P3", "UL_FAIL", 5, "no credited rate");
        collector.alm_reserve_failed("b0", "P4", "statutory", 12, "diverged");

        assert_eq!(collector.count(), 4);
        assert_eq!(collector.count_at_severity(Severity::Error), 3);
        assert_eq!(collector.count_at_severity(Severity::Warning), 1);

        let snap = collector.snapshot();
        assert_eq!(snap[0].category, DiagnosticCategory::MissingProductKey);
        assert_eq!(snap[1].category, DiagnosticCategory::MissingInnerLoopConfig);
        assert_eq!(snap[2].category, DiagnosticCategory::PolicyStepFailed);
        assert_eq!(
            snap[3].category,
            DiagnosticCategory::ReserveCalculationFailed
        );
    }

    #[test]
    fn projection_engine_convenience_methods() {
        let collector = DiagnosticCollector::new();
        let pid = uuid::Uuid::new_v4();
        let bid = uuid::Uuid::new_v4();

        collector.warn_assumption_out_of_range(pid, bid, "mortality_rate", 1.5, "[0.0, 1.0]");
        collector.warn_unexpected_result(pid, bid, "npv", f64::NAN, "finite value");
        collector.warn_negative_account_value(pid, bid, 12, -500.0);
        collector.warn_projection_truncated(pid, bid, "max months reached");
        collector.warn_unmapped_cash_flow(pid, bid, "Surrender", "UL_BASIC", "BLOCK_A");

        assert_eq!(collector.count(), 5);

        let snap = collector.snapshot();
        // Severity mapping: assumption→Warning, unexpected→Error, negative→Warning, truncated→Info, unmapped→Warning
        assert_eq!(snap[0].severity, Severity::Warning);
        assert_eq!(snap[0].category, DiagnosticCategory::AssumptionOutOfRange);
        assert_eq!(snap[1].severity, Severity::Error);
        assert_eq!(
            snap[1].category,
            DiagnosticCategory::UnexpectedCalculationResult
        );
        assert_eq!(snap[2].severity, Severity::Warning);
        assert_eq!(snap[2].category, DiagnosticCategory::NegativeAccountValue);
        assert_eq!(snap[2].context.month, Some(12));
        assert_eq!(snap[3].severity, Severity::Info);
        assert_eq!(snap[3].category, DiagnosticCategory::ProjectionTruncated);
        assert_eq!(snap[4].severity, Severity::Warning);
        assert_eq!(
            snap[4].category,
            DiagnosticCategory::UnmappedCashFlowCategory
        );

        // All should have ProjectionEngine component
        for d in &snap {
            assert_eq!(d.context.component, Some(Component::ProjectionEngine));
            assert_eq!(d.context.policy_id.as_deref(), Some(&pid.to_string()[..]));
            assert_eq!(d.context.block_id.as_deref(), Some(&bid.to_string()[..]));
        }
    }

    #[test]
    fn emit_to_tracing_does_not_panic() {
        let collector = DiagnosticCollector::new();
        collector.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::MissingInnerLoopConfig,
            context: DiagnosticContext::alm("block_0", 3),
            message: "test tracing emission".to_string(),
        });
        collector.record(Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::PolicyStepFailed,
            context: DiagnosticContext::alm_policy("block_0", "P1", 5),
            message: "test error emission".to_string(),
        });
        // Should not panic even without a tracing subscriber
        collector.emit_to_tracing();
    }

    #[test]
    fn with_tracing_constructor() {
        let collector = DiagnosticCollector::with_tracing();
        // Should not panic — emits tracing event on each record
        collector.record(Diagnostic {
            severity: Severity::Info,
            category: DiagnosticCategory::AssumptionOutOfRange,
            context: DiagnosticContext::default(),
            message: "live emission test".to_string(),
        });
        assert_eq!(collector.count(), 1);
    }

    #[test]
    fn projection_context_constructor() {
        let ctx = DiagnosticContext::projection("pol-123", "blk-456");
        assert_eq!(ctx.component, Some(Component::ProjectionEngine));
        assert_eq!(ctx.policy_id.as_deref(), Some("pol-123"));
        assert_eq!(ctx.block_id.as_deref(), Some("blk-456"));
        assert!(ctx.month.is_none());
        assert!(ctx.phase.is_none());
    }

    #[test]
    fn alm_nlg_failure_records_warning_with_full_context() {
        let collector = DiagnosticCollector::new();
        collector.alm_nlg_failure("BLK_A", "P1", 24);
        let snap = collector.snapshot();
        assert_eq!(snap.len(), 1);
        let d = &snap[0];
        assert_eq!(d.severity, Severity::Warning);
        assert_eq!(d.category, DiagnosticCategory::NlgFailure);
        assert_eq!(d.context.block_id.as_deref(), Some("BLK_A"));
        assert_eq!(d.context.policy_id.as_deref(), Some("P1"));
        assert_eq!(d.context.month, Some(24));
        assert_eq!(d.context.component, Some(Component::AlmOrchestrator));
    }

    #[test]
    fn alm_tax7702_violation_records_warning_with_full_context() {
        let collector = DiagnosticCollector::new();
        collector.alm_tax7702_violation("BLK_B", "P9", 36);
        let snap = collector.snapshot();
        assert_eq!(snap.len(), 1);
        let d = &snap[0];
        assert_eq!(d.severity, Severity::Warning);
        assert_eq!(d.category, DiagnosticCategory::Tax7702Violation);
        assert_eq!(d.context.block_id.as_deref(), Some("BLK_B"));
        assert_eq!(d.context.policy_id.as_deref(), Some("P9"));
        assert_eq!(d.context.month, Some(36));
    }

    #[test]
    fn nlg_and_tax7702_categories_display_as_expected() {
        // Pinned strings — these become the `category` column value in
        // ClickHouse, the Go-side `Category` field on
        // `BlockDiagnosticRow`, and the `category` URL parameter on
        // any future per-category drill-throughs. Changing them is a
        // breaking schema change.
        assert_eq!(format!("{}", DiagnosticCategory::NlgFailure), "NlgFailure");
        assert_eq!(
            format!("{}", DiagnosticCategory::Tax7702Violation),
            "Tax7702Violation"
        );
    }

    // -------------------------------------------------------------------------
    // warn_lapse_prevention_cap_binding (impl-prsolve-012)
    // -------------------------------------------------------------------------

    /// Verify that `warn_lapse_prevention_cap_binding` records a Warning
    /// diagnostic with the correct category, context, and message fields.
    #[test]
    fn warn_lapse_prevention_cap_binding_records_correct_fields() {
        let collector = DiagnosticCollector::new();
        collector.warn_lapse_prevention_cap_binding(
            "BLK_C",  // block_id
            "POL-42", // policy_id
            27,       // month
            250.0,    // gap
            100.0,    // cap
            150.0,    // shortfall
        );

        let snap = collector.snapshot();
        assert_eq!(snap.len(), 1);
        let d = &snap[0];

        assert_eq!(d.severity, Severity::Warning);
        assert_eq!(d.category, DiagnosticCategory::LapsePreventionCapBinding);
        assert_eq!(d.context.component, Some(Component::ProjectionEngine));
        assert_eq!(d.context.block_id.as_deref(), Some("BLK_C"));
        assert_eq!(d.context.policy_id.as_deref(), Some("POL-42"));
        assert_eq!(d.context.month, Some(27));

        // Message must contain the key numeric fields for audit/grep usage.
        assert!(
            d.message.contains("250.00"),
            "Message must include gap amount: {}",
            d.message
        );
        assert!(
            d.message.contains("100.00"),
            "Message must include cap amount: {}",
            d.message
        );
        assert!(
            d.message.contains("150.00"),
            "Message must include shortfall: {}",
            d.message
        );
    }

    /// Verify the category Display string is pinned (ClickHouse schema contract).
    #[test]
    fn lapse_prevention_cap_binding_category_displays_as_expected() {
        assert_eq!(
            format!("{}", DiagnosticCategory::LapsePreventionCapBinding),
            "LapsePreventionCapBinding",
        );
    }

    #[test]
    fn rollup_scenario_diagnostics_deduplicates_affected_policies_and_merges_across_scenarios() {
        let block_policies = HashMap::from([(
            "BLK_A".to_string(),
            vec!["POL_1".to_string(), "POL_2".to_string()],
        )]);
        let s0_diags = vec![
            Diagnostic {
                severity: Severity::Error,
                category: DiagnosticCategory::ReserveCalculationFailed,
                context: DiagnosticContext::alm_reserves("BLK_A", "POL_1", 12),
                message: "statutory basis failed".to_string(),
            },
            Diagnostic {
                severity: Severity::Error,
                category: DiagnosticCategory::ReserveCalculationFailed,
                context: DiagnosticContext::alm_reserves("BLK_A", "POL_1", 12),
                message: "gaap basis failed".to_string(),
            },
        ];
        let (r0, failed0) = rollup_scenario_diagnostics(&s0_diags, Some(&block_policies));
        assert_eq!(failed0.len(), 1);
        assert!(failed0.contains("POL_1"));
        assert_eq!(r0.error_count, 2);
        assert_eq!(
            r0.categories["ReserveCalculationFailed"].affected_policy_scenario_pairs,
            1
        );

        // Scenario 1: whole-block error without explicit policy IDs attributes all policies in BLK_A.
        let s1_diags = vec![Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::AssetModelMissing,
            context: DiagnosticContext::alm("BLK_A", 0),
            message: "missing asset model".to_string(),
        }];
        let (r1, failed1) = rollup_scenario_diagnostics(&s1_diags, Some(&block_policies));
        assert_eq!(failed1.len(), 2);
        assert_eq!(r1.error_count, 1);

        let merged = merge_scenario_rollups([&r0, &r1]);
        assert_eq!(merged.error_count, 3);
        assert_eq!(
            merged.categories["ReserveCalculationFailed"].affected_policy_scenario_pairs,
            1
        );
        assert_eq!(
            merged.categories["AssetModelMissing"].affected_policy_scenario_pairs,
            2
        );
    }

    #[test]
    fn monthly_diagnostic_counts_preserve_totals_and_severity() {
        use DiagnosticCategory::NlgFailure as Nlg;
        let c = DiagnosticCollector::new();
        c.alm_nlg_failure("BLK_A", "P1", 1);
        c.record_monthly_diagnostic_count(
            "BLK_A",
            1,
            Nlg,
            Severity::Warning,
            2,
            &["P1".into(), "P2".into()],
        );
        c.record_monthly_diagnostic_count("BLK_A", 2, Nlg, Severity::Error, 3, &["P1".into()]);
        assert_eq!(c.counts_by_category()[&Nlg], 5);
        let (diags, monthly) = (c.snapshot(), c.snapshot_monthly_counts());
        let (mut rollup, failed) = rollup_scenario_diagnostics(&diags, None);
        assert!(failed.is_empty());
        apply_monthly_diagnostic_counts(&mut rollup, &monthly);
        let nlg = &rollup.categories["NlgFailure"];
        assert_eq!(
            (
                nlg.warning_count,
                nlg.error_count,
                rollup.warning_count,
                rollup.error_count
            ),
            (1, 4, 1, 4)
        );
        let mut degs = BTreeMap::from([("NlgFailure".to_string(), 1)]);
        apply_monthly_counts_to_degradations(&mut degs, &monthly);
        assert_eq!(degs["NlgFailure"], 5);
    }

    #[test]
    fn monthly_diagnostic_counts_strs_dedup_and_cap() {
        use DiagnosticCategory::NlgFailure as Nlg;
        let c = DiagnosticCollector::new();
        c.record_monthly_diagnostic_count_strs(
            "BLK_S",
            1,
            Nlg,
            Severity::Warning,
            8,
            &["P1", "P2", "P1", "P3", "P4", "P5", "P6", "P7"],
        );
        let monthly = c.snapshot_monthly_counts();
        let bucket = &monthly[&("BLK_S".into(), 1, Nlg)];
        assert_eq!(bucket.count, 8);
        assert_eq!(bucket.sample_policy_ids, vec!["P1", "P2", "P3", "P4", "P5"]);
        assert_eq!(
            bucket.sample_policy_ids.len(),
            MAX_MONTHLY_SAMPLE_POLICY_IDS
        );
    }
}
