//! Semantic runtime and compile-time backstops for ALM stochastic reserves.
//!
//! Three structural invariants live here so correctness does not rely solely on
//! syntactic lints or easy-case unit tests:
//!
//! 1. **Typed kernel-refusal → fallback capability table**
//!    ([`KernelRefusalReason`], [`fallback_capability`]): replaces bare `&str`
//!    refusal messages with an exhaustive enum mapped against what each family's
//!    `FullEngine` destination actually supports. Any unsupported `TrackedGap`
//!    emits a loud `Severity::Error` diagnostic at runtime instead of silently
//!    routing to a fallback that ignores the same feature.
//! 2. **Block-month stochastic reserve completeness check**
//!    ([`StochasticCoverageTracker`], [`CompletenessReport`]): verifies at the
//!    end of every block-month that each active in-force firing stochastic
//!    contract has a finite reserve on every requested basis **exactly once**
//!    (catching silent drops, fallthroughs, and double-counts regardless of
//!    which kernel or fallback path executed).
//! 3. **Shared awkward heterogeneous test fixture** (`awkward_fixture`,
//!    `#[cfg(test)]`): mixed issue ages, select mortality, duration-varying
//!    lapse, `inforce < 1.0`, non-zero withdrawal utilization, prior
//!    withdrawals, and `>256`-policy workgroup-boundary sizing.

use std::collections::{BTreeMap, HashMap};

use crate::alm::types::{ContractState, PolicyStateEntry};
use crate::diagnostics::{
    Diagnostic, DiagnosticCategory, DiagnosticCollector, DiagnosticContext, Severity,
};
use flexible_engine::InnerLoopConfig;

/// Stochastic GPU kernel family whose refusal routes to a `FullEngine` path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StochasticKernelFamily {
    UlStandard,
    VariableAnnuity,
    Rila,
    Iul,
}

impl StochasticKernelFamily {
    pub const ALL: [Self; 4] = [
        Self::UlStandard,
        Self::VariableAnnuity,
        Self::Rila,
        Self::Iul,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::UlStandard => "KernelId::UlStandard",
            Self::VariableAnnuity => "KernelId::VariableAnnuity",
            Self::Rila => "KernelId::Rila",
            Self::Iul => "KernelId::Iul",
        }
    }

    /// Stable snake_case telemetry key used in [`actuarial_math::common::GpuRoutingReport`].
    pub const fn key(self) -> &'static str {
        match self {
            Self::UlStandard => "ul_standard",
            Self::VariableAnnuity => "variable_annuity",
            Self::Rila => "rila",
            Self::Iul => "iul",
        }
    }
}

/// Stable, typed reason a firing `(family, basis)` unit did not execute on GPU (`#751`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpuRoutingRefusal {
    HorizonFullEngine,
    IneligibleMechanic(&'static str),
    MixedFamilyBlock,
    DispatchFailed,
    GpuNotCompiled,
    IncompleteDispatch,
}

impl GpuRoutingRefusal {
    /// Canonical snake_case key serialized in `GpuBasisRouting::refused`.
    pub fn key(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::HorizonFullEngine => std::borrow::Cow::Borrowed("horizon_full_engine"),
            Self::IneligibleMechanic(literal) => {
                std::borrow::Cow::Owned(format!("ineligible_mechanic:{literal}"))
            }
            Self::MixedFamilyBlock => std::borrow::Cow::Borrowed("mixed_family_block"),
            Self::DispatchFailed => std::borrow::Cow::Borrowed("dispatch_failed"),
            Self::GpuNotCompiled => std::borrow::Cow::Borrowed("gpu_not_compiled"),
            Self::IncompleteDispatch => std::borrow::Cow::Borrowed("incomplete_dispatch"),
        }
    }
}

/// Typed reason a simplified GPU kernel refuses a block and routes it to
/// `FullEngine`.
///
/// Adding a new variant forces an exhaustive update to [`fallback_capability`]
/// so a kernel can never silently route a feature to a fallback path that also
/// ignores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum KernelRefusalReason {
    CompanyExpenses,
    InflatedCompanyExpenses,
    AdjustedCompanyExpenses,
    DurationVaryingCompanyExpenses,
    NonFlatCompanyExpenses,
    Commissions,
    SpotOrPerStepDiscountCurves,
    GenerationalMortalityImprovement,
    CustomReserveFn,
    MissingTableLookup,
    HeterogeneousCellTable,
    HeterogeneousStochasticSettings,
    UnsupportedProductMechanic,
    MixedProductFamilyBlock,
    NonEquityIndexBinding,
    RecipeFloorStack,
}

impl KernelRefusalReason {
    pub const ALL: [Self; 16] = [
        Self::CompanyExpenses,
        Self::InflatedCompanyExpenses,
        Self::AdjustedCompanyExpenses,
        Self::DurationVaryingCompanyExpenses,
        Self::NonFlatCompanyExpenses,
        Self::Commissions,
        Self::SpotOrPerStepDiscountCurves,
        Self::GenerationalMortalityImprovement,
        Self::CustomReserveFn,
        Self::MissingTableLookup,
        Self::HeterogeneousCellTable,
        Self::HeterogeneousStochasticSettings,
        Self::UnsupportedProductMechanic,
        Self::MixedProductFamilyBlock,
        Self::NonEquityIndexBinding,
        Self::RecipeFloorStack,
    ];

    /// Exhaustive snake_case telemetry key for `ineligible_mechanic:<key>` (`#751`).
    pub const fn key(self) -> &'static str {
        match self {
            Self::CompanyExpenses => "company_expenses",
            Self::InflatedCompanyExpenses => "inflated_company_expenses",
            Self::AdjustedCompanyExpenses => "adjusted_company_expenses",
            Self::DurationVaryingCompanyExpenses => "duration_varying_company_expenses",
            Self::NonFlatCompanyExpenses => "non_flat_company_expenses",
            Self::Commissions => "commissions",
            Self::SpotOrPerStepDiscountCurves => "spot_or_per_step_discount_curves",
            Self::GenerationalMortalityImprovement => "generational_mortality_improvement",
            Self::CustomReserveFn => "custom_reserve_fn",
            Self::MissingTableLookup => "missing_table_lookup",
            Self::HeterogeneousCellTable => "heterogeneous_cell_table",
            Self::HeterogeneousStochasticSettings => "heterogeneous_stochastic_settings",
            Self::UnsupportedProductMechanic => "unsupported_product_mechanic",
            Self::MixedProductFamilyBlock => "mixed_product_family_block",
            Self::NonEquityIndexBinding => "non_equity_index_binding",
            Self::RecipeFloorStack => "recipe_floor_stack",
        }
    }

    /// Human-readable refusal description (preserved for diagnostic matching).
    pub const fn message(self) -> &'static str {
        match self {
            Self::CompanyExpenses => "company expense schedules are unmodeled on indexed kernel",
            Self::InflatedCompanyExpenses => "inflated VA company expenses require FullEngine",
            Self::AdjustedCompanyExpenses => "adjusted VA company expenses require FullEngine",
            Self::DurationVaryingCompanyExpenses => {
                "duration-varying VA company expenses require FullEngine"
            }
            Self::NonFlatCompanyExpenses => {
                "non-flat VA company expense columns require FullEngine"
            }
            Self::Commissions => "commissions are unmodeled on indexed kernel",
            Self::SpotOrPerStepDiscountCurves => {
                "spot/per-step discount curves are unmodeled on indexed kernel"
            }
            Self::GenerationalMortalityImprovement => {
                "generational mortality improvement requires FullEngine"
            }
            Self::CustomReserveFn => "custom reserve_fn closure requires FullEngine",
            Self::MissingTableLookup => "active-horizon mortality or lapse lookup missing",
            Self::HeterogeneousCellTable => "heterogeneous cell table requires FullEngine",
            Self::HeterogeneousStochasticSettings => {
                "heterogeneous stochastic settings require FullEngine"
            }
            Self::UnsupportedProductMechanic => "unsupported product mechanic requires FullEngine",
            Self::MixedProductFamilyBlock => "mixed product-family block requires FullEngine",
            Self::NonEquityIndexBinding => "non-equity index binding requires FullEngine",
            Self::RecipeFloorStack => "recipe floor stack requires FullEngine",
        }
    }
}

/// Whether the destination `FullEngine` path for a given kernel family actually
/// implements a refused feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackSupport {
    /// Destination `FullEngine` path models this feature faithfully.
    Supported,
    /// Known gap tracked in an explicit GitHub issue. When triggered at runtime,
    /// [`record_fallback_gap_if_any`] emits a loud `Severity::Error` diagnostic
    /// so the gap is never silent.
    TrackedGap {
        issue: &'static str,
        detail: &'static str,
    },
}

/// Exhaustive capability matrix mapping `(kernel_family, refusal_reason)` to
/// whether the destination `FullEngine` path supports the refused feature.
///
/// No wildcard `_ =>` arm is permitted here: adding a kernel family or refusal
/// reason fails compilation until fallback support is explicitly declared.
pub const fn fallback_capability(
    family: StochasticKernelFamily,
    reason: KernelRefusalReason,
) -> FallbackSupport {
    use FallbackSupport::Supported;
    use KernelRefusalReason::*;
    use StochasticKernelFamily::*;

    match (family, reason) {
        // Supported destination paths (exhaustive per family & reason — zero
        // remaining #496 H3/H4 fallback gaps).
        (
            UlStandard | Iul | VariableAnnuity | Rila,
            CompanyExpenses
            | InflatedCompanyExpenses
            | AdjustedCompanyExpenses
            | DurationVaryingCompanyExpenses
            | NonFlatCompanyExpenses
            | Commissions
            | SpotOrPerStepDiscountCurves
            | GenerationalMortalityImprovement
            | CustomReserveFn
            | MissingTableLookup
            | HeterogeneousCellTable
            | HeterogeneousStochasticSettings
            | UnsupportedProductMechanic
            | MixedProductFamilyBlock
            | NonEquityIndexBinding
            | RecipeFloorStack,
        ) => Supported,
    }
}

/// Emit a loud `Severity::Error` diagnostic if a kernel refuses a block for a
/// feature whose destination `FullEngine` path is a [`FallbackSupport::TrackedGap`].
pub(super) fn record_fallback_gap_if_any(
    collector: &DiagnosticCollector,
    family: StochasticKernelFamily,
    reason: KernelRefusalReason,
    block_id: &str,
    alm_month: u32,
    basis_name: &str,
) {
    if let FallbackSupport::TrackedGap { issue, detail } = fallback_capability(family, reason) {
        collector.record(Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::ReserveCalculationFailed,
            context: DiagnosticContext::alm(block_id, alm_month),
            message: format!(
                "{} refused block '{}' basis '{}' ({}) to FullEngine, but destination \
                 capability gap exists ({issue}): {detail} (fallback_capability_gap)",
                family.label(),
                block_id,
                basis_name,
                reason.message(),
            ),
        });
    }
}

/// Result of checking block-month stochastic reserve completeness.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct CompletenessReport {
    /// Firing `(policy, basis)` pairs that received zero stochastic reserve coverage.
    pub missed: Vec<(String, String)>,
    /// `(policy, basis)` pairs that were valued more than once across dispatch paths.
    pub double_counted: Vec<(String, String, usize)>,
    /// Requested firing stochastic bases whose final block total was missing or non-finite.
    pub non_finite_bases: Vec<String>,
}

impl CompletenessReport {
    #[cfg(test)]
    pub fn is_clean(&self) -> bool {
        self.missed.is_empty() && self.double_counted.is_empty() && self.non_finite_bases.is_empty()
    }
}

/// Tracks per-`(policy_idx, basis_name)` stochastic reserve coverage across all
/// dispatch paths in `AlmOrchestrator::compute_block_reserves_impl`.
///
/// Zero heap allocations on purely deterministic runs (`active == false`).
pub(super) struct StochasticCoverageTracker<'a> {
    active: bool,
    policies: &'a [PolicyStateEntry],
    policy_idx_by_id: Option<HashMap<&'a str, usize>>,
    bases: Vec<String>,
    basis_slots: HashMap<String, usize>,
    initial_bases: usize,
    flat_counts: Vec<usize>,
    overflow: HashMap<(usize, usize), usize>,
    basis_covered: Vec<bool>,
}

fn frequency_has_prior_firing(freq: &flexible_engine::InnerLoopFrequency, alm_month: u32) -> bool {
    if alm_month == 0 {
        return false;
    }
    match freq {
        flexible_engine::InnerLoopFrequency::Monthly
        | flexible_engine::InnerLoopFrequency::Annual
        | flexible_engine::InnerLoopFrequency::WindowThenAnniversary { .. } => true,
        flexible_engine::InnerLoopFrequency::EveryN(n) => *n > 0,
        flexible_engine::InnerLoopFrequency::Schedule(months) => {
            months.iter().any(|&m| m < alm_month)
        }
    }
}

impl<'a> StochasticCoverageTracker<'a> {
    pub fn new(
        policies: &'a [PolicyStateEntry],
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
    ) -> Self {
        let active = inner_loop_configs
            .values()
            .any(|cfg| cfg.stochastic.is_some());
        if !active {
            return Self {
                active: false,
                policies,
                policy_idx_by_id: None,
                bases: Vec::new(),
                basis_slots: HashMap::new(),
                initial_bases: 0,
                flat_counts: Vec::new(),
                overflow: HashMap::new(),
                basis_covered: Vec::new(),
            };
        }
        let mut bases: Vec<String> = inner_loop_configs
            .values()
            .flat_map(|cfg| cfg.valuations.iter().map(|v| v.basis_name.clone()))
            .collect();
        bases.sort();
        bases.dedup();
        let initial_bases = bases.len();
        let basis_slots: HashMap<String, usize> = bases
            .iter()
            .enumerate()
            .map(|(i, b)| (b.clone(), i))
            .collect();
        let flat_counts = vec![0; policies.len().saturating_mul(initial_bases)];
        let basis_covered = vec![false; initial_bases];
        Self {
            active: true,
            policies,
            policy_idx_by_id: None,
            bases,
            basis_slots,
            initial_bases,
            flat_counts,
            overflow: HashMap::new(),
            basis_covered,
        }
    }

    #[inline]
    pub fn basis_slot(&self, basis_name: &str) -> Option<usize> {
        self.basis_slots.get(basis_name).copied()
    }

    #[inline]
    pub fn record_by_idx_slot(&mut self, policy_idx: usize, slot: usize) {
        if !self.active {
            return;
        }
        if let Some(cov) = self.basis_covered.get_mut(slot) {
            *cov = true;
        }
        if policy_idx < self.policies.len() && slot < self.initial_bases {
            self.flat_counts[policy_idx * self.initial_bases + slot] += 1;
        } else {
            *self.overflow.entry((policy_idx, slot)).or_insert(0) += 1;
        }
    }

    pub fn record_by_idx(&mut self, policy_idx: usize, basis_name: &str) {
        if !self.active {
            return;
        }
        let slot = if let Some(&s) = self.basis_slots.get(basis_name) {
            s
        } else {
            let s = self.bases.len();
            self.bases.push(basis_name.to_string());
            self.basis_slots.insert(basis_name.to_string(), s);
            self.basis_covered.push(false);
            s
        };
        self.record_by_idx_slot(policy_idx, slot);
    }

    pub fn record_by_id(&mut self, policy_id: &str, basis_name: &str) {
        if !self.active {
            return;
        }
        let map = self.policy_idx_by_id.get_or_insert_with(|| {
            let mut m = HashMap::with_capacity(self.policies.len());
            for (idx, entry) in self.policies.iter().enumerate() {
                m.insert(entry.policy_id.as_str(), idx);
            }
            m
        });
        if let Some(&idx) = map.get(policy_id) {
            self.record_by_idx(idx, basis_name);
        }
    }

    #[inline]
    fn count_at(&self, policy_idx: usize, slot: usize) -> usize {
        if policy_idx < self.policies.len() && slot < self.initial_bases {
            self.flat_counts[policy_idx * self.initial_bases + slot]
        } else {
            self.overflow.get(&(policy_idx, slot)).copied().unwrap_or(0)
        }
    }

    /// Verify that every active in-force firing stochastic contract received
    /// exactly one reserve on every requested basis and that every covered
    /// stochastic basis total in `total_reserves` is present and finite.
    #[expect(clippy::too_many_arguments)]
    pub fn verify_and_record_diagnostics(
        &self,
        policies: &[PolicyStateEntry],
        alm_month: u32,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
        has_factor_values: bool,
        has_risk_free_rate: bool,
        total_reserves: &HashMap<String, f64>,
        block_id: &str,
        collector: &DiagnosticCollector,
    ) -> CompletenessReport {
        let mut report = CompletenessReport::default();
        if !self.active {
            return report;
        }

        let mut expected_bases: BTreeMap<&str, usize> = BTreeMap::new();

        for (idx, entry) in policies.iter().enumerate() {
            if !entry.state.is_inforce() {
                continue;
            }
            let Some(cfg) = inner_loop_configs.get(&entry.product_key) else {
                continue;
            };
            if cfg.stochastic.is_none() {
                continue;
            }
            let fires_now = cfg
                .frequency
                .should_fire_for(alm_month, entry.state.policy_month);
            let carries_now = !fires_now && frequency_has_prior_firing(&cfg.frequency, alm_month);
            if !fires_now && !carries_now {
                continue;
            }
            // Stochastic UL/RILA/IUL require outer CIR `factor_values`; VA can
            // also fire from outer `risk_free_rate` alone.
            let is_da = matches!(entry.contract, ContractState::DeferredAnnuity { .. });
            let can_fire_stochastic = has_factor_values || (is_da && has_risk_free_rate);
            if !can_fire_stochastic {
                continue;
            }
            for valuation in &cfg.valuations {
                let basis = valuation.basis_name.as_str();
                *expected_bases.entry(basis).or_insert(0) += 1;
                let count = self
                    .basis_slots
                    .get(basis)
                    .map_or(0, |&slot| self.count_at(idx, slot));
                if count == 0 {
                    report
                        .missed
                        .push((entry.policy_id.clone(), basis.to_string()));
                } else if count > 1 {
                    report
                        .double_counted
                        .push((entry.policy_id.clone(), basis.to_string(), count));
                }
            }
        }

        // Also catch any unexpected double-count even on non-expected entries.
        let mut record_unexpected_dup = |idx: usize, slot: usize, count: usize| {
            let pol_id = policies
                .get(idx)
                .map_or("<unknown>", |p| p.policy_id.as_str());
            let basis = self.bases.get(slot).map_or("<unknown>", String::as_str);
            if !report
                .double_counted
                .iter()
                .any(|(p, b, _)| p == pol_id && b == basis)
            {
                report
                    .double_counted
                    .push((pol_id.to_string(), basis.to_string(), count));
            }
        };
        for (flat_idx, &count) in self.flat_counts.iter().enumerate() {
            if count > 1
                && let Some(idx) = flat_idx.checked_div(self.initial_bases)
            {
                let slot = flat_idx % self.initial_bases;
                record_unexpected_dup(idx, slot, count);
            }
        }
        for (&(idx, slot), &count) in &self.overflow {
            if count > 1 {
                record_unexpected_dup(idx, slot, count);
            }
        }
        report
            .double_counted
            .sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        for basis in expected_bases.keys() {
            let covered_any = self
                .basis_slots
                .get(*basis)
                .is_some_and(|&slot| self.basis_covered[slot]);
            if covered_any {
                match total_reserves.get(*basis) {
                    Some(&val) if val.is_finite() => {}
                    _ => report.non_finite_bases.push((*basis).to_string()),
                }
            }
        }

        if !report.double_counted.is_empty() {
            let sample: Vec<String> = report
                .double_counted
                .iter()
                .take(5)
                .map(|(p, b, c)| format!("{p}:{b} (x{c})"))
                .collect();
            collector.record(Diagnostic {
                severity: Severity::Error,
                category: DiagnosticCategory::ReserveCalculationFailed,
                context: DiagnosticContext::alm(block_id, alm_month).with_affected_policies(
                    report.double_counted.iter().map(|(p, _, _)| p.as_str()),
                ),
                message: format!(
                    "block '{block_id}' month {alm_month}: {} firing stochastic (policy, basis) \
                     pair(s) double-counted across reserve dispatch paths [{}] \
                     (stochastic_reserve_double_count)",
                    report.double_counted.len(),
                    sample.join(", "),
                ),
            });
            debug_assert!(
                report.double_counted.is_empty(),
                "stochastic_reserve_double_count on block '{block_id}' month {alm_month}: {:?}",
                report.double_counted
            );
        }

        if !report.missed.is_empty() {
            let sample: Vec<String> = report
                .missed
                .iter()
                .take(5)
                .map(|(p, b)| format!("{p}:{b}"))
                .collect();
            collector.record(Diagnostic {
                severity: Severity::Error,
                category: DiagnosticCategory::ReserveCalculationFailed,
                context: DiagnosticContext::alm(block_id, alm_month)
                    .with_affected_policies(report.missed.iter().map(|(p, _)| p.as_str())),
                message: format!(
                    "block '{block_id}' month {alm_month}: {} active in-force firing stochastic \
                     (policy, basis) pair(s) received no reserve [{}] \
                     (stochastic_reserve_completeness_missing)",
                    report.missed.len(),
                    sample.join(", "),
                ),
            });
        }

        if !report.non_finite_bases.is_empty() {
            collector.record(Diagnostic {
                severity: Severity::Error,
                category: DiagnosticCategory::ReserveCalculationFailed,
                context: DiagnosticContext::alm(block_id, alm_month).with_affected_policies(
                    policies
                        .iter()
                        .filter(|e| e.state.is_inforce())
                        .map(|e| e.policy_id.as_str()),
                ),
                message: format!(
                    "block '{block_id}' month {alm_month}: stochastic basis total missing or \
                     non-finite [{}] (stochastic_reserve_non_finite)",
                    report.non_finite_bases.join(", "),
                ),
            });
        }

        report
    }
}

#[cfg(test)]
pub(super) mod awkward_fixture {
    //! Shared awkward heterogeneous test fixtures for ALM kernels and fallbacks.
    //!
    //! Deliberately avoids easy at-issue defaults: mixes issue ages (42/53/64),
    //! uses select-and-ultimate mortality and duration-varying lapse tables,
    //! sets `inforce < 1.0` (0.50/0.75/0.90/1.00), non-zero
    //! `withdrawal_utilization` (0.35), prior withdrawals on in-force riders,
    //! and supports `>256` policies for GPU workgroup/chunk boundaries.

    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;

    use actuarial_math::annuity::{
        BenefitBaseGrowth, DeferredAnnuityTemplate, FeeBasis, FeeFrequency, GmdbSpec, GmmbSpec,
        RilaCrediting, RilaStrategy, RilaTemplate, SeparateAccountOption, VaProductTemplate,
    };
    use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
    use actuarial_math::gpvad::ReserveModelTier;
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };
    use actuarial_math::policy_month::deferred_annuity::{CreditState, DeferredAnnuityState};
    use actuarial_math::scenario::asset_class::AssetClass;
    use actuarial_math::scenario::config::ScenarioConfig;
    use actuarial_math::scenario::equity_classes::{
        AssetClassReturnModel, AssetClassSpec, MultiAssetClassConfig,
    };
    use chrono::NaiveDate;
    use flexible_engine::commission_category::{CommissionCategory, CommissionDurationRow};
    use flexible_engine::inner_loop::{
        InnerLoopConfig, InnerLoopFrequency, InnerLoopValuation, StochasticInnerConfig,
    };
    use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState};

    use crate::alm::asset_model::{AssetModel, SimpleAssetModel};
    use crate::alm::block_product::{BlockProduct, DeferredAnnuityBlockProduct};
    use crate::alm::credited_rate::{CreditedRateStrategy, PriorMonthEarned};
    use crate::alm::reserve_dispatch::LocalDispatcher;
    use crate::alm::types::{
        AlmRunConfig, AssetPortfolio, BlockState, ContractState, EconomicScenario,
        MonthlyEconomicData, PolicyStateEntry,
    };
    use crate::alm::{AlmOrchestrator, AlmParallelConfig};
    use crate::diagnostics::Diagnostic;

    /// Non-flat select-and-ultimate mortality covering ages 20..=124 and policy
    /// years 1..=102 (distinct select factors in years 1..=10 so issue age matters).
    pub fn select_mortality_table() -> MortalityAssumptionSet {
        let min_age = 20_u32;
        let max_age = 124_u32;
        let num_ages = (max_age - min_age + 1) as usize;
        let max_py = 102_usize;
        let mut rates = vec![0.0_f64; num_ages * max_py];
        for age_idx in 0..num_ages {
            let issue_age = min_age + (age_idx as u32);
            for py_idx in 0..max_py {
                let yr = (py_idx + 1) as u32;
                let att = (issue_age + yr - 1).min(120);
                let base_q = (0.0008 * 1.085_f64.powf((att.saturating_sub(20)) as f64)).min(0.95);
                let select_mult = if yr <= 10 {
                    0.55 + 0.045 * (yr as f64)
                } else {
                    1.0
                };
                rates[age_idx * max_py + py_idx] = (base_q * select_mult).clamp(1e-5, 1.0);
            }
        }
        let table = MortalityTable::new(rates, min_age, max_age, max_py as u32, 0);
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &table,
            &[],
        ))
    }

    /// Non-flat duration-varying lapse table with a year-7 surrender-charge cliff.
    pub fn non_flat_lapse_table() -> LapseTable {
        let rates: Vec<f64> = (1_u32..=60)
            .map(|yr| match yr {
                1..=3 => 0.025,
                4..=6 => 0.045,
                7 => 0.14,
                _ => 0.06,
            })
            .collect();
        LapseTable::new_simple(
            rates,
            LapseMetadata::new(
                "Awkward_Lapse".into(),
                "Unit Test".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            60,
        )
        .expect("valid lapse table")
    }

    pub fn awkward_stochastic_config(
        num_scenarios: u32,
        months: u32,
        cte_level: f64,
    ) -> StochasticInnerConfig {
        let mut template = ScenarioConfig::goes_style_prescribed();
        template.num_scenarios = num_scenarios;
        template.projection_months = months;
        template.equity = None;
        template.asset_classes = Some(MultiAssetClassConfig {
            classes: vec![AssetClassSpec {
                class: AssetClass::Equity,
                model: AssetClassReturnModel::Gbm {
                    mu: 0.04,
                    sigma: 0.22,
                },
                correlation_with_factors: [-0.2, 0.0, 0.0],
                initial_value: 1.0,
            }],
            class_correlations: vec![vec![1.0]],
        });
        StochasticInnerConfig {
            scenario_template: template,
            num_scenarios,
            cte_level,
            seed: 2026_0505,
        }
    }

    pub fn test_outer_econ(months: u32) -> EconomicScenario {
        EconomicScenario {
            months: (0..=months)
                .map(|m| MonthlyEconomicData {
                    month: m,
                    risk_free_rate: 0.035,
                    credit_spread: 0.005,
                    yield_curve: None,
                    factor_values: Some([0.03, 0.04, 0.045]),
                    derived: Vec::new(),
                    equity_return: None,
                })
                .collect(),
        }
    }

    pub fn make_block_state(block_id: &str, policies: Vec<PolicyStateEntry>) -> BlockState {
        BlockState {
            block_id: block_id.to_string(),
            asset_portfolio: AssetPortfolio::new(10_000_000.0),
            policies,
            credited_rates: BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        }
    }

    /// Build a heterogeneous awkward VA block of `num_policies` contracts:
    /// - Issue ages cycle across `[42, 53, 64]` (3 distinct product keys)
    /// - Mid-term `policy_month` cycles across `[13, 25, 37]`
    /// - `inforce` cycles across `[0.50, 0.75, 0.90, 1.00]` (never `1.0`-only!)
    /// - Prior withdrawals (`has_withdrawn = true` on half the contracts)
    /// - GMDB + GMMB riders so reserves are strongly non-zero and path-dependent
    pub fn build_awkward_va_block(
        num_policies: usize,
        inforce_scale: f64,
    ) -> (
        HashMap<String, Arc<BlockProduct>>,
        Vec<BlockState>,
        Vec<String>,
    ) {
        let issue_ages = [42_u32, 53, 64];
        let mut products = HashMap::new();
        let mut product_keys = Vec::new();

        for &age in &issue_ages {
            let pkey = format!("AWK_VA_{age}");
            let template = VaProductTemplate {
                product_code: pkey.clone(),
                me_rate: 0.0125,
                admin_rate: 0.0015,
                surrender_charge: vec![0.07, 0.06, 0.05, 0.04, 0.03],
                free_withdrawal_pct: 0.10,
                gmdb: Some(GmdbSpec::rop(0.0035)),
                glwb: None,
                gmab: None,
                gmmb: Some(GmmbSpec {
                    fee_rate: 0.0050,
                    fee_frequency: FeeFrequency::Monthly,
                    fee_basis: FeeBasis::BenefitBase,
                    growth: BenefitBaseGrowth::ReturnOfPremium,
                    default_term_years: 5,
                }),
                gmib: None,
                rebalancing: Default::default(),
                options: vec![SeparateAccountOption {
                    class: AssetClass::Equity,
                    expense_annual: 0.0040,
                    gross_return_annual: 0.06,
                }],
                default_allocation: HashMap::from([(AssetClass::Equity, 1.0)]),
            };
            let va = DeferredAnnuityBlockProduct::new(
                pkey.clone(),
                age,
                DeferredAnnuityTemplate::Variable(Box::new(template)),
                HashMap::new(),
            );
            products.insert(pkey.clone(), Arc::new(BlockProduct::DeferredAnnuity(va)));
            product_keys.push(pkey);
        }

        let inforces = [0.50_f64, 0.75, 0.90, 1.00];
        let pms = [13_u32, 25, 37];
        let mut policies = Vec::with_capacity(num_policies);

        for i in 0..num_policies {
            let age = issue_ages[i % issue_ages.len()];
            let pkey = format!("AWK_VA_{age}");
            let pm = pms[i % pms.len()];
            let inforce = (inforces[i % inforces.len()] * inforce_scale).clamp(0.05, 2.0);
            let prior_wd = i % 2 == 0;
            let av = 100_000.0 + (i as f64 % 5.0) * 15_000.0;
            // In-the-money GMMB/GMDB guarantees so reserves are materially > 0.
            let gmmb_base = av * 1.45;
            let gmdb_base = av * 1.35;

            let da_state = DeferredAnnuityState {
                account_value: av,
                gmdb_base,
                gmmb_base,
                free_wd_base: av,
                free_wd_remaining: av * 0.10,
                initial_gmdb_base: gmdb_base,
                initial_gmmb_base: gmmb_base,
                has_withdrawn: prior_wd,
                credit: CreditState::SeparateAccount {
                    subaccounts: vec![av],
                },
                ..Default::default()
            };

            let state = PolicyState {
                policy_month: pm,
                attained_age_months: age * 12 + (pm - 1),
                account_value: av,
                inforce,
                issue_year: Some(2024),
                ..Default::default()
            };

            policies.push(PolicyStateEntry {
                policy_id: format!("AWK_VA_POL_{i:04}"),
                product_id: pkey.clone(),
                product_key: pkey,
                issue_date: NaiveDate::from_ymd_opt(2024, 1, 1).expect("valid date"),
                state,
                overrides: PolicyOverrides {
                    face_amount: av,
                    annual_premium: 0.0,
                    premium_mode: Some(1),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: ContractState::DeferredAnnuity { state: da_state },
            });
        }

        (
            products,
            vec![make_block_state("AWK_VA_BLK", policies)],
            product_keys,
        )
    }

    /// Build an awkward heterogeneous RILA block (mixed issue ages 42/53/64,
    /// `inforce < 1.0`, mid-term contracts, buffer-step strategy).
    pub fn build_awkward_rila_block(
        num_policies: usize,
        inforce_scale: f64,
    ) -> (
        HashMap<String, Arc<BlockProduct>>,
        Vec<BlockState>,
        Vec<String>,
    ) {
        let issue_ages = [42_u32, 53, 64];
        let mut products = HashMap::new();
        let mut product_keys = Vec::new();
        let mut specs = HashMap::new();

        for &age in &issue_ages {
            let pkey = format!("AWK_RILA_{age}");
            let tpl = RilaTemplate {
                product_code: pkey.clone(),
                surrender_charge: vec![0.08, 0.07, 0.06, 0.05, 0.04, 0.03],
                free_withdrawal_pct: 0.10,
                crediting: RilaCrediting {
                    strategy: RilaStrategy::BufferStep {
                        step_rate: 0.08,
                        buffer: 0.10,
                    },
                    term_years: 1,
                    rop_death: true,
                    rop_max_age: 80,
                    ag54: None,
                    index_returns: vec![0.06],
                    monthly_index_returns: vec![],
                },
                nonforfeiture_rate: Some(0.02),
            };
            let da_bp = DeferredAnnuityBlockProduct::new(
                pkey.clone(),
                age,
                DeferredAnnuityTemplate::Rila(Box::new(tpl)),
                HashMap::new(),
            );
            specs.insert(pkey.clone(), da_bp.spec().clone());
            products.insert(pkey.clone(), Arc::new(BlockProduct::DeferredAnnuity(da_bp)));
            product_keys.push(pkey);
        }

        let inforces = [0.50_f64, 0.75, 0.90, 1.00];
        let pms = [7_u32, 19, 31];
        let mut policies = Vec::with_capacity(num_policies);

        for i in 0..num_policies {
            let age = issue_ages[i % issue_ages.len()];
            let pkey = format!("AWK_RILA_{age}");
            let pm = pms[i % pms.len()];
            let inforce = (inforces[i % inforces.len()] * inforce_scale).clamp(0.05, 2.0);
            let av = 120_000.0 + (i as f64 % 4.0) * 20_000.0;

            let mut da_state = DeferredAnnuityState {
                account_value: av,
                free_wd_base: av,
                free_wd_remaining: av * 0.10,
                credit: CreditState::new_business(&specs[&pkey]),
                ..Default::default()
            };
            da_state.account_value = av;

            let state = PolicyState {
                policy_month: pm,
                attained_age_months: age * 12 + (pm - 1),
                account_value: av,
                inforce,
                issue_year: Some(2024),
                ..Default::default()
            };

            policies.push(PolicyStateEntry {
                policy_id: format!("AWK_RILA_POL_{i:04}"),
                product_id: pkey.clone(),
                product_key: pkey,
                issue_date: NaiveDate::from_ymd_opt(2024, 1, 1).expect("valid date"),
                state,
                overrides: PolicyOverrides {
                    face_amount: av,
                    annual_premium: 0.0,
                    premium_mode: Some(1),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: ContractState::DeferredAnnuity { state: da_state },
            });
        }

        (
            products,
            vec![make_block_state("AWK_RILA_BLK", policies)],
            product_keys,
        )
    }

    pub fn assert_no_completeness_violations(diagnostics: &[Diagnostic]) {
        let violations: Vec<&str> = diagnostics
            .iter()
            .filter(|d| {
                d.message
                    .contains("stochastic_reserve_completeness_missing")
                    || d.message.contains("stochastic_reserve_double_count")
                    || d.message.contains("stochastic_reserve_non_finite")
            })
            .map(|d| d.message.as_str())
            .collect();
        assert!(
            violations.is_empty(),
            "expected zero stochastic reserve completeness violations, got: {violations:?}"
        );
    }

    pub fn dummy_commission_category() -> CommissionCategory {
        CommissionCategory {
            name: "trail".into(),
            account: None,
            deferrable: false,
            durations: vec![CommissionDurationRow {
                from: 1,
                pct_paid_premium: 0.05,
                pct_premium_up_to_target: 0.0,
                pct_premium_over_target: 0.0,
                pct_target_premium_once: 0.0,
            }],
            adjustments: Vec::new(),
        }
    }

    /// Run an awkward block for 1 ALM month (`month 0` firing) and return
    /// `(reserve, model_tier, diagnostics)`.
    #[expect(clippy::too_many_arguments)]
    pub fn run_awkward_block_once(
        products: HashMap<String, Arc<BlockProduct>>,
        mut blocks: Vec<BlockState>,
        product_keys: &[String],
        basis_name: &str,
        mort: &MortalityAssumptionSet,
        lapse: &LapseTable,
        stoch_cfg: StochasticInnerConfig,
        withdrawal_utilization: f64,
        commissions: &[CommissionCategory],
        with_dispatcher: bool,
    ) -> (f64, ReserveModelTier, Vec<Diagnostic>) {
        let mut inner_cfgs: HashMap<String, InnerLoopConfig<'_>> = HashMap::new();
        let mut assump_map: HashMap<String, FlexibleAssumptions<'_>> = HashMap::new();
        for pkey in product_keys {
            let mut assump = FlexibleAssumptions::new(mort, 0.035)
                .with_lapse(lapse)
                .with_discount_rate(0.035)
                .with_max_months(stoch_cfg.scenario_template.projection_months);
            assump.withdrawal_utilization = withdrawal_utilization;
            if !commissions.is_empty() {
                assump = assump.with_commissions(commissions);
            }
            let val = InnerLoopValuation {
                basis_name: basis_name.to_string(),
                assumptions: assump.clone(),
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            };
            inner_cfgs.insert(
                pkey.clone(),
                InnerLoopConfig {
                    valuations: vec![val],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(stoch_cfg.clone()),
                },
            );
            assump_map.insert(pkey.clone(), assump);
        }

        let block_id = blocks[0].block_id.clone();
        let config = AlmRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.035,
            economic_scenario: test_outer_econ(1),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).expect("valid date"),
        };
        let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        asset_models.insert(block_id.clone(), Box::new(SimpleAssetModel));
        let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        strategies.insert(block_id.clone(), Box::new(PriorMonthEarned));

        let mut orch =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
        if with_dispatcher {
            let mut disp = LocalDispatcher::with_worker_id("test-awkward-cpu");
            disp.use_gpu = false;
            orch = orch.with_reserve_dispatcher(Arc::new(disp));
        }

        let out = orch.run(
            &mut blocks,
            &config,
            &asset_models,
            &strategies,
            &assump_map,
            Some(&inner_cfgs),
            None,
        );
        let m0 = &out.block_results[&block_id][0];
        let reserve = *m0
            .total_reserves
            .get(basis_name)
            .expect("stochastic basis present");
        let tier = m0
            .reserve_movements
            .get(basis_name)
            .map(|mv| mv.model_tier)
            .unwrap_or(ReserveModelTier::FullEngine);
        (reserve, tier, out.diagnostics)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actuarial_math::gpvad::ReserveModelTier;
    use flexible_engine::FlexibleAssumptions;
    use flexible_engine::inner_loop::{InnerLoopFrequency, InnerLoopValuation};

    #[test]
    fn capability_table_covers_every_kernel_and_refusal_reason() {
        for family in StochasticKernelFamily::ALL {
            for reason in KernelRefusalReason::ALL {
                assert!(
                    !reason.message().is_empty(),
                    "empty refusal message for {reason:?}"
                );
                match fallback_capability(family, reason) {
                    FallbackSupport::Supported => {}
                    FallbackSupport::TrackedGap { issue, detail } => {
                        assert_eq!(
                            issue, "#496",
                            "unexpected untracked fallback gap for ({family:?}, {reason:?}): {detail}"
                        );
                        assert!(!detail.is_empty());
                    }
                }
            }
        }
    }

    #[test]
    fn completeness_tracker_detects_missing_and_non_finite() {
        let (_products, blocks, _pkeys) = awkward_fixture::build_awkward_va_block(3, 1.0);
        let policies = &blocks[0].policies;
        let mort = awkward_fixture::select_mortality_table();
        let mut inner_cfgs = HashMap::new();
        let stoch = awkward_fixture::awkward_stochastic_config(4, 24, 0.70);
        for p in policies {
            inner_cfgs.entry(p.product_key.clone()).or_insert_with(|| {
                let assump = FlexibleAssumptions::new(&mort, 0.04).with_discount_rate(0.04);
                let val = InnerLoopValuation {
                    basis_name: "cte70".to_string(),
                    assumptions: assump,
                    reserve_fn: std::sync::Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                };
                InnerLoopConfig {
                    valuations: vec![val],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(stoch.clone()),
                }
            });
        }

        // 1. Clean: every active policy covered once with finite total.
        let mut tracker = StochasticCoverageTracker::new(policies, &inner_cfgs);
        for i in 0..policies.len() {
            tracker.record_by_idx(i, "cte70");
        }
        let mut totals = HashMap::from([("cte70".to_string(), 123_456.0)]);
        let col_ok = DiagnosticCollector::new();
        let rep_ok = tracker.verify_and_record_diagnostics(
            policies,
            0,
            &inner_cfgs,
            true,
            true,
            &totals,
            "BLK",
            &col_ok,
        );
        assert!(rep_ok.is_clean(), "expected clean report: {rep_ok:?}");
        awkward_fixture::assert_no_completeness_violations(&col_ok.into_diagnostics());

        // 2. Missing contract + NaN basis total.
        let mut tracker_miss = StochasticCoverageTracker::new(policies, &inner_cfgs);
        tracker_miss.record_by_idx(0, "cte70");
        tracker_miss.record_by_idx(1, "cte70");
        // Policy 2 omitted!
        totals.insert("cte70".to_string(), f64::NAN);
        let col_miss = DiagnosticCollector::new();
        let rep_miss = tracker_miss.verify_and_record_diagnostics(
            policies,
            0,
            &inner_cfgs,
            true,
            true,
            &totals,
            "BLK",
            &col_miss,
        );
        assert_eq!(rep_miss.missed.len(), 1);
        assert_eq!(rep_miss.missed[0].0, policies[2].policy_id);
        assert_eq!(rep_miss.non_finite_bases, vec!["cte70".to_string()]);
        let diags = col_miss.into_diagnostics();
        assert!(diags.iter().any(|d| {
            d.message
                .contains("stochastic_reserve_completeness_missing")
        }));
        assert!(
            diags
                .iter()
                .any(|d| d.message.contains("stochastic_reserve_non_finite"))
        );
    }

    #[test]
    #[should_panic(expected = "stochastic_reserve_double_count")]
    fn completeness_tracker_panics_in_debug_on_double_count() {
        let (_products, blocks, _pkeys) = awkward_fixture::build_awkward_va_block(2, 1.0);
        let policies = &blocks[0].policies;
        let mort = awkward_fixture::select_mortality_table();
        let mut inner_cfgs = HashMap::new();
        let stoch = awkward_fixture::awkward_stochastic_config(4, 24, 0.70);
        for p in policies {
            inner_cfgs.entry(p.product_key.clone()).or_insert_with(|| {
                let assump = FlexibleAssumptions::new(&mort, 0.04).with_discount_rate(0.04);
                let val = InnerLoopValuation {
                    basis_name: "cte70".to_string(),
                    assumptions: assump,
                    reserve_fn: std::sync::Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                };
                InnerLoopConfig {
                    valuations: vec![val],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(stoch.clone()),
                }
            });
        }
        let mut tracker = StochasticCoverageTracker::new(policies, &inner_cfgs);
        tracker.record_by_idx(0, "cte70");
        tracker.record_by_idx(0, "cte70"); // double-counted!
        tracker.record_by_idx(1, "cte70");
        let totals = HashMap::from([("cte70".to_string(), 100.0)]);
        let col = DiagnosticCollector::new();
        tracker.verify_and_record_diagnostics(
            policies,
            0,
            &inner_cfgs,
            true,
            true,
            &totals,
            "BLK",
            &col,
        );
    }

    #[test]
    fn awkward_va_block_inforce_scaling_and_kernel_vs_full_engine_parity() {
        let mort = awkward_fixture::select_mortality_table();
        let lapse = awkward_fixture::non_flat_lapse_table();
        let stoch = awkward_fixture::awkward_stochastic_config(8, 36, 0.70);

        // 6 heterogeneous in-force VA contracts (mixed ages 42/53/64, inforce < 1.0,
        // prior withdrawals, non-zero withdrawal_utilization = 0.35).
        let (p_full, b_full, pk_full) = awkward_fixture::build_awkward_va_block(6, 1.0);
        let (res_full, tier_full, diags_full) = awkward_fixture::run_awkward_block_once(
            p_full,
            b_full,
            &pk_full,
            "va_cte70",
            &mort,
            &lapse,
            stoch.clone(),
            0.35,
            &[],
            false,
        );
        assert_eq!(tier_full, ReserveModelTier::FullEngine);
        assert!(
            res_full > 0.0,
            "expected positive VA reserve, got {res_full}"
        );
        awkward_fixture::assert_no_completeness_violations(&diags_full);

        // Same awkward block through SimplifiedKernel (CPU f64 IR mirror) must
        // match FullEngine closely — never finiteness-only!
        let (p_kern, b_kern, pk_kern) = awkward_fixture::build_awkward_va_block(6, 1.0);
        let (res_kern, tier_kern, diags_kern) = awkward_fixture::run_awkward_block_once(
            p_kern,
            b_kern,
            &pk_kern,
            "va_cte70",
            &mort,
            &lapse,
            stoch.clone(),
            0.35,
            &[],
            true,
        );
        assert_eq!(tier_kern, ReserveModelTier::SimplifiedKernel);
        awkward_fixture::assert_no_completeness_violations(&diags_kern);
        let rel = (res_full - res_kern).abs() / res_full.abs().max(1.0);
        assert!(
            rel < 1e-6,
            "awkward VA FullEngine ({res_full:.4}) vs SimplifiedKernel ({res_kern:.4}) diverged: rel={rel:.2e}"
        );

        // Halving `inforce` must strictly halve the aggregate reserve (catches
        // per-contract vs. pool-level `1 / inforce` bugs).
        let (p_half, b_half, pk_half) = awkward_fixture::build_awkward_va_block(6, 0.5);
        let (res_half, _, diags_half) = awkward_fixture::run_awkward_block_once(
            p_half,
            b_half,
            &pk_half,
            "va_cte70",
            &mort,
            &lapse,
            stoch,
            0.35,
            &[],
            false,
        );
        awkward_fixture::assert_no_completeness_violations(&diags_half);
        let ratio = res_half / res_full;
        assert!(
            (ratio - 0.5).abs() < 1e-6,
            "halving inforce should halve VA reserve: half={res_half:.4}, full={res_full:.4}, ratio={ratio:.6}"
        );
    }

    #[test]
    fn awkward_rila_block_completeness_and_capability_gap_diagnostic() {
        let mort = awkward_fixture::select_mortality_table();
        let lapse = awkward_fixture::non_flat_lapse_table();
        let stoch = awkward_fixture::awkward_stochastic_config(6, 24, 0.70);

        // 1. Clean awkward heterogeneous RILA block (mixed ages 42/53/64 on
        //    select mortality -> routes cleanly to FullEngine with zero drops).
        let (p1, b1, pk1) = awkward_fixture::build_awkward_rila_block(6, 1.0);
        let (res1, tier1, diags1) = awkward_fixture::run_awkward_block_once(
            p1,
            b1,
            &pk1,
            "rila_cte70",
            &mort,
            &lapse,
            stoch.clone(),
            0.35,
            &[],
            true,
        );
        assert_eq!(tier1, ReserveModelTier::FullEngine);
        assert!(res1 > 0.0, "expected positive RILA reserve, got {res1}");
        awkward_fixture::assert_no_completeness_violations(&diags1);

        // Halving inforce halves RILA FullEngine reserve.
        let (p_half, b_half, pk_half) = awkward_fixture::build_awkward_rila_block(6, 0.5);
        let (res_half, _, diags_half) = awkward_fixture::run_awkward_block_once(
            p_half,
            b_half,
            &pk_half,
            "rila_cte70",
            &mort,
            &lapse,
            stoch.clone(),
            0.35,
            &[],
            false,
        );
        awkward_fixture::assert_no_completeness_violations(&diags_half);
        let ratio = res_half / res1;
        assert!(
            (ratio - 0.5).abs() < 1e-6,
            "halving inforce should halve RILA reserve: half={res_half:.4}, full={res1:.4}, ratio={ratio:.6}"
        );

        // 2. Commissions refusal on KernelId::Rila now routes to RILA FullEngine
        //    with full commission modeling (#496 / H3): zero `fallback_capability_gap`
        //    errors, exact commission delta on new-business premium, and exact 0.5
        //    in-force scaling on persistency bonuses.
        let (p_comm, mut b_comm_base, pk_comm) = awkward_fixture::build_awkward_rila_block(2, 1.0);
        // Set policy 0 to new business (pm=1, annual_premium=100k, inforce=0.50) and
        // policy 1 to in-force (pm=7, annual_premium=80k, inforce=0.75) so both
        // `pct_paid_premium` (month 1) and `pct_target_premium_once` (month 13) fire.
        b_comm_base[0].policies[0].state.policy_month = 1;
        b_comm_base[0].policies[0].overrides.annual_premium = 100_000.0;
        b_comm_base[0].policies[1].state.policy_month = 7;
        b_comm_base[0].policies[1].overrides.annual_premium = 80_000.0;
        let comm = vec![flexible_engine::commission_category::CommissionCategory {
            name: "first_year_and_persistency".into(),
            account: None,
            deferrable: false,
            durations: vec![
                flexible_engine::commission_category::CommissionDurationRow {
                    from: 1,
                    pct_paid_premium: 0.05,
                    pct_premium_up_to_target: 0.0,
                    pct_premium_over_target: 0.0,
                    pct_target_premium_once: 0.0,
                },
                flexible_engine::commission_category::CommissionDurationRow {
                    from: 2,
                    pct_paid_premium: 0.0,
                    pct_premium_up_to_target: 0.0,
                    pct_premium_over_target: 0.0,
                    pct_target_premium_once: 0.02,
                },
            ],
            adjustments: Vec::new(),
        }];
        let (res_no_comm, _, _) = awkward_fixture::run_awkward_block_once(
            p_comm.clone(),
            b_comm_base.clone(),
            &pk_comm,
            "rila_cte70",
            &mort,
            &lapse,
            stoch.clone(),
            0.35,
            &[],
            false,
        );
        let (res_comm, tier_comm, diags_comm) = awkward_fixture::run_awkward_block_once(
            p_comm.clone(),
            b_comm_base.clone(),
            &pk_comm,
            "rila_cte70",
            &mort,
            &lapse,
            stoch.clone(),
            0.35,
            &comm,
            true,
        );
        assert_eq!(tier_comm, ReserveModelTier::FullEngine);
        assert!(
            !diags_comm
                .iter()
                .any(|d| d.message.contains("fallback_capability_gap")),
            "RILA commissions should now be Supported with zero fallback_capability_gap errors, got: {diags_comm:?}"
        );
        awkward_fixture::assert_no_completeness_violations(&diags_comm);
        // Month-1 5% commission on pol 0 ($100k * 0.50 inforce = $2,500 at df=1.0)
        // plus discounted Year-2 2% persistency bonuses when pol 0 (pm=13, m=12)
        // and pol 1 (pm=13, m=6) enter policy year 2 (upper bound: $2,500 + $1,000 + $1,200).
        let comm_delta = res_comm - res_no_comm;
        assert!(
            comm_delta > 4_000.0 && comm_delta < 4_700.0,
            "expected RILA commissions to increase reserve by ~$4.6k ($2,500 m=1 + two Year-2 persistency bonuses), got delta={comm_delta:.2}"
        );
        // Pure Year-1 5% paid-premium commission on pol 0 (at m=0, df=1.0) must add
        // EXACTLY $2,500.00 (0.05 * $100,000 * 0.50 inforce) to every scenario PV and CTE.
        let yr1_only_comm = vec![awkward_fixture::dummy_commission_category()];
        let (res_yr1_comm, _, _) = awkward_fixture::run_awkward_block_once(
            p_comm.clone(),
            b_comm_base.clone(),
            &pk_comm,
            "rila_cte70",
            &mort,
            &lapse,
            stoch.clone(),
            0.35,
            &yr1_only_comm,
            true,
        );
        let yr1_delta = res_yr1_comm - res_no_comm;
        assert!(
            (yr1_delta - 2_500.0).abs() < 1e-6,
            "Year-1 5% paid-premium commission on pm=1 ($100k * 0.50 inforce) must add exact $2,500.00, got {yr1_delta:.6}"
        );
        let mut b_comm_half = b_comm_base;
        for pol in &mut b_comm_half[0].policies {
            pol.state.inforce *= 0.5;
        }
        let (res_comm_half, _, _) = awkward_fixture::run_awkward_block_once(
            p_comm,
            b_comm_half,
            &pk_comm,
            "rila_cte70",
            &mort,
            &lapse,
            stoch,
            0.35,
            &comm,
            true,
        );
        let comm_ratio = res_comm_half / res_comm;
        assert!(
            (comm_ratio - 0.5).abs() < 1e-6,
            "RILA commission reserves must scale linearly with inforce: half={res_comm_half:.4}, full={res_comm:.4}, ratio={comm_ratio:.6}"
        );
    }

    /// H3 (#496): RILA `FullEngine` honors `DiscountSource::Curve` (static spot
    /// curve) and `discount_curves_per_step` on both standard CTE PV and custom
    /// `reserve_fn` paths, fails loudly on missing per-step curve month, and VA
    /// `FullEngine` honors commissions when refused by `KernelId::VariableAnnuity`.
    #[test]
    fn h3_rila_spot_and_per_step_discount_curves_and_va_commissions() {
        use crate::alm::asset_model::{AssetModel, SimpleAssetModel};
        use crate::alm::credited_rate::{CreditedRateStrategy, PriorMonthEarned};
        use crate::alm::reserve_dispatch::LocalDispatcher;
        use crate::alm::types::AlmRunConfig;
        use crate::alm::{AlmOrchestrator, AlmParallelConfig};
        use actuarial_math::interest::{DiscountSource, SpotCurve};
        use chrono::NaiveDate;
        use std::sync::Arc;

        let mort = awkward_fixture::select_mortality_table();
        let lapse = awkward_fixture::non_flat_lapse_table();
        let stoch = awkward_fixture::awkward_stochastic_config(6, 36, 0.70);

        let run_rila_with_discount = |disc_rate: f64,
                                      spot_source: Option<DiscountSource>,
                                      per_step: Option<Arc<HashMap<u32, SpotCurve>>>,
                                      custom_fn: bool| {
            let (products, mut blocks, pkeys) = awkward_fixture::build_awkward_rila_block(4, 1.0);
            let mut inner_cfgs: HashMap<String, InnerLoopConfig<'_>> = HashMap::new();
            let mut assump_map: HashMap<String, FlexibleAssumptions<'_>> = HashMap::new();
            for pkey in &pkeys {
                let mut assump = FlexibleAssumptions::new(&mort, 0.035)
                    .with_lapse(&lapse)
                    .with_discount_rate(disc_rate)
                    .with_max_months(stoch.scenario_template.projection_months);
                assump.withdrawal_utilization = 0.25;
                if let Some(ref ds) = spot_source {
                    assump = assump.with_discount_source(ds.clone());
                }
                if let Some(ref map) = per_step {
                    assump = assump.with_discount_curves_per_step(Arc::clone(map));
                }
                let reserve_fn: Arc<
                    dyn Fn(&flexible_engine::inner_loop::InnerLoopAccumulator) -> f64 + Send + Sync,
                > = if custom_fn {
                    Arc::new(|acc| acc.pv_benefits + acc.pv_expenses - acc.pv_premiums + 1.0)
                } else {
                    Arc::new(|acc| acc.pv_benefits - acc.pv_premiums)
                };
                inner_cfgs.insert(
                    pkey.clone(),
                    InnerLoopConfig {
                        valuations: vec![InnerLoopValuation {
                            basis_name: "rila_curve".to_string(),
                            assumptions: assump.clone(),
                            reserve_fn,
                            premium_per_payment: None,
                            floor_at_zero: false,
                            recipe: None,
                            prescribed_assumptions: None,
                            alt_min_assumptions: None,
                            scenario_registry: None,
                        }],
                        frequency: InnerLoopFrequency::Annual,
                        stochastic: Some(stoch.clone()),
                    },
                );
                assump_map.insert(pkey.clone(), assump);
            }
            let block_id = blocks[0].block_id.clone();
            let config = AlmRunConfig {
                projection_months: 1,
                seed_credited_rate: 0.035,
                economic_scenario: awkward_fixture::test_outer_econ(1),
                projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).expect("valid date"),
            };
            let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
            asset_models.insert(block_id.clone(), Box::new(SimpleAssetModel));
            let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
            strategies.insert(block_id.clone(), Box::new(PriorMonthEarned));
            let orch =
                AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
                    .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id(
                        "h3-rila-curve",
                    )));
            let out = orch.run(
                &mut blocks,
                &config,
                &asset_models,
                &strategies,
                &assump_map,
                Some(&inner_cfgs),
                None,
            );
            let prov = orch
                .stochastic_reserve_provenance()
                .expect("provenance lock")
                .get("AWK_RILA_BLK_m0_rila_curve_rila")
                .cloned();
            let bm = &out.block_results[&block_id][0];
            let res = bm.total_reserves.get("rila_curve").copied().unwrap_or(0.0);
            let tier = bm
                .reserve_movements
                .get("rila_curve")
                .map(|m| m.model_tier)
                .unwrap_or(ReserveModelTier::FullEngine);
            (res, tier, out.diagnostics, prov)
        };

        // 1. Flat 3.5% SpotCurve matches scalar 3.5% rate to < 1e-6 and tags provenance.
        let (res_scalar_35, _, _, _) = run_rila_with_discount(0.035, None, None, false);
        let flat_35_curve = SpotCurve::new(vec![(12, 0.035), (60, 0.035)]);
        let (res_curve_35, tier_curve, diags_curve, prov_curve) = run_rila_with_discount(
            0.09, // intentionally different scalar fallback to prove curve is used
            Some(DiscountSource::Curve(flat_35_curve)),
            None,
            false,
        );
        assert_eq!(tier_curve, ReserveModelTier::FullEngine);
        assert!(
            !diags_curve
                .iter()
                .any(|d| d.message.contains("fallback_capability_gap")),
            "RILA spot curve should be Supported without fallback_capability_gap, got: {diags_curve:?}"
        );
        assert!(
            (res_curve_35 - res_scalar_35).abs() <= 1e-6 * res_scalar_35.abs().max(1.0),
            "flat 3.5% SpotCurve ({res_curve_35:.4}) must match 3.5% scalar ({res_scalar_35:.4})"
        );
        assert_eq!(
            prov_curve.as_ref().map(|p| p.discount_path_source.as_str()),
            Some("valuation_discount_curve")
        );

        // 2. Monotonic bracketing: steep 2%->8% curve lies strictly between flat 2% and flat 8%
        //    on both standard CTE PV and custom reserve_fn paths.
        let steep = SpotCurve::new(vec![(12, 0.02), (36, 0.08)]);
        let per_step_steep = Arc::new(HashMap::from([(0_u32, steep)]));
        for custom_fn in [false, true] {
            let (res_low_2, _, _, _) = run_rila_with_discount(0.02, None, None, custom_fn);
            let (res_high_8, _, _, _) = run_rila_with_discount(0.08, None, None, custom_fn);
            let (res_steep, tier_steep, diags_steep, prov_steep) =
                run_rila_with_discount(0.035, None, Some(Arc::clone(&per_step_steep)), custom_fn);
            assert_eq!(tier_steep, ReserveModelTier::FullEngine);
            assert!(
                res_high_8 < res_steep && res_steep < res_low_2,
                "custom_fn={custom_fn}: steep 2%->8% per-step curve ({res_steep:.2}) must lie strictly between 8% ({res_high_8:.2}) and 2% ({res_low_2:.2})"
            );
            assert_eq!(
                prov_steep.as_ref().map(|p| p.discount_path_source.as_str()),
                Some("valuation_discount_curve")
            );
            awkward_fixture::assert_no_completeness_violations(&diags_steep);
        }

        // 3. Missing per-step curve month fails loudly with ReserveCalculationFailed.
        let missing_month_map =
            Arc::new(HashMap::from([(12_u32, SpotCurve::new(vec![(12, 0.04)]))]));
        let (_, _, diags_missing, _) =
            run_rila_with_discount(0.035, None, Some(missing_month_map), false);
        assert!(
            diags_missing.iter().any(|d| {
                d.severity == Severity::Error
                    && d.category == DiagnosticCategory::ReserveCalculationFailed
                    && d.message.contains("curves_per_step")
            }),
            "missing per-step discount curve month must emit ReserveCalculationFailed, got: {diags_missing:?}"
        );

        // 4. VA commissions: refused by KernelId::VariableAnnuity and modeled by VA FullEngine.
        let (va_prods, mut va_blocks, va_pkeys) = awkward_fixture::build_awkward_va_block(2, 1.0);
        va_blocks[0].policies[0].state.policy_month = 1;
        va_blocks[0].policies[0].overrides.annual_premium = 100_000.0;
        let va_comm = vec![awkward_fixture::dummy_commission_category()];
        let (va_no_comm, _, _) = awkward_fixture::run_awkward_block_once(
            va_prods.clone(),
            va_blocks.clone(),
            &va_pkeys,
            "va_cte70",
            &mort,
            &lapse,
            stoch.clone(),
            0.25,
            &[],
            false,
        );
        let (va_with_comm, va_tier, va_diags) = awkward_fixture::run_awkward_block_once(
            va_prods, va_blocks, &va_pkeys, "va_cte70", &mort, &lapse, stoch, 0.25, &va_comm, true,
        );
        assert_eq!(va_tier, ReserveModelTier::FullEngine);
        assert!(
            !va_diags
                .iter()
                .any(|d| d.message.contains("fallback_capability_gap")),
            "VA commissions must not emit fallback_capability_gap, got: {va_diags:?}"
        );
        assert!(
            va_with_comm > va_no_comm + 1_000.0,
            "VA commissions ($2.5k+ month-1 commission) must materially increase VA FullEngine reserve: with={va_with_comm:.2}, without={va_no_comm:.2}"
        );
        awkward_fixture::assert_no_completeness_violations(&va_diags);
    }

    #[test]
    fn awkward_va_workgroup_boundary_300_policies_completeness() {
        // >256 policies (300) exercises multi-workgroup kernel tiling and
        // verifies exact completeness + positive reserve value.
        let mort = awkward_fixture::select_mortality_table();
        let lapse = awkward_fixture::non_flat_lapse_table();
        let stoch = awkward_fixture::awkward_stochastic_config(4, 24, 0.70);
        let (p, b, pk) = awkward_fixture::build_awkward_va_block(300, 1.0);
        let (res, tier, diags) = awkward_fixture::run_awkward_block_once(
            p,
            b,
            &pk,
            "va_cte70",
            &mort,
            &lapse,
            stoch,
            0.35,
            &[],
            true,
        );
        assert_eq!(tier, ReserveModelTier::SimplifiedKernel);
        assert!(
            res > 1_000_000.0,
            "300-policy awkward VA block should have substantial positive reserve, got {res}"
        );
        awkward_fixture::assert_no_completeness_violations(&diags);
    }

    /// H1 (#495): In-force lifetime GLWB contracts with prior withdrawals
    /// (`has_withdrawn = true`, mixing seeded `gawa > 0` and unseeded `gawa = 0.0`,
    /// `inforce < 1.0`, mixed ages) must produce materially positive reserves
    /// matching between `FullEngine` and `SimplifiedKernel` with zero completeness
    /// violations and exact `inforce` scaling.
    #[test]
    fn awkward_lifetime_glwb_prior_withdrawal_full_vs_kernel_parity() {
        use actuarial_math::annuity::{
            BenefitBaseGrowth, DeferredAnnuityTemplate, FeeBasis, FeeFrequency, GlwbSpec,
            SeparateAccountOption, VaProductTemplate,
        };
        use actuarial_math::policy_month::deferred_annuity::{CreditState, DeferredAnnuityState};
        use actuarial_math::scenario::asset_class::AssetClass;
        use chrono::NaiveDate;
        use flexible_engine::{PolicyOverrides, PolicyState};

        use crate::alm::block_product::{BlockProduct, DeferredAnnuityBlockProduct};
        use crate::alm::types::{AssetPortfolio, BlockState, ContractState, PolicyStateEntry};
        use std::collections::BTreeMap;

        let build_glwb_block = |inforce_scale: f64| {
            let pkey = "AWK_GLWB_PRIOR_WD".to_string();
            let tpl = VaProductTemplate {
                product_code: pkey.clone(),
                me_rate: 0.0125,
                admin_rate: 0.0015,
                surrender_charge: vec![0.07, 0.06, 0.05],
                free_withdrawal_pct: 0.10,
                gmdb: None,
                glwb: Some(GlwbSpec {
                    fee_rate: 0.0095,
                    fee_frequency: FeeFrequency::Monthly,
                    fee_basis: FeeBasis::BenefitBase,
                    growth: BenefitBaseGrowth::RollUp {
                        rate: 0.05,
                        cap_multiple: Some(2.0),
                        stop_age: Some(80),
                        stop_on_withdrawal: true,
                    },
                    finite_balance: false,
                    withdrawal_start_age: 65,
                    for_life_min_age: 60,
                    gawa_grid: vec![(60, 0.045), (65, 0.05), (70, 0.055)],
                }),
                gmab: None,
                gmmb: None,
                gmib: None,
                rebalancing: Default::default(),
                options: vec![SeparateAccountOption {
                    class: AssetClass::Equity,
                    expense_annual: 0.004,
                    gross_return_annual: 0.06,
                }],
                default_allocation: HashMap::from([(AssetClass::Equity, 1.0)]),
            };
            let da_bp = DeferredAnnuityBlockProduct::new(
                pkey.clone(),
                60,
                DeferredAnnuityTemplate::Variable(Box::new(tpl)),
                HashMap::new(),
            );
            let mut products = HashMap::new();
            products.insert(
                pkey.clone(),
                std::sync::Arc::new(BlockProduct::DeferredAnnuity(da_bp)),
            );

            // 6 mid-term in-force lifetime GLWB contracts:
            // - 4 at exact ages 65 & 70 (`has_withdrawn = true`; half seeded, half unseeded)
            // - 2 sitting 11 months below the age-70 band boundary (`pm = 110`, age 69y1m,
            //   next anniversary at `pm = 121` lands at age 70 -> 5.5% band): one
            //   never-withdrawn and one unseeded `has_withdrawn = true`, verifying that
            //   `pack_va_policy` predicts the first due anniversary age rather than
            //   locking the valuation-date band.
            let specs = [
                (61_u32, 65_u32 * 12, 0.50_f64, true, true),
                (61_u32, 65_u32 * 12, 0.75_f64, true, false),
                (121_u32, 70_u32 * 12, 0.90_f64, true, true),
                (121_u32, 70_u32 * 12, 1.00_f64, true, false),
                (110_u32, 69_u32 * 12 + 1, 0.80_f64, false, false),
                (110_u32, 69_u32 * 12 + 1, 0.65_f64, true, false),
            ];
            let mut policies = Vec::new();
            for (idx, (pm, att_age_months, inf, has_wd, seeded)) in specs.into_iter().enumerate() {
                // Low AV vs high GWB so AV depletes under withdrawal stream and
                // lifetime insurer payments drive a large positive reserve.
                let av = 40_000.0;
                let gwb = 140_000.0;
                let att_age = att_age_months / 12;
                let pct = if att_age >= 70 { 0.055 } else { 0.05 };
                let da_state = DeferredAnnuityState {
                    account_value: av,
                    gwb,
                    initial_gwb_base: 100_000.0,
                    free_wd_base: av,
                    free_wd_remaining: av * 0.10,
                    has_withdrawn: has_wd,
                    gawa_pct: if seeded { pct } else { 0.0 },
                    gawa: if seeded { pct * gwb } else { 0.0 },
                    gawa_remaining: if seeded { pct * gwb } else { 0.0 },
                    credit: CreditState::SeparateAccount {
                        subaccounts: vec![av],
                    },
                    ..Default::default()
                };
                let state = PolicyState {
                    policy_month: pm,
                    attained_age_months: att_age_months,
                    account_value: av,
                    inforce: inf * inforce_scale,
                    issue_year: Some(2020),
                    ..Default::default()
                };
                policies.push(PolicyStateEntry {
                    policy_id: format!("AWK_GLWB_WD_{idx}"),
                    product_id: pkey.clone(),
                    product_key: pkey.clone(),
                    issue_date: NaiveDate::from_ymd_opt(2020, 1, 1).expect("valid date"),
                    state,
                    overrides: PolicyOverrides {
                        face_amount: av,
                        annual_premium: 0.0,
                        premium_mode: Some(1),
                        minimum_monthly_premium: None,
                    },
                    vul_returns: None,
                    contract: ContractState::DeferredAnnuity { state: da_state },
                });
            }
            let block = BlockState {
                block_id: "AWK_GLWB_BLK".to_string(),
                asset_portfolio: AssetPortfolio::new(10_000_000.0),
                policies,
                credited_rates: BTreeMap::new(),
                earned_rate_history: Vec::new(),
                credited_rate_history: Vec::new(),
                credited_rate_histories: BTreeMap::new(),
                dividend_scales: Default::default(),
                month_results: Vec::new(),
            };
            (products, vec![block], vec![pkey])
        };

        let mort = awkward_fixture::select_mortality_table();
        let lapse = awkward_fixture::non_flat_lapse_table();
        let stoch = awkward_fixture::awkward_stochastic_config(8, 180, 0.70);

        let (p_full, b_full, pk_full) = build_glwb_block(1.0);
        let (res_full, tier_full, diags_full) = awkward_fixture::run_awkward_block_once(
            p_full,
            b_full,
            &pk_full,
            "glwb_cte70",
            &mort,
            &lapse,
            stoch.clone(),
            0.0,
            &[],
            false,
        );
        assert_eq!(tier_full, ReserveModelTier::FullEngine);
        assert!(
            res_full > 10_000.0,
            "in-force lifetime GLWB with prior withdrawals must generate material reserve, got {res_full}"
        );
        awkward_fixture::assert_no_completeness_violations(&diags_full);

        let (p_kern, b_kern, pk_kern) = build_glwb_block(1.0);
        let (res_kern, tier_kern, diags_kern) = awkward_fixture::run_awkward_block_once(
            p_kern,
            b_kern,
            &pk_kern,
            "glwb_cte70",
            &mort,
            &lapse,
            stoch.clone(),
            0.0,
            &[],
            true,
        );
        assert_eq!(tier_kern, ReserveModelTier::SimplifiedKernel);
        awkward_fixture::assert_no_completeness_violations(&diags_kern);
        let rel = (res_full - res_kern).abs() / res_full.abs().max(1.0);
        assert!(
            rel < 1e-6,
            "lifetime GLWB prior-withdrawal FullEngine ({res_full:.4}) vs SimplifiedKernel ({res_kern:.4}) diverged: rel={rel:.2e}"
        );

        let (p_half, b_half, pk_half) = build_glwb_block(0.5);
        let (res_half, _, diags_half) = awkward_fixture::run_awkward_block_once(
            p_half,
            b_half,
            &pk_half,
            "glwb_cte70",
            &mort,
            &lapse,
            stoch,
            0.0,
            &[],
            false,
        );
        awkward_fixture::assert_no_completeness_violations(&diags_half);
        let ratio = res_half / res_full;
        assert!(
            (ratio - 0.5).abs() < 1e-6,
            "halving inforce should halve lifetime GLWB reserve: half={res_half:.4}, full={res_full:.4}, ratio={ratio:.6}"
        );
    }

    /// Pin RILA `FullEngine` per-surrender company expenses to use death
    /// survivors (`lapses = (bom_inforce - deaths) * lapse_rate`) rather than
    /// `bom_inforce * lapse_rate` (`indexed_inner_loop.rs`).
    #[test]
    fn awkward_rila_full_engine_per_surrender_expense_uses_death_survivors() {
        use actuarial_math::annuity::{
            DeferredAnnuityTemplate, RilaCrediting, RilaStrategy, RilaTemplate,
        };
        use actuarial_math::gpu::va_nested::monthly_decrement;
        use actuarial_math::mortality::get_effective_mortality_rate;
        use actuarial_math::policy_month::deferred_annuity::{CreditState, DeferredAnnuityState};
        use chrono::NaiveDate;
        use flexible_engine::assumption_bundle::{InflationConfig, InflationMode};
        use flexible_engine::assumptions::resolved::ResolvedExpenses;
        use flexible_engine::expense_category::{ColumnSpecs, DurationRow, ExpenseCategory};
        use flexible_engine::inner_loop::{
            InnerLoopConfig, InnerLoopFrequency, InnerLoopValuation,
        };
        use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState};
        use std::collections::{BTreeMap, HashMap};
        use std::sync::Arc;

        use crate::alm::asset_model::{AssetModel, SimpleAssetModel};
        use crate::alm::block_product::{BlockProduct, DeferredAnnuityBlockProduct};
        use crate::alm::credited_rate::{CreditedRateStrategy, PriorMonthEarned};
        use crate::alm::types::{
            AlmRunConfig, AssetPortfolio, BlockState, ContractState, PolicyStateEntry,
        };
        use crate::alm::{AlmOrchestrator, AlmParallelConfig};

        let mort = awkward_fixture::select_mortality_table();
        let lapse = awkward_fixture::non_flat_lapse_table();
        let stoch = awkward_fixture::awkward_stochastic_config(4, 1, 0.70);

        let pkey = "AWK_RILA_SURR_EXP".to_string();
        let issue_age = 80_u32;
        // Start at pm=73 (year 7, where `non_flat_lapse_table` has w=0.14 and
        // attained age 86 has high mortality q_ann ~ 0.14). At `alm_month = 0`
        // (valuation date), Phase 5 fires directly on the opening state.
        let start_pm = 73_u32;
        let av = 100_000.0;
        let inforce = 0.80_f64;
        let per_surrender = 10_000.0;

        let build_block = || {
            let tpl = RilaTemplate {
                product_code: pkey.clone(),
                surrender_charge: vec![0.08, 0.07, 0.06, 0.05, 0.04, 0.03],
                free_withdrawal_pct: 0.10,
                crediting: RilaCrediting {
                    strategy: RilaStrategy::BufferStep {
                        step_rate: 0.08,
                        buffer: 0.10,
                    },
                    term_years: 1,
                    rop_death: true,
                    rop_max_age: 95,
                    ag54: None,
                    index_returns: vec![0.06],
                    monthly_index_returns: vec![],
                },
                nonforfeiture_rate: Some(0.02),
            };
            let da_bp = DeferredAnnuityBlockProduct::new(
                pkey.clone(),
                issue_age,
                DeferredAnnuityTemplate::Rila(Box::new(tpl)),
                HashMap::new(),
            );
            let spec = da_bp.spec();
            let mut da_state = DeferredAnnuityState {
                account_value: av,
                free_wd_base: av,
                free_wd_remaining: av * 0.10,
                credit: CreditState::new_business(spec),
                ..Default::default()
            };
            da_state.account_value = av;
            let entry = PolicyStateEntry {
                policy_id: "AWK_RILA_SURR_0".to_string(),
                product_id: pkey.clone(),
                product_key: pkey.clone(),
                issue_date: NaiveDate::from_ymd_opt(2019, 1, 1).expect("valid date"),
                state: PolicyState {
                    policy_month: start_pm,
                    attained_age_months: issue_age * 12 + (start_pm - 1),
                    account_value: av,
                    inforce,
                    issue_year: Some(2019),
                    ..Default::default()
                },
                overrides: PolicyOverrides {
                    face_amount: av,
                    annual_premium: 0.0,
                    premium_mode: Some(1),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: ContractState::DeferredAnnuity { state: da_state },
            };
            let mut products = HashMap::new();
            products.insert(pkey.clone(), Arc::new(BlockProduct::DeferredAnnuity(da_bp)));
            let block = BlockState {
                block_id: "AWK_RILA_SURR_BLK".to_string(),
                asset_portfolio: AssetPortfolio::new(5_000_000.0),
                policies: vec![entry],
                credited_rates: BTreeMap::new(),
                earned_rate_history: Vec::new(),
                credited_rate_history: Vec::new(),
                credited_rate_histories: BTreeMap::new(),
                dividend_scales: Default::default(),
                month_results: Vec::new(),
            };
            (products, vec![block])
        };

        let surr_expenses = ResolvedExpenses::new(
            "rila_surr_exp".to_string(),
            InflationConfig {
                mode: InflationMode::Flat,
                base_date: None,
                rate: Some(0.0),
                vector: None,
                vector_frequency: Default::default(),
                scenario_index: None,
                real_rate: None,
                margin: None,
                rationale: String::new(),
            },
            vec![ExpenseCategory {
                name: "surrender_processing".into(),
                account: Some("00518500".to_string()),
                deferrable: false,
                columns: ColumnSpecs::default(),
                durations: vec![DurationRow {
                    from: 1,
                    per_policy: 0.0,
                    fy_extra: 0.0,
                    pct_paid_premium: 0.0,
                    per_surrender,
                    per_death: 0.0,
                    per_maturity: 0.0,
                    at_issue: 0.0,
                    per_thousand: 0.0,
                    pct_account_value: 0.0,
                    pct_nar: 0.0,
                    pct_first_year_premium: 0.0,
                }],
                adjustments: Vec::new(),
            }],
        );

        let run_once = |exp: Option<&ResolvedExpenses>| -> f64 {
            let (products, mut blocks) = build_block();
            let mut assump = FlexibleAssumptions::new(&mort, 0.035)
                .with_lapse(&lapse)
                .with_discount_rate(0.035)
                .with_max_months(1);
            if let Some(e) = exp {
                assump = assump.with_expenses(e);
            }
            let val = InnerLoopValuation {
                basis_name: "rila_surr".to_string(),
                assumptions: assump.clone(),
                reserve_fn: Arc::new(|acc| acc.pv_benefits + acc.pv_expenses - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            };
            let mut inner_cfgs = HashMap::new();
            inner_cfgs.insert(
                pkey.clone(),
                InnerLoopConfig {
                    valuations: vec![val],
                    frequency: InnerLoopFrequency::Annual,
                    stochastic: Some(stoch.clone()),
                },
            );
            let mut assump_map = HashMap::new();
            assump_map.insert(pkey.clone(), assump);
            let config = AlmRunConfig {
                projection_months: 1,
                seed_credited_rate: 0.035,
                economic_scenario: awkward_fixture::test_outer_econ(1),
                projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).expect("valid date"),
            };
            let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
            asset_models.insert("AWK_RILA_SURR_BLK".to_string(), Box::new(SimpleAssetModel));
            let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
            strategies.insert("AWK_RILA_SURR_BLK".to_string(), Box::new(PriorMonthEarned));
            let orch =
                AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
            let out = orch.run(
                &mut blocks,
                &config,
                &asset_models,
                &strategies,
                &assump_map,
                Some(&inner_cfgs),
                None,
            );
            out.block_results["AWK_RILA_SURR_BLK"][0].total_reserves["rila_surr"]
        };

        let res_no_exp = run_once(None);
        let res_with_exp = run_once(Some(&surr_expenses));
        let delta_exp = res_with_exp - res_no_exp;

        // Inner loop fires at `alm_month = 0` on opening `inforce` (0.80), policy
        // year 7 (`pm = 73`, `cal_yr = 2025`), and `df = 1.0` for `m = 0` on the
        // custom `reserve_fn` path (`indexed_inner_loop.rs`).
        let q_ann = get_effective_mortality_rate(&mort, None, issue_age, 7, Some(2025))
            .expect("mortality rate at age 80 py 7");
        let q_m = monthly_decrement(q_ann);
        let w_m = monthly_decrement(0.14);
        let expected_correct = inforce * (1.0 - q_m) * w_m * per_surrender;
        let buggy_bom_only = inforce * w_m * per_surrender;

        assert!(
            (buggy_bom_only - expected_correct).abs() > 1.0,
            "fixture must separate survivor lapses ({expected_correct:.4}) from BOM lapses ({buggy_bom_only:.4})"
        );
        assert!(
            (delta_exp - expected_correct).abs() < 1e-6,
            "RILA FullEngine per-surrender expense delta ({delta_exp:.6}) must match death-survivor lapses ({expected_correct:.6}), not BOM lapses ({buggy_bom_only:.6})"
        );
    }

    /// H4 (#496): VA and RILA `FullEngine` paths must partition blocks with
    /// heterogeneous stochastic settings (differing `cte_level`, `num_scenarios`,
    /// `seed`, `projection_months`, `discount_rate`, spot curves, or custom vs
    /// standard `reserve_fn`) into homogeneous cohorts instead of silently
    /// adopting the first policy's settings — matching the exact sum of
    /// standalone cohorts, preserving policy-order invariance, and emitting
    /// explicit heterogeneous-cohort warnings with zero capability gaps.
    #[test]
    fn h4_va_and_rila_full_engine_heterogeneous_stochastic_cohorts() {
        use crate::alm::asset_model::{AssetModel, SimpleAssetModel};
        use crate::alm::credited_rate::{CreditedRateStrategy, PriorMonthEarned};
        use crate::alm::reserve_dispatch::LocalDispatcher;
        use crate::alm::types::AlmRunConfig;
        use crate::alm::{AlmOrchestrator, AlmParallelConfig};
        use actuarial_math::interest::{DiscountSource, SpotCurve};
        use chrono::NaiveDate;
        use std::sync::Arc;

        let mort = awkward_fixture::select_mortality_table();
        let lapse = awkward_fixture::non_flat_lapse_table();

        let mut stoch_a = awkward_fixture::awkward_stochastic_config(6, 24, 0.70);
        stoch_a.seed = 101;
        let mut stoch_b = awkward_fixture::awkward_stochastic_config(10, 36, 0.90);
        stoch_b.seed = 909;

        // ---- 1. Heterogeneous VA block ----
        let (va_prods, va_blocks_src, va_pkeys) = awkward_fixture::build_awkward_va_block(2, 1.0);
        let va_pk_a = va_pkeys[0].clone();
        let va_pk_b = va_pkeys[1].clone();
        assert_ne!(va_pk_a, va_pk_b);

        let run_va_subset = |pols: Vec<PolicyStateEntry>,
                             a_stoch: &flexible_engine::StochasticInnerConfig,
                             b_stoch: &flexible_engine::StochasticInnerConfig,
                             a_disc: f64,
                             b_disc: f64| {
            let mut blk = va_blocks_src[0].clone();
            blk.policies = pols;
            let mut blocks = vec![blk];
            let block_id = blocks[0].block_id.clone();

            let mut a_assump = FlexibleAssumptions::new(&mort, 0.035)
                .with_lapse(&lapse)
                .with_discount_rate(a_disc)
                .with_max_months(a_stoch.scenario_template.projection_months);
            a_assump.withdrawal_utilization = 0.25;
            let mut b_assump = FlexibleAssumptions::new(&mort, 0.035)
                .with_lapse(&lapse)
                .with_discount_rate(b_disc)
                .with_max_months(b_stoch.scenario_template.projection_months);
            b_assump.withdrawal_utilization = 0.25;

            let inner_cfgs = HashMap::from([
                (
                    va_pk_a.clone(),
                    InnerLoopConfig {
                        valuations: vec![InnerLoopValuation {
                            basis_name: "va_het".to_string(),
                            assumptions: a_assump.clone(),
                            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                            premium_per_payment: None,
                            floor_at_zero: false,
                            recipe: None,
                            prescribed_assumptions: None,
                            alt_min_assumptions: None,
                            scenario_registry: None,
                        }],
                        frequency: InnerLoopFrequency::Annual,
                        stochastic: Some(a_stoch.clone()),
                    },
                ),
                (
                    va_pk_b.clone(),
                    InnerLoopConfig {
                        valuations: vec![InnerLoopValuation {
                            basis_name: "va_het".to_string(),
                            assumptions: b_assump.clone(),
                            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                            premium_per_payment: None,
                            floor_at_zero: false,
                            recipe: None,
                            prescribed_assumptions: None,
                            alt_min_assumptions: None,
                            scenario_registry: None,
                        }],
                        frequency: InnerLoopFrequency::Annual,
                        stochastic: Some(b_stoch.clone()),
                    },
                ),
            ]);
            let assump_map =
                HashMap::from([(va_pk_a.clone(), a_assump), (va_pk_b.clone(), b_assump)]);
            let cfg = AlmRunConfig {
                projection_months: 1,
                seed_credited_rate: 0.035,
                economic_scenario: awkward_fixture::test_outer_econ(1),
                projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).expect("valid date"),
            };
            let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
            asset_models.insert(block_id.clone(), Box::new(SimpleAssetModel));
            let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
            strategies.insert(block_id.clone(), Box::new(PriorMonthEarned));

            let orch = AlmOrchestrator::with_parallel_config(
                va_prods.clone(),
                AlmParallelConfig::sequential(),
            )
            .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("h4-va")));
            let out = orch.run(
                &mut blocks,
                &cfg,
                &asset_models,
                &strategies,
                &assump_map,
                Some(&inner_cfgs),
                None,
            );
            let bm = &out.block_results[&block_id][0];
            (
                bm.total_reserves["va_het"],
                bm.reserve_movements["va_het"].model_tier,
                out.diagnostics,
            )
        };

        let va_pol_a = va_blocks_src[0].policies[0].clone();
        let va_pol_b = va_blocks_src[0].policies[1].clone();
        let (va_only_a, _, _) =
            run_va_subset(vec![va_pol_a.clone()], &stoch_a, &stoch_b, 0.03, 0.06);
        let (va_only_b, _, _) =
            run_va_subset(vec![va_pol_b.clone()], &stoch_a, &stoch_b, 0.03, 0.06);
        let (va_ab, va_tier, va_diags) = run_va_subset(
            vec![va_pol_a.clone(), va_pol_b.clone()],
            &stoch_a,
            &stoch_b,
            0.03,
            0.06,
        );
        let (va_ba, _, _) = run_va_subset(vec![va_pol_b, va_pol_a], &stoch_a, &stoch_b, 0.03, 0.06);
        assert_eq!(va_tier, ReserveModelTier::FullEngine);
        assert!(
            !va_diags
                .iter()
                .any(|d| d.message.contains("fallback_capability_gap")),
            "heterogeneous VA block should have zero fallback_capability_gap errors, got: {va_diags:?}"
        );
        assert!(
            va_diags
                .iter()
                .any(|d| d.message.contains("va_full_engine_heterogeneous_cohorts")),
            "heterogeneous VA FullEngine must emit explicit cohort-partition warning, got: {va_diags:?}"
        );
        awkward_fixture::assert_no_completeness_violations(&va_diags);
        let va_expected = va_only_a + va_only_b;
        assert!(
            (va_ab - va_expected).abs() <= 1e-9 * va_expected.abs().max(1.0),
            "heterogeneous VA block ({va_ab:.6}) must equal standalone A ({va_only_a:.6}) + B ({va_only_b:.6}) = {va_expected:.6}"
        );
        assert!(
            (va_ab - va_ba).abs() <= 1e-9 * va_expected.abs().max(1.0),
            "heterogeneous VA FullEngine must be order-invariant: [A,B]={va_ab:.6}, [B,A]={va_ba:.6}"
        );

        // ---- 2. Heterogeneous RILA block (differing stoch, spot curve, & custom reserve_fn) ----
        let (rila_prods, rila_blocks_src, rila_pkeys) =
            awkward_fixture::build_awkward_rila_block(2, 1.0);
        let rila_pk_a = rila_pkeys[0].clone();
        let rila_pk_b = rila_pkeys[1].clone();
        assert_ne!(rila_pk_a, rila_pk_b);

        let curve_a = DiscountSource::Curve(SpotCurve::new(vec![(12, 0.02), (36, 0.02)]));
        let curve_b = DiscountSource::Curve(SpotCurve::new(vec![(12, 0.08), (36, 0.08)]));

        let run_rila_subset = |pols: Vec<PolicyStateEntry>| {
            let mut blk = rila_blocks_src[0].clone();
            blk.policies = pols;
            let mut blocks = vec![blk];
            let block_id = blocks[0].block_id.clone();

            let mut a_assump = FlexibleAssumptions::new(&mort, 0.035)
                .with_lapse(&lapse)
                .with_discount_rate(0.02)
                .with_discount_source(curve_a.clone())
                .with_max_months(stoch_a.scenario_template.projection_months);
            a_assump.withdrawal_utilization = 0.25;
            let mut b_assump = FlexibleAssumptions::new(&mort, 0.035)
                .with_lapse(&lapse)
                .with_discount_rate(0.08)
                .with_discount_source(curve_b.clone())
                .with_max_months(stoch_b.scenario_template.projection_months);
            b_assump.withdrawal_utilization = 0.25;

            let inner_cfgs = HashMap::from([
                (
                    rila_pk_a.clone(),
                    InnerLoopConfig {
                        valuations: vec![InnerLoopValuation {
                            basis_name: "rila_het".to_string(),
                            assumptions: a_assump.clone(),
                            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                            premium_per_payment: None,
                            floor_at_zero: false,
                            recipe: None,
                            prescribed_assumptions: None,
                            alt_min_assumptions: None,
                            scenario_registry: None,
                        }],
                        frequency: InnerLoopFrequency::Annual,
                        stochastic: Some(stoch_a.clone()),
                    },
                ),
                (
                    rila_pk_b.clone(),
                    InnerLoopConfig {
                        valuations: vec![InnerLoopValuation {
                            basis_name: "rila_het".to_string(),
                            assumptions: b_assump.clone(),
                            // Custom reserve_fn (+$500 additive pad) on Product B to prove
                            // cohort partitioning honors Product B's custom reserve_fn too.
                            reserve_fn: Arc::new(|acc| {
                                acc.pv_benefits + acc.pv_expenses - acc.pv_premiums + 500.0
                            }),
                            premium_per_payment: None,
                            floor_at_zero: false,
                            recipe: None,
                            prescribed_assumptions: None,
                            alt_min_assumptions: None,
                            scenario_registry: None,
                        }],
                        frequency: InnerLoopFrequency::Annual,
                        stochastic: Some(stoch_b.clone()),
                    },
                ),
            ]);
            let assump_map =
                HashMap::from([(rila_pk_a.clone(), a_assump), (rila_pk_b.clone(), b_assump)]);
            let cfg = AlmRunConfig {
                projection_months: 1,
                seed_credited_rate: 0.035,
                economic_scenario: awkward_fixture::test_outer_econ(1),
                projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).expect("valid date"),
            };
            let mut asset_models: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
            asset_models.insert(block_id.clone(), Box::new(SimpleAssetModel));
            let mut strategies: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
            strategies.insert(block_id.clone(), Box::new(PriorMonthEarned));

            let orch = AlmOrchestrator::with_parallel_config(
                rila_prods.clone(),
                AlmParallelConfig::sequential(),
            )
            .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("h4-rila")));
            let out = orch.run(
                &mut blocks,
                &cfg,
                &asset_models,
                &strategies,
                &assump_map,
                Some(&inner_cfgs),
                None,
            );
            let bm = &out.block_results[&block_id][0];
            (
                bm.total_reserves["rila_het"],
                bm.reserve_movements["rila_het"].model_tier,
                out.diagnostics,
            )
        };

        let rila_pol_a = rila_blocks_src[0].policies[0].clone();
        let rila_pol_b = rila_blocks_src[0].policies[1].clone();
        let (rila_only_a, _, _) = run_rila_subset(vec![rila_pol_a.clone()]);
        let (rila_only_b, _, _) = run_rila_subset(vec![rila_pol_b.clone()]);
        let (rila_ab, rila_tier, rila_diags) =
            run_rila_subset(vec![rila_pol_a.clone(), rila_pol_b.clone()]);
        let (rila_ba, _, _) = run_rila_subset(vec![rila_pol_b, rila_pol_a]);

        assert_eq!(rila_tier, ReserveModelTier::FullEngine);
        assert!(
            !rila_diags
                .iter()
                .any(|d| d.message.contains("fallback_capability_gap")),
            "heterogeneous RILA block should have zero fallback_capability_gap errors, got: {rila_diags:?}"
        );
        assert!(
            rila_diags
                .iter()
                .any(|d| d.message.contains("rila_full_engine_heterogeneous_cohorts")),
            "heterogeneous RILA FullEngine must emit explicit cohort-partition warning, got: {rila_diags:?}"
        );
        awkward_fixture::assert_no_completeness_violations(&rila_diags);
        let rila_expected = rila_only_a + rila_only_b;
        assert!(
            (rila_ab - rila_expected).abs() <= 1e-9 * rila_expected.abs().max(1.0),
            "heterogeneous RILA block ({rila_ab:.6}) must equal standalone A ({rila_only_a:.6}) + B ({rila_only_b:.6}) = {rila_expected:.6}"
        );
        assert!(
            (rila_ab - rila_ba).abs() <= 1e-9 * rila_expected.abs().max(1.0),
            "heterogeneous RILA FullEngine must be order-invariant: [A,B]={rila_ab:.6}, [B,A]={rila_ba:.6}"
        );
    }

    /// H5 (#496): Failed VA/RILA `FullEngine` contracts must never fall through
    /// into the UL per-policy loop (`"Product key not found"`), and
    /// `StochasticCoverageTracker` must enforce completeness across BOTH firing
    /// and carry-forward months (catching missed carry-forward reserves and
    /// passing cleanly on multi-month sequential + parallel awkward VA/RILA runs).
    #[test]
    fn h5_failed_va_and_rila_no_ul_fallthrough_and_carry_forward_completeness() {
        use crate::alm::asset_model::{AssetModel, SimpleAssetModel};
        use crate::alm::credited_rate::{CreditedRateStrategy, PriorMonthEarned};
        use crate::alm::reserve_dispatch::LocalDispatcher;
        use crate::alm::types::AlmRunConfig;
        use crate::alm::{AlmOrchestrator, AlmParallelConfig};
        use actuarial_math::interest::{DiscountSource, SpotCurve};
        use chrono::NaiveDate;
        use std::sync::Arc;

        let mort = awkward_fixture::select_mortality_table();
        let lapse = awkward_fixture::non_flat_lapse_table();
        let stoch = awkward_fixture::awkward_stochastic_config(6, 24, 0.70);

        // 1. Unit check: `StochasticCoverageTracker` detects missed reserves on a
        //    carry-forward month (`alm_month = 3` under `InnerLoopFrequency::Annual`)
        //    and passes once carried reserves are recorded.
        let (_prods_u, blocks_u, pkeys_u) = awkward_fixture::build_awkward_va_block(3, 1.0);
        let pols_u = &blocks_u[0].policies;
        let assump_u = FlexibleAssumptions::new(&mort, 0.035)
            .with_lapse(&lapse)
            .with_discount_rate(0.035);
        let cfgs_u: HashMap<String, InnerLoopConfig<'_>> = pkeys_u
            .iter()
            .map(|pk| {
                (
                    pk.clone(),
                    InnerLoopConfig {
                        valuations: vec![InnerLoopValuation {
                            basis_name: "carry_chk".to_string(),
                            assumptions: assump_u.clone(),
                            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                            premium_per_payment: None,
                            floor_at_zero: false,
                            recipe: None,
                            prescribed_assumptions: None,
                            alt_min_assumptions: None,
                            scenario_registry: None,
                        }],
                        frequency: InnerLoopFrequency::Annual,
                        stochastic: Some(stoch.clone()),
                    },
                )
            })
            .collect();
        let mut tracker = StochasticCoverageTracker::new(pols_u, &cfgs_u);
        let totals = HashMap::from([("carry_chk".to_string(), 100_000.0)]);
        let col_miss = DiagnosticCollector::new();
        let rep_miss = tracker.verify_and_record_diagnostics(
            pols_u, 3, // carry-forward month (fired at 0)
            &cfgs_u, true, true, &totals, "BLK", &col_miss,
        );
        assert_eq!(
            rep_miss.missed.len(),
            pols_u.len(),
            "carry-forward month with unrecorded reserves must flag every active in-force policy"
        );
        for idx in 0..pols_u.len() {
            tracker.record_by_idx(idx, "carry_chk");
        }
        let col_ok = DiagnosticCollector::new();
        let rep_ok = tracker
            .verify_and_record_diagnostics(pols_u, 3, &cfgs_u, true, true, &totals, "BLK", &col_ok);
        assert!(
            rep_ok.is_clean(),
            "carry-forward month with recorded carried reserves must be clean, got: {rep_ok:?}"
        );

        // 2. VA FullEngine failure (`num_scenarios = 0`): must emit
        //    ReserveCalculationFailed + completeness missing, NEVER `"Product key not found"`.
        let mut bad_stoch = stoch.clone();
        bad_stoch.num_scenarios = 0;
        let (va_p, mut va_b, va_pk) = awkward_fixture::build_awkward_va_block(2, 1.0);
        let va_fail_assump = FlexibleAssumptions::new(&mort, 0.035)
            .with_lapse(&lapse)
            .with_discount_rate(0.035);
        let va_fail_cfgs: HashMap<String, InnerLoopConfig<'_>> = va_pk
            .iter()
            .map(|pk| {
                (
                    pk.clone(),
                    InnerLoopConfig {
                        valuations: vec![InnerLoopValuation {
                            basis_name: "va_fail".to_string(),
                            assumptions: va_fail_assump.clone(),
                            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                            premium_per_payment: None,
                            floor_at_zero: false,
                            recipe: None,
                            prescribed_assumptions: None,
                            alt_min_assumptions: None,
                            scenario_registry: None,
                        }],
                        frequency: InnerLoopFrequency::Annual,
                        stochastic: Some(bad_stoch.clone()),
                    },
                )
            })
            .collect();
        let va_fail_amap: HashMap<String, FlexibleAssumptions<'_>> = va_pk
            .iter()
            .map(|pk| (pk.clone(), va_fail_assump.clone()))
            .collect();
        let va_fail_bid = va_b[0].block_id.clone();
        let mut vam_fail: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        vam_fail.insert(va_fail_bid.clone(), Box::new(SimpleAssetModel));
        let mut vst_fail: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        vst_fail.insert(va_fail_bid, Box::new(PriorMonthEarned));
        let cfg_va_fail = AlmRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.035,
            economic_scenario: awkward_fixture::test_outer_econ(1),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).expect("valid date"),
        };
        let orch_va_fail =
            AlmOrchestrator::with_parallel_config(va_p, AlmParallelConfig::sequential());
        let out_va_fail = orch_va_fail.run(
            &mut va_b,
            &cfg_va_fail,
            &vam_fail,
            &vst_fail,
            &va_fail_amap,
            Some(&va_fail_cfgs),
            None,
        );
        let va_fail_diags = &out_va_fail.diagnostics;
        assert!(
            va_fail_diags.iter().any(|d| d.category
                == DiagnosticCategory::ReserveCalculationFailed
                && d.message.contains("va_inner_scenario_generation_failed")),
            "expected VA scenario failure error, got: {va_fail_diags:?}"
        );
        assert!(
            va_fail_diags.iter().any(|d| d
                .message
                .contains("stochastic_reserve_completeness_missing")),
            "expected VA completeness missing error, got: {va_fail_diags:?}"
        );
        assert!(
            !va_fail_diags
                .iter()
                .any(|d| d.message.contains("Product key not found")),
            "failed VA FullEngine must not fall through to UL loop, got: {va_fail_diags:?}"
        );

        // 3. RILA FullEngine failures (missing factor_values & missing per-step curve month):
        //    must emit Severity::Error + ReserveCalculationFailed, NEVER `"Product key not found"`.
        let (rila_p, mut rila_b_nofac, rila_pk) = awkward_fixture::build_awkward_rila_block(2, 1.0);
        let rila_assump = FlexibleAssumptions::new(&mort, 0.035)
            .with_lapse(&lapse)
            .with_discount_rate(0.035)
            .with_max_months(stoch.scenario_template.projection_months);
        let rila_cfgs: HashMap<String, InnerLoopConfig<'_>> = rila_pk
            .iter()
            .map(|pk| {
                (
                    pk.clone(),
                    InnerLoopConfig {
                        valuations: vec![InnerLoopValuation {
                            basis_name: "rila_fail".to_string(),
                            assumptions: rila_assump.clone(),
                            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                            premium_per_payment: None,
                            floor_at_zero: false,
                            recipe: None,
                            prescribed_assumptions: None,
                            alt_min_assumptions: None,
                            scenario_registry: None,
                        }],
                        frequency: InnerLoopFrequency::Annual,
                        stochastic: Some(stoch.clone()),
                    },
                )
            })
            .collect();
        let rila_amap: HashMap<String, FlexibleAssumptions<'_>> = rila_pk
            .iter()
            .map(|pk| (pk.clone(), rila_assump.clone()))
            .collect();
        let mut nofac_econ = awkward_fixture::test_outer_econ(1);
        for m in &mut nofac_econ.months {
            m.factor_values = None;
        }
        let nofac_cfg = AlmRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.035,
            economic_scenario: nofac_econ,
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).expect("valid date"),
        };
        let mut am: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        am.insert("AWK_RILA_BLK".to_string(), Box::new(SimpleAssetModel));
        let mut st: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
        st.insert("AWK_RILA_BLK".to_string(), Box::new(PriorMonthEarned));
        let orch_nofac =
            AlmOrchestrator::with_parallel_config(rila_p.clone(), AlmParallelConfig::sequential());
        let out_nofac = orch_nofac.run(
            &mut rila_b_nofac,
            &nofac_cfg,
            &am,
            &st,
            &rila_amap,
            Some(&rila_cfgs),
            None,
        );
        assert!(
            out_nofac.diagnostics.iter().any(|d| {
                d.severity == Severity::Error
                    && d.category == DiagnosticCategory::ReserveCalculationFailed
                    && d.message.contains("no economic factor_values")
            }),
            "missing factor_values on RILA FullEngine must emit Error ReserveCalculationFailed, got: {:?}",
            out_nofac.diagnostics
        );
        assert!(
            !out_nofac
                .diagnostics
                .iter()
                .any(|d| d.message.contains("Product key not found")),
            "failed RILA FullEngine (missing factor_values) must not fall through to UL loop, got: {:?}",
            out_nofac.diagnostics
        );

        // Missing per-step curve month on RILA FullEngine: must also NOT fall through to UL loop.
        let mut rila_b_badcurve = awkward_fixture::build_awkward_rila_block(2, 1.0).1;
        let bad_map = Arc::new(HashMap::from([(12_u32, SpotCurve::new(vec![(12, 0.04)]))]));
        let bad_curve_assump = rila_assump.clone().with_discount_curves_per_step(bad_map);
        let bad_curve_cfgs: HashMap<String, InnerLoopConfig<'_>> = rila_pk
            .iter()
            .map(|pk| {
                (
                    pk.clone(),
                    InnerLoopConfig {
                        valuations: vec![InnerLoopValuation {
                            basis_name: "rila_bad_curve".to_string(),
                            assumptions: bad_curve_assump.clone(),
                            reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                            premium_per_payment: None,
                            floor_at_zero: false,
                            recipe: None,
                            prescribed_assumptions: None,
                            alt_min_assumptions: None,
                            scenario_registry: None,
                        }],
                        frequency: InnerLoopFrequency::Annual,
                        stochastic: Some(stoch.clone()),
                    },
                )
            })
            .collect();
        let cfg_1m = AlmRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.035,
            economic_scenario: awkward_fixture::test_outer_econ(1),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).expect("valid date"),
        };
        let out_badcurve = orch_nofac.run(
            &mut rila_b_badcurve,
            &cfg_1m,
            &am,
            &st,
            &rila_amap,
            Some(&bad_curve_cfgs),
            None,
        );
        assert!(
            out_badcurve.diagnostics.iter().any(|d| d
                .message
                .contains("stochastic_reserve_completeness_missing")),
            "missing per-step curve month on RILA must trigger completeness missing error, got: {:?}",
            out_badcurve.diagnostics
        );
        assert!(
            !out_badcurve
                .diagnostics
                .iter()
                .any(|d| d.message.contains("Product key not found")),
            "failed RILA FullEngine (bad curve) must not fall through to UL loop, got: {:?}",
            out_badcurve.diagnostics
        );

        // 4. End-to-end 4-month firing + carry-forward completeness check on awkward
        //    VA (SimplifiedKernel & FullEngine) and awkward RILA (with commissions +
        //    spot curve, both sequential and parallel policy chunks).
        let cfg_4m = AlmRunConfig {
            projection_months: 4,
            seed_credited_rate: 0.035,
            economic_scenario: awkward_fixture::test_outer_econ(4),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).expect("valid date"),
        };
        let comm = vec![flexible_engine::commission_category::CommissionCategory {
            name: "persistency".into(),
            account: None,
            deferrable: false,
            durations: vec![
                flexible_engine::commission_category::CommissionDurationRow {
                    from: 1,
                    pct_paid_premium: 0.05,
                    pct_premium_up_to_target: 0.0,
                    pct_premium_over_target: 0.0,
                    pct_target_premium_once: 0.0,
                },
                flexible_engine::commission_category::CommissionDurationRow {
                    from: 2,
                    pct_paid_premium: 0.0,
                    pct_premium_up_to_target: 0.0,
                    pct_premium_over_target: 0.0,
                    pct_target_premium_once: 0.02,
                },
            ],
            adjustments: Vec::new(),
        }];
        let curve = DiscountSource::Curve(SpotCurve::new(vec![(12, 0.03), (36, 0.05)]));
        let mut rila_4m_series: Vec<Vec<f64>> = Vec::new();
        let mut rila_4m_routings = Vec::new();
        for (parallel_cfg, label) in [
            (AlmParallelConfig::sequential(), "sequential"),
            (
                AlmParallelConfig {
                    block_parallel_threshold: usize::MAX,
                    policy_parallel_threshold: 1,
                },
                "parallel_policies",
            ),
        ] {
            let (r_prods, mut r_blks, r_pks) = awkward_fixture::build_awkward_rila_block(4, 1.0);
            r_blks[0].policies[0].overrides.annual_premium = 100_000.0;
            let mut r_a = FlexibleAssumptions::new(&mort, 0.035)
                .with_lapse(&lapse)
                .with_discount_rate(0.035)
                .with_discount_source(curve.clone())
                .with_commissions(&comm)
                .with_max_months(stoch.scenario_template.projection_months);
            r_a.withdrawal_utilization = 0.35;
            let r_il: HashMap<String, InnerLoopConfig<'_>> = r_pks
                .iter()
                .map(|pk| {
                    (
                        pk.clone(),
                        InnerLoopConfig {
                            valuations: vec![InnerLoopValuation {
                                basis_name: "rila_4m".to_string(),
                                assumptions: r_a.clone(),
                                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                                premium_per_payment: None,
                                floor_at_zero: false,
                                recipe: None,
                                prescribed_assumptions: None,
                                alt_min_assumptions: None,
                                scenario_registry: None,
                            }],
                            frequency: InnerLoopFrequency::Annual,
                            stochastic: Some(stoch.clone()),
                        },
                    )
                })
                .collect();
            let r_amap: HashMap<String, FlexibleAssumptions<'_>> =
                r_pks.iter().map(|pk| (pk.clone(), r_a.clone())).collect();
            let orch_r = AlmOrchestrator::with_parallel_config(r_prods, parallel_cfg)
                .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("h5-rila-4m")));
            let out_r = orch_r.run(&mut r_blks, &cfg_4m, &am, &st, &r_amap, Some(&r_il), None);
            awkward_fixture::assert_no_completeness_violations(&out_r.diagnostics);
            let mut monthly = Vec::with_capacity(4);
            for (m, br) in out_r.block_results["AWK_RILA_BLK"][..4].iter().enumerate() {
                let r = br.total_reserves["rila_4m"];
                assert!(
                    r > 50_000.0,
                    "RILA ({label}) month {m} expected substantial positive reserve across firing & carry-forward, got {r:.2}"
                );
                monthly.push(r);
            }
            rila_4m_series.push(monthly);
            rila_4m_routings.push(out_r.gpu_routing);
        }
        assert_eq!(
            rila_4m_series[0], rila_4m_series[1],
            "sequential and parallel_policies RILA 4-month firing+carry reserves must match bit-identically"
        );
        assert_eq!(rila_4m_routings[0], rila_4m_routings[1]);
        let rila_rt = rila_4m_routings[0].as_ref().unwrap();
        let rc = rila_rt.bases["rila_4m"]["rila"]
            .refused
            .get("ineligible_mechanic:commissions");
        assert_eq!((rila_rt.total_units(), rc), (1, Some(&1)));

        // Awkward VA 4-month firing + carry-forward completeness on both SimplifiedKernel & FullEngine.
        for with_dispatcher in [false, true] {
            let (v_prods, mut v_blks, v_pks) = awkward_fixture::build_awkward_va_block(4, 1.0);
            let outer_vul_ret = actuarial_math::scenario::VulReturnAssumption::Deterministic {
                allocations: HashMap::from([(
                    actuarial_math::scenario::asset_class::AssetClass::Equity,
                    1.0,
                )]),
                returns: HashMap::from([(
                    actuarial_math::scenario::asset_class::AssetClass::Equity,
                    0.06,
                )]),
            };
            for pol in &mut v_blks[0].policies {
                pol.vul_returns = Some(outer_vul_ret.clone());
            }
            let mut v_a = FlexibleAssumptions::new(&mort, 0.035)
                .with_lapse(&lapse)
                .with_discount_rate(0.035)
                .with_max_months(stoch.scenario_template.projection_months);
            v_a.withdrawal_utilization = 0.35;
            let v_il: HashMap<String, InnerLoopConfig<'_>> = v_pks
                .iter()
                .map(|pk| {
                    (
                        pk.clone(),
                        InnerLoopConfig {
                            valuations: vec![InnerLoopValuation {
                                basis_name: "va_4m".to_string(),
                                assumptions: v_a.clone(),
                                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                                premium_per_payment: None,
                                floor_at_zero: false,
                                recipe: None,
                                prescribed_assumptions: None,
                                alt_min_assumptions: None,
                                scenario_registry: None,
                            }],
                            frequency: InnerLoopFrequency::Annual,
                            stochastic: Some(stoch.clone()),
                        },
                    )
                })
                .collect();
            let v_amap: HashMap<String, FlexibleAssumptions<'_>> =
                v_pks.iter().map(|pk| (pk.clone(), v_a.clone())).collect();
            let v_bid = v_blks[0].block_id.clone();
            let mut vam: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
            vam.insert(v_bid.clone(), Box::new(SimpleAssetModel));
            let mut vst: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::new();
            vst.insert(v_bid.clone(), Box::new(PriorMonthEarned));
            let mut orch_v =
                AlmOrchestrator::with_parallel_config(v_prods, AlmParallelConfig::sequential());
            if with_dispatcher {
                orch_v = orch_v
                    .with_reserve_dispatcher(Arc::new(LocalDispatcher::with_worker_id("h5-va-4m")));
            }
            let out_v = orch_v.run(&mut v_blks, &cfg_4m, &vam, &vst, &v_amap, Some(&v_il), None);
            awkward_fixture::assert_no_completeness_violations(&out_v.diagnostics);
            if with_dispatcher {
                let vr = out_v.gpu_routing.as_ref().expect("dispatcher attached");
                assert_eq!(vr.total_units(), 1);
                assert_eq!(vr.bases["va_4m"]["variable_annuity"].cpu_mirror, 1);
            } else {
                assert!(out_v.gpu_routing.is_none());
            }
            for m in 0..4 {
                let r = *out_v.block_results[&v_bid][m]
                    .total_reserves
                    .get("va_4m")
                    .unwrap_or_else(|| {
                        panic!(
                            "VA (dispatcher={with_dispatcher}) month {m} missing va_4m; totals={:?}; inforce={:?}; diags={:?}",
                            out_v.block_results[&v_bid][m].total_reserves,
                            v_blks[0].policies.iter().map(|p| (p.policy_id.as_str(), p.state.inforce)).collect::<Vec<_>>(),
                            out_v.diagnostics
                        )
                    });
                assert!(
                    r > 100_000.0,
                    "VA (dispatcher={with_dispatcher}) month {m} expected substantial positive reserve across firing & carry-forward, got {r:.2}"
                );
            }
        }
    }

    #[test]
    fn gpu_routing_refusal_keys_and_e2e_va_rila_iul_horizon_mixed_and_scenarios() {
        use super::super::reserve_dispatch::{BatchGpuExecution as Ev, *};
        use crate::alm::{scenario_runner::*, types::*, *};
        use actuarial_math::gpvad::{CteAggregationGrouping as Grp, ReserveModelTier as Tier};
        use actuarial_math::scenario::{ScenarioConfig, ScenarioGenerator};
        use awkward_fixture as fx;
        use chrono::NaiveDate;
        use flexible_engine::{fund_bucket::*, product::IndexedCrediting, *};
        use std::sync::Arc;

        use GpuRoutingRefusal as Gr;
        let mc = Gr::IneligibleMechanic("commissions");
        for (r, w) in [
            (Gr::HorizonFullEngine, "horizon_full_engine"),
            (mc, "ineligible_mechanic:commissions"),
            (Gr::MixedFamilyBlock, "mixed_family_block"),
            (Gr::DispatchFailed, "dispatch_failed"),
            (Gr::GpuNotCompiled, "gpu_not_compiled"),
            (Gr::IncompleteDispatch, "incomplete_dispatch"),
        ] {
            assert_eq!(r.key(), w);
        }
        let mut seen = std::collections::BTreeSet::new();
        for r in KernelRefusalReason::ALL {
            let k = r.key();
            assert!(!k.is_empty() && k.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
            assert!(seen.insert(k));
        }

        let (mort, lapse) = (fx::select_mortality_table(), fx::non_flat_lapse_table());
        let stoch = fx::awkward_stochastic_config(4, 24, 0.70);
        let a0 = FlexibleAssumptions::new(&mort, 0.035)
            .with_lapse(&lapse)
            .with_discount_rate(0.035)
            .with_max_months(24);
        let d0 = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        let mk_val = |b: &str| InnerLoopValuation {
            basis_name: b.into(),
            assumptions: a0.clone(),
            reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        };
        let mk_cfg = |vs| InnerLoopConfig {
            valuations: vs,
            frequency: InnerLoopFrequency::Annual,
            stochastic: Some(stoch.clone()),
        };
        let mk_il = |pks: &[String], b: &str| -> HashMap<_, _> {
            pks.iter()
                .map(|k| (k.clone(), mk_cfg(vec![mk_val(b)])))
                .collect()
        };
        let mk_am_st = |blks: &[BlockState]| {
            let am: HashMap<_, Box<dyn AssetModel>> = blks
                .iter()
                .map(|b| (b.block_id.clone(), Box::new(SimpleAssetModel) as _))
                .collect();
            let st: HashMap<_, Box<dyn CreditedRateStrategy>> = blks
                .iter()
                .map(|b| (b.block_id.clone(), Box::new(PriorMonthEarned) as _))
                .collect();
            (am, st)
        };
        let run_with = |p: &HashMap<String, Arc<BlockProduct>>,
                        bs: &[BlockState],
                        pks: &[String],
                        il: &HashMap<String, InnerLoopConfig<'_>>,
                        m: &str,
                        d: Arc<dyn ReserveDispatcher>| {
            let mut blks = bs.to_vec();
            let (am, st) = mk_am_st(&blks);
            let amap = pks.iter().map(|k| (k.clone(), a0.clone())).collect();
            let mut econ = fx::test_outer_econ(1);
            if m == "nofac" {
                econ.months.iter_mut().for_each(|x| x.factor_values = None);
            }
            let cfg = AlmRunConfig {
                projection_months: 1,
                seed_credited_rate: 0.035,
                economic_scenario: econ,
                projection_start_date: d0,
            };
            let grp = if m == "pk" {
                Grp::ProductKey
            } else {
                Grp::Block
            };
            let mut o =
                AlmOrchestrator::with_parallel_config(p.clone(), AlmParallelConfig::sequential())
                    .with_cte_aggregation_grouping(grp)
                    .with_reserve_dispatcher(d);
            if m == "hor" {
                o = o.with_full_mechanics_horizon_months(12);
            }
            o.run(&mut blks, &cfg, &am, &st, &amap, Some(il), None)
        };
        let run = |p: &_, bs: &_, pks: &_, b: &str, mode: &str| {
            let d = Arc::new(LocalDispatcher::default().with_use_gpu(mode.starts_with("gpu")));
            let m = if mode == "gpu_pk" { "pk" } else { mode };
            run_with(p, bs, pks, &mk_il(pks, b), m, d)
        };
        fn rt(r: &AlmRunResult) -> &actuarial_math::common::GpuRoutingReport {
            r.gpu_routing.as_ref().unwrap()
        }
        let rf = |r: &AlmRunResult, b, f, k| rt(r).bases[b][f].refused.get(k).copied();
        let cpu = |r: &AlmRunResult, b, f| rt(r).bases[b][f].cpu_mirror;

        // 1. VA: horizon refusal, fused==unfused (2 blocks), missing-factor firing.
        let (va_p, va_b, va_pks) = fx::build_awkward_va_block(6, 1.0);
        let hor = run(&va_p, &va_b, &va_pks, "va", "hor");
        let hk = "horizon_full_engine";
        assert_eq!(rf(&hor, "va", "variable_annuity", hk), Some(1));
        assert!(
            hor.diagnostics
                .iter()
                .all(|d| d.category != DiagnosticCategory::KernelFallback)
        );
        let mut b2 = va_b[0].clone();
        b2.block_id = "AWK_VA_BLK_2".into();
        let va2 = [va_b[0].clone(), b2];
        let f1 = run(&va_p, &va2, &va_pks, "va", "gpu");
        let f2 = run(&va_p, &va2, &va_pks, "va", "gpu_pk");
        assert_eq!(f1.gpu_routing, f2.gpu_routing);
        assert_eq!(rt(&f1).total_units(), 2);
        let vnf = run(&va_p, &va_b, &va_pks, "va", "nofac");
        assert_eq!(cpu(&vnf, "va", "variable_annuity"), 1);

        // 2. RILA: missing-factor refusal + single-cell CPU mirror.
        let (mut r_p, mut r_b, mut r_pks) = fx::build_awkward_rila_block(2, 1.0);
        let mk = "ineligible_mechanic:missing_factor_values";
        assert_eq!(
            rf(&run(&r_p, &r_b, &r_pks, "rs", "nofac"), "rs", "rila", mk),
            Some(1)
        );
        let mut r1 = r_b.clone();
        r1[0].policies.truncate(1);
        assert_eq!(cpu(&run(&r_p, &r1, &r_pks, "rs", ""), "rs", "rila"), 1);

        // 3. Mixed UL + RILA under Block grouping -> mixed_family_block on both families (2 units).
        let ul_prod = UniversalLifeProduct::new("UL_MIX", 45, 250_000.0, 2_400.0);
        let mut ul_e = va_b[0].policies[0].clone();
        (ul_e.policy_id, ul_e.product_id, ul_e.product_key) =
            ("UL_MIX_0".into(), "UL_MIX".into(), "UL_MIX".into());
        ul_e.state = PolicyState::with_details(25_000.0, 250_000.0, 45);
        ul_e.contract = ContractState::default();
        ul_e.overrides.face_amount = 250_000.0;
        ul_e.overrides.annual_premium = 2_400.0;
        ul_e.overrides.premium_mode = Some(12);
        let ul_arc = Arc::new(BlockProduct::UniversalLife(ul_prod.clone()));
        r_p.insert("UL_MIX".into(), ul_arc);
        r_b[0].policies.push(ul_e.clone());
        r_pks.push("UL_MIX".into());
        let mix = run(&r_p, &r_b, &r_pks, "rs", "");
        assert_eq!(rt(&mix).total_units(), 2);
        assert_eq!(rf(&mix, "rs", "ul_standard", "mixed_family_block"), Some(1));
        assert_eq!(rf(&mix, "rs", "rila", "mixed_family_block"), Some(1));

        // 4. IUL CPU mirror (1 unit) + UL/IUL missing-factor behavior (Some(empty), 0 units).
        let mut iul_prod = UniversalLifeProduct::new("IUL_RT", 45, 250_000.0, 2_400.0);
        let seg = IndexSegmentConfig {
            term_months: 12,
            cap: 0.10,
            par_rate: 1.0,
            floor: 0.0,
            index_id: "SP500".into(),
            buy_in_delay_months: 0,
            eligible_value_method: EligibleValueMethod::DepositAmount,
        };
        iul_prod.indexed_crediting = Some(IndexedCrediting {
            holding_rate_annual: 0.02,
            buy_in_delay_months: 0,
            charge_strategy: ChargeDeductionStrategy::FixedFirst,
            index_map: HashMap::from([("SP500".into(), "equity".into())]),
            strategies: vec![(seg, 1.0)],
        });
        let run_ul = |k: &str, prod: UniversalLifeProduct, b: &str, mode: &str| {
            let mut e = ul_e.clone();
            (e.policy_id, e.product_id, e.product_key) = (format!("{k}_0"), k.into(), k.into());
            let p = HashMap::from([(k.into(), Arc::new(BlockProduct::UniversalLife(prod)))]);
            let bs = [fx::make_block_state("BLK", vec![e])];
            run(&p, &bs, &[k.into()], b, mode)
        };
        let iul_ok = run_ul("IUL_RT", iul_prod.clone(), "iu", "");
        let iul_nf = run_ul("IUL_RT", iul_prod, "iu", "nofac");
        let ul_nf = run_ul("UL_MIX", ul_prod, "ul", "nofac");
        assert_eq!(cpu(&iul_ok, "iu", "iul"), 1);
        assert_eq!(rt(&iul_nf).total_units() + rt(&ul_nf).total_units(), 0);

        // 5. Multi-scenario ScenarioRunner (2 outer scenarios): per-scenario reset yields 1 unit each.
        let mut sc = ScenarioConfig::goes_style_prescribed();
        (sc.num_scenarios, sc.projection_months) = (2, 1);
        let scens = ScenarioGenerator::new(sc).unwrap().generate();
        let (va_am, va_st) = mk_am_st(&va_b);
        let va_amap = va_pks.iter().map(|k| (k.clone(), a0.clone())).collect();
        let va_il = mk_il(&va_pks, "va_cte70");
        let sr_o = AlmOrchestrator::with_parallel_config(va_p, AlmParallelConfig::sequential())
            .with_reserve_dispatcher(Arc::new(LocalDispatcher::default()));
        let sr_c = ScenarioRunConfig {
            projection_months: 1,
            seed_credited_rate: 0.035,
            projection_start_date: d0,
        };
        let srun = ScenarioRunner::try_run_summaries(
            &scens,
            &sr_c,
            &va_b,
            &sr_o,
            &va_am,
            &va_st,
            &va_amap,
            Some(&va_il),
            None,
        )
        .unwrap();
        assert_eq!(srun.summaries.len(), 2);
        for s in &srun.summaries {
            let r = s.gpu_routing.as_ref().unwrap();
            let c = r.bases["va_cte70"]["variable_annuity"].cpu_mirror;
            assert_eq!((r.total_units(), c), (1, 1));
        }

        // 6. UL multi-basis, malformed/contradictory dispatch, legacy remote, hybrid & subgroups.
        struct MockDisp(&'static str, bool, &'static str);
        impl ReserveDispatcher for MockDisp {
            fn name(&self) -> &str {
                self.0
            }
            fn has_gpu(&self) -> bool {
                true
            }
            fn has_local_gpu(&self) -> bool {
                self.1
            }
            fn dispatch(&self, batches: Vec<ReserveBatch>) -> Vec<BatchResult> {
                if self.2 == "drop" {
                    return Vec::new();
                }
                let fid = batches[0].batch_id.clone();
                let loc_d = LocalDispatcher::default();
                batches
                    .into_iter()
                    .enumerate()
                    .map(|(i, mut b)| {
                        let mut sh: Vec<_> = b
                            .policies
                            .iter()
                            .map(|p| (p.policy_id.clone(), 10_000.0))
                            .collect();
                        match self.2 {
                            "dup_pol" => sh.push((sh[0].0.clone(), 98_765.0)),
                            "second_dup" if i == 1 => sh.push((sh[0].0.clone(), 98_765.0)),
                            "extra_pol" => sh.push(("PX".into(), 5_000.0)),
                            "wrong_pol" => sh[0].0 = "PX".into(),
                            "nan_res" => sh[0].1 = f64::NAN,
                            _ => {}
                        }
                        let (ug, ge) = match self.2 {
                            "gpu_ok" | "dup_pol" | "second_dup" | "extra_pol" | "wrong_pol"
                            | "nan_res" | "dup_batch" | "bad_tier_kernel" | "bad_proto" => {
                                (true, Some(Ev::GpuDispatched))
                            }
                            "legacy" => (false, None),
                            "rem_fail" => (false, Some(Ev::DispatchFailed)),
                            "rem_gnc" => (false, Some(Ev::GpuNotCompiled)),
                            "contra_false_gpu" => (false, Some(Ev::GpuDispatched)),
                            "contra_true_cpu" => (true, Some(Ev::CpuMirror)),
                            "hyb_cpu_gpu" if i == 0 => (true, Some(Ev::GpuDispatched)),
                            "hyb_fail_cpu" if i > 0 => (false, Some(Ev::DispatchFailed)),
                            _ => (false, Some(Ev::CpuMirror)),
                        };
                        b.requires_stochastic = false;
                        let mut r = loc_d.dispatch(vec![b]).pop().unwrap();
                        if self.2 == "dup_batch" {
                            r.batch_id = fid.clone();
                        } else if self.2 == "bad_proto" && i > 0 {
                            r.protocol_version = 999;
                        } else if self.2 == "bad_tier_kernel" && i == 0 {
                            r.model_tier = ReserveModelTier::FullEngine;
                        } else if self.2 == "bad_tier_kernel" {
                            r.kernel_id = actuarial_math::gpu::KernelId::Rila;
                            r.schema_fingerprint = actuarial_math::gpu::KernelRegistry::get(
                                actuarial_math::gpu::KernelId::Rila,
                            )
                            .schema_fingerprint;
                        }
                        r.policy_reserves = HashMap::from([("stochastic".into(), sh)]);
                        (r.used_gpu, r.gpu_execution, r.worker_id) = (ug, ge, self.0.into());
                        r
                    })
                    .collect()
            }
        }
        let inc = "R:incomplete_dispatch";
        let loc = if cfg!(feature = "gpu") {
            "R:dispatch_failed"
        } else {
            "R:gpu_not_compiled"
        };
        let mk_ul = |k| {
            Arc::new(BlockProduct::UniversalLife(UniversalLifeProduct::new(
                k, 45, 200_000.0, 2_400.0,
            )))
        };
        let (ul_a, ul_b) = (mk_ul("UL_A"), mk_ul("UL_B"));
        let (mut pa, mut pb) = (ul_e.clone(), ul_e);
        (pa.policy_id, pa.product_id, pa.product_key) = ("PA".into(), "UL_A".into(), "UL_A".into());
        (pb.policy_id, pb.product_id, pb.product_key) = ("PB".into(), "UL_B".into(), "UL_B".into());
        for (nm, hlg, mode, two, want) in [
            ("mock", true, "gpu_ok", false, "D:mock"),
            ("mock", true, "drop", false, inc),
            ("mock", true, "contra_false_gpu", false, inc),
            ("mock", true, "contra_true_cpu", false, inc),
            ("mock", true, "dup_pol", false, inc),
            ("mock", true, "second_dup", false, inc),
            ("mock", true, "extra_pol", false, inc),
            ("mock", true, "wrong_pol", false, inc),
            ("mock", true, "nan_res", false, inc),
            ("mock", true, "dup_batch", false, inc),
            ("mock", true, "bad_tier_kernel", false, inc),
            ("mock", true, "bad_proto", false, inc),
            ("local", true, "legacy", false, loc),
            ("remote", false, "legacy", false, "C"),
            ("remote", false, "rem_fail", false, "R:dispatch_failed"),
            ("remote", false, "rem_gnc", false, "R:gpu_not_compiled"),
            ("remote", false, "rem_cpu", false, "C"),
            ("hybrid", true, "hyb_cpu_gpu", true, "C"),
            ("hybrid", true, "hyb_fail_cpu", true, "R:dispatch_failed"),
        ] {
            let mut prods = HashMap::from([("UL_A".into(), ul_a.clone())]);
            let (mut pols, mut pks) = (vec![pa.clone()], vec!["UL_A".to_string()]);
            let vs = vec![mk_val("statutory"), mk_val("best_estimate")];
            let mut il = HashMap::from([("UL_A".into(), mk_cfg(vs))]);
            if two {
                prods.insert("UL_B".into(), ul_b.clone());
                pols.push(pb.clone());
                pks.push("UL_B".into());
                il.insert("UL_B".into(), mk_cfg(vec![mk_val("statutory")]));
            }
            let blk = [fx::make_block_state("BLK_M", pols)];
            let disp: Arc<dyn ReserveDispatcher> = Arc::new(MockDisp(nm, hlg, mode));
            let out = run_with(&prods, &blk, &pks, &il, if two { "pk" } else { "" }, disp);
            let r = rt(&out);
            let st_r = &r.bases["statutory"]["ul_standard"];
            let be_r = &r.bases["best_estimate"]["ul_standard"];
            assert_eq!(r.total_units(), 2);
            if let Some(ex) = want.strip_prefix("D:") {
                assert_eq!(
                    (st_r.dispatched.get(ex), be_r.dispatched.get(ex)),
                    (Some(&1), Some(&1))
                );
            } else if let Some(rk) = want.strip_prefix("R:") {
                assert_eq!(st_r.refused.get(rk), Some(&1));
            } else {
                assert_eq!(st_r.cpu_mirror, 1);
            }
            let ab = want == inc;
            let wt = if ab {
                Tier::FullEngine
            } else {
                Tier::SimplifiedKernel
            };
            for b in ["statutory", "best_estimate"] {
                let mv = &out.block_results["BLK_M"][0].reserve_movements[b];
                assert_eq!(mv.model_tier, wt, "{mode}/{b}");
                if ab {
                    let ok =
                        (mv.accrual - 10_000.0).abs() > 1.0 && (mv.accrual - 98_765.0).abs() > 1.0;
                    assert!(ok, "{mode}/{b} leaked {}", mv.accrual);
                }
            }
            if ab {
                assert_eq!(be_r.refused.get("incomplete_dispatch"), Some(&1));
                assert!(st_r.dispatched.is_empty() && be_r.dispatched.is_empty());
            }
        }
    }

    #[test]
    fn stochastic_coverage_tracker_interned_slots_match_named_and_sort_diagnostics() {
        use crate::alm::tests::test_mortality;
        use flexible_engine::{FlexibleAssumptions, PolicyOverrides, PolicyState};
        use std::sync::Arc;
        let start = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mk_pol = |id: &str| PolicyStateEntry {
            policy_id: id.into(),
            product_id: "UL_T".into(),
            product_key: "UL_T".into(),
            issue_date: start,
            state: PolicyState::with_details(10_000.0, 100_000.0, 40),
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 1_200.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract: ContractState::None,
        };
        let pols = vec![mk_pol("P_Z"), mk_pol("P_A"), mk_pol("P_M")];
        let mort = test_mortality();
        let mk_val = |name: &str| flexible_engine::InnerLoopValuation {
            basis_name: name.to_string(),
            assumptions: FlexibleAssumptions::new(&mort, 0.04).with_max_months(12),
            reserve_fn: Arc::new(|a| a.pv_benefits - a.pv_premiums),
            premium_per_payment: None,
            floor_at_zero: false,
            recipe: None,
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        };
        let mut template = actuarial_math::scenario::ScenarioConfig::goes_style_prescribed();
        template.projection_months = 12;
        let il = HashMap::from([(
            "UL_T".to_string(),
            InnerLoopConfig {
                frequency: flexible_engine::InnerLoopFrequency::Annual,
                valuations: vec![mk_val("statutory"), mk_val("best_estimate")],
                stochastic: Some(flexible_engine::StochasticInnerConfig {
                    num_scenarios: 4,
                    seed: 7,
                    cte_level: 0.70,
                    scenario_template: template,
                }),
            },
        )]);
        let mut tracker = StochasticCoverageTracker::new(&pols, &il);
        assert!(tracker.policy_idx_by_id.is_none());
        let stat_slot = tracker.basis_slot("statutory").unwrap();
        let be_slot = tracker.basis_slot("best_estimate").unwrap();
        tracker.record_by_idx_slot(0, stat_slot);
        tracker.record_by_idx_slot(0, stat_slot); // double-count P_Z:statutory
        tracker.record_by_idx(1, "statutory");
        tracker.record_by_idx(1, "statutory"); // double-count P_A:statutory
        tracker.record_by_id("P_M", "best_estimate");
        assert!(tracker.policy_idx_by_id.is_some());
        tracker.record_by_idx_slot(0, be_slot);
        // P_A:best_estimate and P_M:statutory intentionally missed; best_estimate is NaN.
        let totals = HashMap::from([
            ("statutory".to_string(), 100.0),
            ("best_estimate".to_string(), f64::NAN),
        ]);
        // Test missed + non-finite cleanly without double-count debug_assert!.
        let mut clean_t = StochasticCoverageTracker::new(&pols, &il);
        clean_t.record_by_idx_slot(0, stat_slot);
        clean_t.record_by_id("P_M", "best_estimate");
        let col_miss = DiagnosticCollector::new();
        let rep_miss = clean_t
            .verify_and_record_diagnostics(&pols, 0, &il, true, true, &totals, "BLK_T", &col_miss);
        assert_eq!(rep_miss.missed.len(), 4);
        assert_eq!(rep_miss.non_finite_bases, vec!["best_estimate".to_string()]);
        let miss_diags = col_miss.into_diagnostics();
        assert!(miss_diags.iter().any(|d| {
            d.message
                .contains("stochastic_reserve_completeness_missing")
                && d.message.contains("P_A:best_estimate")
        }));
        assert!(miss_diags.iter().any(|d| {
            d.message.contains("stochastic_reserve_non_finite")
                && d.message.contains("best_estimate")
        }));
        // Double-count records sorted sample [P_A, P_Z] before debug_assert!.
        let collector = DiagnosticCollector::new();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tracker.verify_and_record_diagnostics(
                &pols, 0, &il, true, true, &totals, "BLK_T", &collector,
            );
        }));
        let diags = collector.into_diagnostics();
        assert!(
            diags.iter().any(|d| d
                .message
                .contains("[P_A:statutory (x2), P_Z:statutory (x2)]")),
            "expected sorted double-count sample, got {diags:#?}"
        );
    }
}
