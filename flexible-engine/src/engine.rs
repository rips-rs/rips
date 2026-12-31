//! The projection engine: cycle execution, projections, batch processing.

use actuarial_math::error::{ActuarialError, ActuarialResult};
use actuarial_math::mortality::get_effective_mortality_rate;
use actuarial_math::policy_month::conventions::{annual_lapse, monthly_rate};
use actuarial_math::validation::{validate_age, validate_non_negative, validate_positive};

use super::charges::ChargeBasis;
use super::context::CycleContext;
use super::engine_assumptions::FlexibleAssumptions;
use super::inner_loop::{
    FlexibleProductConfig, InnerLoopAccumulator, InnerLoopConfig, InnerLoopResult,
    InnerLoopValuation,
};
use super::loans::{LoanState, WithdrawalState};
use super::nlg::BasicNlgState;
use super::output::{FlexibleProjection, MonthlyPeriod, SolveMaturityState};
use super::product::{UniversalLifeProduct, VariableUniversalLifeProduct};
use super::solve_to_maturity;
use super::state::PolicyState;
use super::types::{CycleStep, PremiumStrategy, ProjectionBasis};
use crate::expenses::ExpenseDrivers;
use crate::inner_loop::{CarryFund, CarryStream};
use crate::march::{
    Ended, ExpenseBooking, March, OuterReserves, PremiumPlan, ProjectionCollector, PvCollector,
    SolveCollector, Termination,
};

use actuarial_math::common::RateTable;

// ============================================================================
// NLG Minimum Premium Solver
// ============================================================================

/// Compute the annual premium needed to pass the NLG funding test for the
/// next policy year.  Returns the *incremental* amount the policyholder must
/// pay over the coming 12 months so that `accumulated_value` (after interest
/// and premiums) meets the schedule threshold at the end of that year.
///
/// The caller applies a ratchet: actual premium = max(nlg_solve, current_premium).
/// This models standard US statutory cash-flow testing practice where
/// policyholders are assumed to always exercise the NLG.
///
/// Returns `Ok(None)` when no schedule table is available (caller falls back to
/// the product's target premium), or `Err(ActuarialError::MissingData)` when a
/// schedule table is configured but lacks a cell for `(issue_age, next_policy_year)`.
pub(crate) fn solve_nlg_annual_premium(
    nlg_schedule: Option<&RateTable>,
    issue_age: u32,
    next_policy_year: u32,
    accumulated_value: f64,
    monthly_accumulation_rate: f64,
) -> ActuarialResult<Option<f64>> {
    let Some(schedule) = nlg_schedule else {
        return Ok(None);
    };
    let threshold = schedule
        .get(&[issue_age, next_policy_year])
        .ok_or_else(|| {
            ActuarialError::MissingData(format!(
                "NLG schedule table '{}' missing threshold for issue_age={}, policy_year={}",
                schedule.name, issue_age, next_policy_year
            ))
        })?;
    if threshold <= 0.0 {
        return Ok(Some(0.0)); // No requirement for this year
    }

    // How much the current accumulated value will grow over 12 months
    // with interest alone (no premiums).
    let annual_growth = (1.0 + monthly_accumulation_rate).powi(12);
    let projected_without_premium = accumulated_value * annual_growth;

    if projected_without_premium >= threshold {
        return Ok(Some(0.0)); // Already funded — no premium needed
    }

    // Shortfall that must be covered by premiums paid during the year.
    // Premium is paid at the start of each payment period and accumulates
    // interest for the remainder of the year. For annual mode (simplest
    // and most conservative), the premium is paid at year-start and grows
    // for 12 months:  premium * annual_growth.
    //
    // For monthly mode, the premium stream is an annuity-due that
    // accumulates to:  P * sum_{k=0}^{11} (1+r)^(12-k)
    //                = P * (1+r) * [(1+r)^12 - 1] / r    when r > 0
    //                = P * 12                              when r = 0
    //
    // We solve for annual premium = P * 12 (or P * mode).
    // The per-payment amount P = annual / mode, and the annuity factor
    // converts that stream to a future value at year-end.
    let shortfall = threshold - projected_without_premium;

    let annuity_factor = if monthly_accumulation_rate.abs() < 1e-15 {
        // No interest: each monthly payment just adds up
        12.0
    } else {
        // Annuity-due of 12 monthly payments, each growing for remaining months
        // FV = P * sum_{k=0}^{11} (1+r)^(12-k) = P * (1+r) * [(1+r)^12 - 1] / r
        let r = monthly_accumulation_rate;
        (1.0 + r) * (annual_growth - 1.0) / r
    };

    // Annual premium = shortfall / (annuity_factor / 12) ... but annuity_factor
    // already gives the FV of $1/month, so shortfall / annuity_factor = monthly,
    // and annual = monthly * 12.
    let monthly_premium = shortfall / annuity_factor;
    let annual = monthly_premium * 12.0;

    // Round up to nearest cent
    Ok(Some((annual * 100.0).ceil() / 100.0))
}

// ============================================================================
// Policy Overrides (for batch processing without cloning)
// ============================================================================

/// Per-policy overrides for batch processing.
///
/// When projecting many policies that share the same product template,
/// these overrides replace the per-policy fields without cloning the
/// entire `UniversalLifeProduct`.
#[derive(Debug, Clone)]
pub struct PolicyOverrides {
    /// Face amount (overrides `product.face_amount`)
    pub face_amount: f64,
    /// Annual premium (overrides `product.target_premium` for premium schedule)
    pub annual_premium: f64,
    /// Premium payment mode (payments per year: 1, 2, 4, 12). Policy-level
    /// information; `None` falls back to `product.premium_mode` (the product
    /// TOML `default_premium_mode`).
    pub premium_mode: Option<u32>,
    /// Minimum Monthly Premium for the basic no-lapse guarantee, as printed
    /// on the policy schedule. `None` falls back to the product's rate
    /// table applied to this policy's face.
    pub minimum_monthly_premium: Option<f64>,
}

/// Funding pattern for the at-issue statutory projection path
/// (ul-model-reg-gmf REQ-320 / DEC-304).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AtIssueFunding {
    /// The pre-Model-Reg hybrid construct: opening AV seeded with the
    /// gross annual premium (a one-time deposit at issue that bypasses
    /// premium loads) and the product's commissionable premium recurring
    /// at the product's premium mode. Byte-identical to the original
    /// `project_at_issue_path` behavior.
    HybridLegacy {
        /// Gross annual premium seeding the opening account value.
        initial_premium: f64,
    },
    /// The Model Reg GMP-funded track: the policy opens at zero AV and a
    /// level modal premium is collected in-cycle at issue and at every
    /// payment boundary, so premium loads apply to every payment
    /// uniformly. Used for the guaranteed-maturity-fund track and the
    /// GMP solve's trial projections (same constructor, by design).
    LevelModal {
        /// Level premium per payment.
        modal_premium: f64,
        /// Payments per year — the POLICY's premium mode (DEC-302 as
        /// reaffirmed 2026-09-28: the GMP is always at the policy's mode,
        /// never the product's default and never an annual knob). Carried
        /// here so the GMP solve and the track it funds cannot disagree.
        premium_mode: u32,
    },
}

// ============================================================================
// Flexible Product Engine
// ============================================================================

/// What a valuation-date reserve projection pays for a policy with a
/// no-lapse guarantee, resolved from the recipe's
/// `guaranteed_policy_premium` (reserves honour the guarantees; actuary,
/// 2026-09-29).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GuaranteedPremium {
    /// Each month, the least premium that keeps the policy in force
    /// (`lapse_prevention::keep_in_force_premium`).
    KeepInForce,
    /// The policy's GMP, solved at issue under the basis's own assumptions
    /// and paid at the policy's own mode.
    Gmp {
        modal_premium: f64,
        premium_mode: u32,
    },
}

/// Engine for projecting flexible products using the Cycle Driver
#[derive(Clone)]
pub struct FlexibleProductEngine {
    config: FlexibleProductConfig,
    /// Optional calculation trace collector. When `Some`, arms of
    /// `execute_step` emit `CalculationRecord`s for policies in the
    /// collector's filter set. When `None`, no records are emitted
    /// (zero overhead on the Rayon hot path).
    pub(crate) trace: Option<actuarial_math::trace::TraceCollector>,
}

impl std::fmt::Debug for FlexibleProductEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlexibleProductEngine")
            .field("config", &self.config)
            .field("tracing", &self.trace.is_some())
            .finish()
    }
}

/// Beginning-of-month values an expense row is assessed on, captured before the
/// cycle steps move them (`spec/reserve-expenses` D-2).
///
/// A struct rather than two loose arguments so a call site cannot transpose
/// them and cannot forget one.
#[derive(Debug, Clone, Copy)]
pub struct BeginningOfMonth {
    pub policy_month: u32,
    pub account_value: f64,
    /// Lives at the start of the month. Expenses are incurred at the start of
    /// the month (actuary, 2026-09-29), so the per-policy charge falls on these
    /// lives and the month's expected deaths and surrenders are counted on
    /// them, not on the survivors the steps leave behind.
    pub inforce: f64,
    /// The month on the calendar clock, 1-based: the block clock
    /// (`alm_month + 1`) on the outer march, and months since the path's own
    /// first month on a path builder — a reserve reprojection starts at the
    /// valuation date, so its calendar-anchored costs inflate from there.
    pub calendar_month: u32,
}

impl FlexibleProductEngine {
    /// Create a new flexible product engine with default configuration
    pub fn new() -> Self {
        Self {
            config: FlexibleProductConfig::default(),
            trace: None,
        }
    }

    /// Create a new engine with custom configuration
    pub fn with_config(config: FlexibleProductConfig) -> Self {
        Self {
            config,
            trace: None,
        }
    }

    /// Get the engine configuration
    pub fn config(&self) -> &FlexibleProductConfig {
        &self.config
    }

    /// Attach a trace collector. Calculation records will be emitted
    /// for any policy whose id is in the collector's filter set during
    /// subsequent projection calls. Returns `self` for chaining.
    pub fn with_trace_collector(
        mut self,
        collector: actuarial_math::trace::TraceCollector,
    ) -> Self {
        self.trace = Some(collector);
        self
    }

    /// Returns a handle to the trace collector, if one is attached.
    pub fn trace_collector(&self) -> Option<&actuarial_math::trace::TraceCollector> {
        self.trace.as_ref()
    }

    /// Return a clone of this engine with the trace collector removed.
    ///
    /// Used by the ALM orchestrator's inner-loop dispatch to prevent
    /// inner-loop forward-projection months from contaminating the
    /// outer-loop calculation trace. The inner-loop math is identical to
    /// the outer loop — tracing it would duplicate the outer-loop audit
    /// story. What the actuary needs from inner-loop reserves is the
    /// comparison-value breakdown, not a formula replay; that lives in
    /// `policy_reserve_breakdown` (impl-tracestore-009).
    ///
    /// Clones `config` and drops `trace`. The clone is cheap: no
    /// per-policy state, no allocated tables — only the small config
    /// struct and a `None` `Option`.
    #[must_use]
    pub fn without_trace(&self) -> Self {
        Self {
            config: self.config.clone(),
            trace: None,
        }
    }

    /// Should `execute_step` record traces for this policy? Combines
    /// the collector's presence and its filter set. Callers may cache
    /// this per-policy to avoid repeating the check inside the hot
    /// per-month loop.
    #[inline]
    pub(crate) fn should_trace(&self, policy_id: &str) -> bool {
        match &self.trace {
            Some(c) => {
                // Production projections run without a collector; tracing is the cold path.
                std::hint::cold_path();
                c.should_record(policy_id)
            }
            None => false,
        }
    }

    /// Convenience: push a record through the trace collector, if any.
    #[inline]
    pub(crate) fn record_trace(&self, record: actuarial_math::trace::CalculationRecord) {
        if let Some(c) = &self.trace {
            // Production projections run without a collector; tracing is the cold path.
            std::hint::cold_path();
            c.record(record);
        }
    }

    /// Build cycle context for a given month (phase 1: rate lookups only).
    ///
    /// Populates rates that depend on issue age, policy year, and attained age.
    /// AV-dependent values (death benefit, NAAR) are left at zero — they are
    /// computed by cycle steps during execution.
    ///
    /// `face_amount_override` replaces `product.face_amount` when set,
    /// enabling batch processing without cloning the product.
    pub(crate) fn build_cycle_context_impl(
        &self,
        state: &mut PolicyState,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        premium_this_month: f64,
        face_amount_override: Option<f64>,
    ) -> ActuarialResult<CycleContext> {
        self.build_cycle_context_with_options(
            state,
            product,
            assumptions,
            premium_this_month,
            face_amount_override,
            true,
        )
    }

    /// Inner builder allowing hot loops without lapse-prevention / keep-in-force
    /// solves to skip per-month shadow-account backward-walk charge extraction.
    pub(crate) fn build_cycle_context_with_options(
        &self,
        state: &mut PolicyState,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        premium_this_month: f64,
        face_amount_override: Option<f64>,
        include_shadow_lapse_params: bool,
    ) -> ActuarialResult<CycleContext> {
        let base_face_amount = face_amount_override.unwrap_or(product.face_amount);
        let face_amount = match state.withdrawal_state.as_ref() {
            Some(wd) if wd.cumulative_face_reduction > 0.0 => {
                (base_face_amount - wd.cumulative_face_reduction).max(0.0)
            }
            _ => base_face_amount,
        };
        let policy_year = state.policy_year();
        let attained_age = state.attained_age_years();

        // Per-policy-year rate cache (see PolicyState's rate_cache_*
        // fields). The annual mortality lookup and monthly conversions
        // `1 - (1 - q)^(1/12)` are constant for 12 consecutive cycles;
        // skipping when `rate_cache_policy_year == policy_year` eliminates
        // ~11/12 of both the lookup and the powf calls.
        let calendar_year = state.issue_year.map(|iy| iy + policy_year - 1);
        let (mortality_rate, lapse_rate) = if state.rate_cache_policy_year == policy_year {
            (state.mortality_rate_cache, state.lapse_rate_cache)
        } else {
            let annual_qx = get_effective_mortality_rate(
                assumptions.mortality,
                assumptions.underwriting,
                product.issue_age,
                policy_year,
                calendar_year,
            )
            .ok_or_else(|| {
                ActuarialError::FlexibleProduct(format!(
                    "Mortality rate not available for issue age {} policy year {}",
                    product.issue_age, policy_year
                ))
            })?;
            let monthly_qx = monthly_rate(annual_qx);
            let monthly_lapse = if assumptions.lapse.is_some() {
                monthly_rate(annual_lapse(
                    assumptions.lapse,
                    product.issue_age,
                    policy_year,
                ))
            } else {
                0.0
            };
            state.annual_qx_cache = annual_qx;
            state.mortality_rate_cache = monthly_qx;
            state.lapse_rate_cache = monthly_lapse;
            state.rate_cache_policy_year = policy_year;
            (monthly_qx, monthly_lapse)
        };

        let should_trace_policy = self.should_trace(&assumptions.policy_id);
        // The factor the rate above carries, for the trace leaf (FR-7). Only
        // computed when tracing is active for this policy.
        let mortality_improvement_factor = if should_trace_policy {
            assumptions
                .mortality
                .improvement
                .as_ref()
                .zip(calendar_year)
                .map(|(scale, year)| scale.factor(product.issue_age + policy_year - 1, year))
        } else {
            None
        };

        let basis = assumptions.projection_basis;

        // Get COI rate — select table based on projection basis.
        // Guaranteed projections use guaranteed_coi_table if available,
        // otherwise fall back to the current coi_table.
        let coi_table_for_basis = match basis {
            ProjectionBasis::Current => assumptions.coi_table,
            ProjectionBasis::Guaranteed => {
                assumptions.guaranteed_coi_table.or(assumptions.coi_table)
            }
        };

        // COI rates are per-1000. The table stores annual per-1000 rates,
        // and to_monthly_memo() converts to monthly per-1000, caching on the
        // rate bits so constant annual rates across the 12 months of a policy
        // year skip redundant powf calls.
        let coi_rate = if let Some(coi_table) = coi_table_for_basis {
            let annual_rate_per_1000 = coi_table
                .get(&[product.issue_age, policy_year])
                .ok_or_else(|| {
                    ActuarialError::MissingData(format!(
                        "COI table '{}' missing rate for issue_age={}, policy_year={} \
                         (product '{}', basis {:?})",
                        coi_table.name, product.issue_age, policy_year, product.product_id, basis
                    ))
                })?;
            product
                .coi_rate_convention
                .to_monthly_memo(annual_rate_per_1000, &mut state.rate_memo.coi)
        } else {
            // Default: derive COI from mortality (monthly qx → per-1000).
            // `mortality_rate` is already the cached monthly value.
            mortality_rate * 1000.0
        };

        // Resolve corridor factor for current attained age
        let corridor_factor = product
            .corridor_factors
            .get(attained_age as usize)
            .copied()
            .unwrap_or(*product.corridor_factors.last().unwrap_or(&1.0));

        // Split total expense charges by basis so the trace can distinguish
        // premium loads (% of premium) from flat/per-unit expense charges.
        // expense_charge is still the full total — the AV deduction and all
        // downstream consumers see unchanged semantics.
        let mut premium_load = 0.0;
        let mut other_expense = 0.0;
        // Expense rate (fraction per dollar of premium) used by the backward-walk
        // lapse-prevention solve. Computed by calling calculate with a unit premium
        // (= 1.0) so frequency-gating is respected: PerPremium fires when premium > 0,
        // which a top-up would satisfy; Monthly always fires; Annual fires on the first
        // month of each policy year. See OQ-5 in spec/premium-solve/design.md.
        let mut expense_pct_rate = 0.0;
        for charge in &product.charges {
            let amt = charge.calculate(
                state.policy_month,
                policy_year,
                premium_this_month,
                face_amount,
                state.account_value,
                basis,
            );
            match charge.basis {
                ChargeBasis::PercentOfPremium => {
                    premium_load += amt;
                    // `calculate` is linear in premium (`amt * premium`). When
                    // a premium actually fired this month, the unit rate is
                    // `amt / premium` — skip the second full calculate.
                    // Premium-free months still need the unit call: PerPremium
                    // frequency does not fire at premium=0, but lapse-prevention
                    // wants the rate a top-up would see. The guard is `> 0.0`
                    // (not `!= 0.0`) to mirror the PerPremium firing condition.
                    expense_pct_rate += if premium_this_month > 0.0 {
                        amt / premium_this_month
                    } else {
                        charge.calculate(
                            state.policy_month,
                            policy_year,
                            1.0,
                            face_amount,
                            state.account_value,
                            basis,
                        )
                    };
                }
                _ => other_expense += amt,
            }
        }
        let expense_charge = premium_load + other_expense;

        // Surrender charge (used by CalculateSurrenderValue step)
        let surrender_charge = product
            .surrender_schedule
            .get_charge(policy_year, state.account_value);

        // Credited rate: current uses assumptions rate, guaranteed uses
        // the product's guaranteed minimum interest rate. The monthly
        // equivalent is pre-computed on `UniversalLifeProduct` at
        // construction (see `product.guaranteed_rate_monthly`) — saves
        // one powf per policy-month in the hot loop.
        let guaranteed_rate_monthly = product.guaranteed_rate_monthly;

        let credited_rate = match basis {
            ProjectionBasis::Current => {
                // VUL scenario returns: per-month weighted return from asset classes,
                // net of separate account expenses (M&E + fund fees).
                if let Some(ref vul_returns) = assumptions.vul_returns {
                    vul_returns.weighted_monthly_return(state.policy_month)?
                        - assumptions.vul_expense_ratio_monthly
                } else {
                    let base_monthly = if let Some(ref series) = assumptions.credited_rate_series {
                        // Earned-rate feature: per-projection-month monthly credited
                        // rate (e.g. VM-20 NAER glidepath), indexed by policy_month
                        // and clamped to the last entry past the series end.
                        series
                            .get(state.policy_month as usize)
                            .copied()
                            .unwrap_or_else(|| {
                                series
                                    .last()
                                    .copied()
                                    .unwrap_or(assumptions.credited_rate_monthly)
                            })
                    } else {
                        assumptions.credited_rate_monthly
                    };
                    if assumptions.crediting_spread_shift_annual != 0.0 {
                        let ann = (1.0 + base_monthly).powi(12) - 1.0
                            + assumptions.crediting_spread_shift_annual;
                        actuarial_math::common::det_math::pow((1.0 + ann).max(1e-9), 1.0 / 12.0)
                            - 1.0
                    } else {
                        base_monthly
                    }
                }
            }
            ProjectionBasis::Guaranteed => guaranteed_rate_monthly,
        };

        // Build bucket assumptions when the state has buckets.
        // Index return scenarios come from index_assumptions; the guaranteed
        // rate comes from the product config (not the bucket or the assumptions).
        // Populate index return maps only when an IndexSegmentBucket matures this
        // month (`!s.settled && policy_month >= s.maturity_month`) so non-maturity
        // months and CG-only buckets perform zero HashMap allocations.
        let bucket_assumptions = if let Some(ref buckets) = state.buckets {
            let policy_month = state.policy_month;
            let has_maturing_segment = buckets.buckets().iter().any(|b| {
                matches!(
                    b,
                    super::fund_bucket::BucketVariant::IndexSegment(s)
                        if !s.settled && policy_month >= s.maturity_month
                )
            });
            let mut ba = if has_maturing_segment {
                assumptions
                    .index_assumptions
                    .as_ref()
                    .map(|ia| ia.for_month(policy_month))
                    .unwrap_or_default()
            } else {
                super::fund_bucket::BucketAssumptions {
                    guaranteed_rate_monthly: 0.0,
                    index_returns: std::collections::HashMap::new(),
                    index_monthly: std::collections::HashMap::new(),
                    guaranteed_basis: false,
                    index_assumptions_configured: false,
                }
            };
            ba.guaranteed_rate_monthly = guaranteed_rate_monthly;
            ba.guaranteed_basis = matches!(basis, ProjectionBasis::Guaranteed);
            Some(ba)
        } else {
            None
        };

        let nlg_expired = product.nlg.as_ref().is_some_and(|n| {
            !n.enabled || n.guarantee_months.is_some_and(|m| state.policy_month > m)
        });
        let nlg_uses_premium_funding = match product.nlg.as_ref() {
            None => true,
            Some(n) => {
                !nlg_expired
                    && match n.nlg_type {
                        super::nlg::NlgType::PremiumFunding => true,
                        super::nlg::NlgType::ShadowAccount => false,
                        super::nlg::NlgType::Hybrid { early_years } => policy_year <= early_years,
                    }
            }
        };

        // NLG schedule table lookup (fail loudly when active and cell is missing)
        let nlg_required_threshold =
            if nlg_uses_premium_funding && let Some(nlg_schedule) = assumptions.nlg_schedule {
                nlg_schedule
                    .get(&[product.issue_age, policy_year])
                    .ok_or_else(|| {
                        ActuarialError::MissingData(format!(
                            "NLG schedule table '{}' missing threshold for issue_age={}, \
                         policy_year={} (product '{}')",
                            nlg_schedule.name, product.issue_age, policy_year, product.product_id
                        ))
                    })?
            } else {
                0.0
            };

        use super::charges::MAX_BANDED_COI_BANDS;
        use super::nlg::MAX_SHADOW_ACCOUNTS;
        let nlg_shadow_len = product.nlg.as_ref().map_or(0, |n| n.shadow_accounts.len());
        let shadow_tables_len = assumptions.shadow_coi_tables.len();
        if nlg_shadow_len > MAX_SHADOW_ACCOUNTS || shadow_tables_len > MAX_SHADOW_ACCOUNTS {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Shadow account count ({nlg_shadow_len} specs, {shadow_tables_len} COI tables) \
                 exceeds MAX_SHADOW_ACCOUNTS ({MAX_SHADOW_ACCOUNTS})"
            )));
        }
        // Size shadow slices by the configured shadow accounts (at least the
        // COI table count when tables are provided standalone), so shadow
        // expense/flat/interest slices are never truncated when COI tables are omitted.
        let shadow_coi_rates_len = nlg_shadow_len.max(shadow_tables_len);
        let banded_coi_rates_len = product.banded_coi.as_ref().map_or(0, |s| s.bands.len());
        if banded_coi_rates_len > MAX_BANDED_COI_BANDS {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Banded COI band count ({banded_coi_rates_len}) exceeds MAX_BANDED_COI_BANDS \
                 ({MAX_BANDED_COI_BANDS}) on product '{}'",
                product.product_id
            )));
        }
        let has_shadow_accounts = nlg_shadow_len > 0;
        let needs_extra_cache =
            shadow_coi_rates_len > 0 || has_shadow_accounts || banded_coi_rates_len > 0;

        let (shadow_coi_rates, shadow_interest_rates, banded_coi_rates) = if needs_extra_cache {
            let cache_hit = state
                .yearly_extra_cache
                .as_deref()
                .is_some_and(|c| c.policy_year == policy_year);
            if cache_hit {
                let c = state.yearly_extra_cache.as_deref().unwrap();
                (
                    c.shadow_coi_rates,
                    c.shadow_interest_rates,
                    c.banded_coi_rates,
                )
            } else {
                let mut shadow_coi = [0.0; MAX_SHADOW_ACCOUNTS];
                if !nlg_expired {
                    for (i, table_opt) in assumptions.shadow_coi_tables.iter().enumerate() {
                        if let Some(table) = table_opt {
                            let annual_rate_per_1000 = table
                                .get(&[product.issue_age, policy_year])
                                .ok_or_else(|| {
                                    ActuarialError::MissingData(format!(
                                        "Shadow COI table '{}' (shadow index {}) missing rate \
                                         for issue_age={}, policy_year={} (product '{}')",
                                        table.name,
                                        i,
                                        product.issue_age,
                                        policy_year,
                                        product.product_id
                                    ))
                                })?;
                            let convention = product
                                .nlg
                                .as_ref()
                                .and_then(|nlg| nlg.shadow_accounts.get(i))
                                .map(|sa| sa.coi_rate_convention)
                                .unwrap_or(product.coi_rate_convention);
                            shadow_coi[i] = convention.to_monthly(annual_rate_per_1000);
                        }
                    }
                }
                let mut shadow_int = [0.0; MAX_SHADOW_ACCOUNTS];
                if let Some(nlg) = product.nlg.as_ref() {
                    for (i, shadow_spec) in nlg.shadow_accounts.iter().enumerate() {
                        let annual_rate = shadow_spec
                            .credited_rate_schedule
                            .get((policy_year as usize).saturating_sub(1))
                            .copied()
                            .or(shadow_spec.credited_rate_schedule.last().copied())
                            .unwrap_or(0.0);
                        shadow_int[i] = if annual_rate == 0.0 {
                            0.0
                        } else {
                            actuarial_math::interest::monthly_equivalent(annual_rate)
                        };
                    }
                }
                let mut banded_coi = [0.0; MAX_BANDED_COI_BANDS];
                if let Some(ref spec) = product.banded_coi {
                    use super::charges::BandedCoiRateBasis;
                    for (i, band) in spec.bands.iter().enumerate() {
                        if let BandedCoiRateBasis::RateTable { ref table_name } = band.rate_basis {
                            let table = assumptions
                                .banded_coi_tables
                                .get(i)
                                .copied()
                                .flatten()
                                .ok_or_else(|| {
                                    ActuarialError::MissingData(format!(
                                        "Banded COI band {} requires rate table '{}' \
                                         on product '{}', but no table was attached",
                                        i, table_name, product.product_id
                                    ))
                                })?;
                            let annual_rate_per_1000 = table
                                .get(&[product.issue_age, policy_year])
                                .ok_or_else(|| {
                                    ActuarialError::MissingData(format!(
                                        "Banded COI table '{}' (band {}) missing rate for \
                                         issue_age={}, policy_year={} (product '{}')",
                                        table.name,
                                        i,
                                        product.issue_age,
                                        policy_year,
                                        product.product_id
                                    ))
                                })?;
                            banded_coi[i] =
                                product.coi_rate_convention.to_monthly(annual_rate_per_1000);
                        }
                    }
                }
                let cache = state
                    .yearly_extra_cache
                    .get_or_insert_with(|| Box::new(super::state::YearlyExtraRateCache::default()));
                cache.policy_year = policy_year;
                cache.shadow_coi_rates = shadow_coi;
                cache.shadow_interest_rates = shadow_int;
                cache.banded_coi_rates = banded_coi;
                (shadow_coi, shadow_int, banded_coi)
            }
        } else {
            (
                [0.0; MAX_SHADOW_ACCOUNTS],
                [0.0; MAX_SHADOW_ACCOUNTS],
                [0.0; MAX_BANDED_COI_BANDS],
            )
        };

        // Shadow account backward-walk parameters (lapse-prevention, OQ-5):
        // PercentOfPremium expense rate and flat charges per shadow account,
        // evaluated through `Charge::calculate` so `charge.frequency` (Monthly,
        // Annual, PerPremium) and per-shadow AV (`PercentOfAV`) match the
        // forward shadow mini-cycle in `step_evaluate_no_lapse_guarantee`.
        let mut shadow_expense_pcts: [f64; MAX_SHADOW_ACCOUNTS] = [0.0; MAX_SHADOW_ACCOUNTS];
        let mut shadow_flat_charges: [f64; MAX_SHADOW_ACCOUNTS] = [0.0; MAX_SHADOW_ACCOUNTS];
        if include_shadow_lapse_params && let Some(nlg) = product.nlg.as_ref() {
            for (i, shadow_spec) in nlg
                .shadow_accounts
                .iter()
                .take(MAX_SHADOW_ACCOUNTS)
                .enumerate()
            {
                let shadow_av = state
                    .shadow_account_states
                    .get(i)
                    .map_or(0.0, |s| s.account_value);
                let mut exp_pct = 0.0_f64;
                let mut flat = 0.0_f64;
                for charge in &shadow_spec.charges {
                    use super::charges::ChargeBasis;
                    match charge.basis {
                        ChargeBasis::PercentOfPremium => {
                            // Unit premium = 1.0 respects Annual/Monthly gating
                            // while exposing the PerPremium load a top-up sees.
                            exp_pct += charge.calculate(
                                state.policy_month,
                                policy_year,
                                1.0,
                                face_amount,
                                shadow_av,
                                basis,
                            );
                        }
                        ChargeBasis::Flat | ChargeBasis::PerThousand | ChargeBasis::PercentOfAV => {
                            flat += charge.calculate(
                                state.policy_month,
                                policy_year,
                                premium_this_month,
                                face_amount,
                                shadow_av,
                                basis,
                            );
                        }
                    }
                }
                shadow_expense_pcts[i] = exp_pct;
                shadow_flat_charges[i] = flat;
            }
        }

        // CG bucket COI rate — select Table A or B based on CG3 state
        let cg_coi_rate = if nlg_expired {
            0.0
        } else {
            let cg3_is_zero = state
                .cg_bucket_state
                .as_ref()
                .map(|cg| cg.cg3 == 0.0)
                .unwrap_or(true);

            let table = if cg3_is_zero {
                assumptions.cg_coi_table_a
            } else {
                assumptions.cg_coi_table_b
            };

            if let Some(t) = table {
                // Table A is by (issue_age, policy_year), Table B is by attained_age
                let rate = if cg3_is_zero {
                    t.get(&[product.issue_age, policy_year])
                } else {
                    t.get(&[attained_age])
                };
                // CG COI table stores monthly rates directly (per the policy form)
                rate.ok_or_else(|| {
                    ActuarialError::MissingData(format!(
                        "CG COI table '{}' missing rate for {} (product '{}')",
                        t.name,
                        if cg3_is_zero {
                            format!(
                                "issue_age={}, policy_year={}",
                                product.issue_age, policy_year
                            )
                        } else {
                            format!("attained_age={}", attained_age)
                        },
                        product.product_id
                    ))
                })?
            } else if product
                .nlg
                .as_ref()
                .is_some_and(|n| n.enabled && n.cg_buckets.is_some())
                && state.cg_bucket_state.is_some()
            {
                return Err(ActuarialError::MissingData(format!(
                    "CG bucket NLG requires {} on product '{}', but no table was attached",
                    if cg3_is_zero {
                        "cg_coi_table_a"
                    } else {
                        "cg_coi_table_b"
                    },
                    product.product_id
                )));
            } else {
                0.0
            }
        };

        // 7702 rate lookups (0.0 when no table configured; fail loudly on missing cell)
        let cvat_nsp_rate = match assumptions.cvat_nsp_table {
            Some(t) => t.get(&[attained_age]).ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "CVAT NSP table '{}' missing rate for attained_age={} (product '{}')",
                    t.name, attained_age, product.product_id
                ))
            })?,
            None => 0.0,
        };
        let gpt_gsp_rate = match assumptions.gpt_gsp_table {
            Some(t) => t.get(&[product.issue_age]).ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "GPT GSP table '{}' missing rate for issue_age={} (product '{}')",
                    t.name, product.issue_age, product.product_id
                ))
            })?,
            None => 0.0,
        };
        let gpt_glp_rate = match assumptions.gpt_glp_table {
            Some(t) => t.get(&[product.issue_age]).ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "GPT GLP table '{}' missing rate for issue_age={} (product '{}')",
                    t.name, product.issue_age, product.product_id
                ))
            })?,
            None => 0.0,
        };

        Ok(CycleContext {
            // Carried from assumptions so `execute_step` can key trace
            // records correctly. Cloning a non-empty `String` heap-allocates,
            // and the ALM orchestrator sets `assumptions.policy_id` on every
            // outer-cycle call — so without this guard we pay one malloc per
            // policy-month in production. The only consumer is the trace
            // path, so skip the clone whenever this policy won't be traced
            // (no TraceCollector attached, or policy not in the audit set).
            // `String::new()` is allocation-free; downstream trace helpers
            // already short-circuit on empty `context.policy_id`.
            policy_id: if should_trace_policy {
                assumptions.policy_id.clone()
            } else {
                String::new()
            },
            basis,
            policy_month: state.policy_month,
            policy_year,
            attained_age,
            premium_amount: premium_this_month,
            mortality_rate,
            lapse_rate,
            decrement_draw: None,
            credited_rate,
            coi_rate,
            face_amount,
            corridor_factor,
            db_option: product.db_option,
            expense_charge,
            premium_load,
            charge_funds: state.account_value.max(0.0),
            // Neutral default; the UL march loops overwrite this with the
            // computed paying_fraction after build_cycle_context (PR-3).
            premium_suspension_factor: 1.0,
            mortality_improvement_factor,
            surrender_charge,
            guaranteed_rate_monthly,
            bucket_assumptions,
            new_money: assumptions.new_money,
            nlg_required_threshold,
            shadow_coi_rates,
            shadow_coi_rates_len,
            shadow_expense_pcts,
            shadow_flat_charges,
            shadow_interest_rates,
            banded_coi_rates,
            banded_coi_rates_len,
            cg_coi_rate,
            loan_utilization_rate: assumptions.loan_utilization_rate,
            withdrawal_rate_monthly: assumptions.withdrawal_rate / 12.0,
            audit: assumptions.audit,
            record_period_detail: true,
            capture_snapshots: assumptions.capture_snapshots,
            // 7702 rate lookups (resolved above)
            cvat_nsp_rate,
            gpt_gsp_rate,
            gpt_glp_rate,
            // Lapse-prevention backward-walk parameters (OQ-5)
            expense_pct_of_premium: expense_pct_rate,
            flat_charges_this_month: other_expense,
            // Phase 2 fields — computed by cycle steps
            death_benefit: 0.0,
            net_amount_at_risk: 0.0,
        })
    }

    /// Execute a single cycle step on the policy state.
    ///
    /// Steps that compute derived values write to `context` so that later
    /// steps can read them. This is what makes the cycle order meaningful.
    ///
    /// The product reference provides corridor factors for death benefit
    /// calculation, avoiding a per-month clone.
    pub(crate) fn execute_step(
        &self,
        step: CycleStep,
        state: &mut PolicyState,
        context: &mut CycleContext,
        period: &mut MonthlyPeriod,
        product: &UniversalLifeProduct,
    ) -> ActuarialResult<()> {
        match step {
            CycleStep::EnforceTaxLimits => {
                self.step_enforce_tax_limits(state, context, period, product);
            }
            CycleStep::ApplyPremium => self.step_apply_premium(state, context, period, product),
            CycleStep::EvaluateNoLapseGuarantee => {
                self.step_evaluate_no_lapse_guarantee(state, context, period, product);
            }
            CycleStep::CalculateDeathBenefit => {
                self.step_calculate_death_benefit(state, context, period, product);
            }
            CycleStep::CalculateNAAR => {
                self.step_calculate_n_a_a_r(state, context, period, product);
            }
            CycleStep::DeductCOI => self.step_deduct_c_o_i(state, context, period, product),
            CycleStep::DeductExpenseCharges => {
                self.step_deduct_expense_charges(state, context, period, product);
            }
            CycleStep::DeductSurrenderCharges => {
                self.step_deduct_surrender_charges(state, context, period, product);
            }
            CycleStep::CreditInterest => self.step_credit_interest(state, context, period, product),
            CycleStep::ApplyMortality => {
                self.step_apply_mortality(state, context, period, product)?;
            }
            CycleStep::ApplyLapse => {
                self.step_apply_lapse(state, context, period, product)?;
            }
            CycleStep::ApplyOtherDecrements => {
                self.step_apply_other_decrements(state, context, period, product);
            }
            CycleStep::MaintainPolicyLoan => {
                self.step_maintain_policy_loan(state, context, period, product);
            }
            CycleStep::ProcessWithdrawal => {
                self.step_process_withdrawal(state, context, period, product);
            }
            CycleStep::CalculateSurrenderValue => {
                self.step_calculate_surrender_value(state, context, period, product);
            }
            CycleStep::Evaluate7702 => self.step_evaluate7702(state, context, period, product),
            CycleStep::RecordEndOfPeriod => {
                return self.step_record_end_of_period(state, context, period, product);
            }
        }
        Ok(())
    }

    /// Run a single monthly cycle with per-policy overrides.
    ///
    /// Uses `overrides.face_amount` instead of `product.face_amount`, so a
    /// batch need not clone the product.
    pub fn run_cycle_with_overrides(
        &self,
        state: &mut PolicyState,
        product: &UniversalLifeProduct,
        overrides: &PolicyOverrides,
        assumptions: &FlexibleAssumptions,
        premium_this_month: f64,
    ) -> ActuarialResult<MonthlyPeriod> {
        self.run_cycle_with_overrides_with_categories(
            state,
            product,
            overrides,
            assumptions,
            premium_this_month,
            true,
        )
    }

    /// Run a single monthly cycle with per-policy overrides, controlling whether
    /// `expenses_by_category` and `commissions_by_category` maps are populated.
    ///
    /// Non-audit ALM block months only aggregate scalar totals (`acquisition_expense`,
    /// `maintenance_expense`) and immediately drop `MonthlyPeriod`, so skipping
    /// the category-map `String::clone()` + `BTreeMap` node allocations cuts
    /// per-month allocator churn without affecting cash flows or reserves.
    pub fn run_cycle_with_overrides_with_categories(
        &self,
        state: &mut PolicyState,
        product: &UniversalLifeProduct,
        overrides: &PolicyOverrides,
        assumptions: &FlexibleAssumptions,
        premium_this_month: f64,
        record_categories: bool,
    ) -> ActuarialResult<MonthlyPeriod> {
        self.run_cycle_with_overrides_and_decrement(
            state,
            product,
            overrides,
            assumptions,
            premium_this_month,
            record_categories,
            None,
        )
    }

    /// Run a single monthly cycle with per-policy overrides and optional discrete
    /// stochastic decrement draws (`#451`).
    #[expect(clippy::too_many_arguments)]
    pub fn run_cycle_with_overrides_and_decrement(
        &self,
        state: &mut PolicyState,
        product: &UniversalLifeProduct,
        overrides: &PolicyOverrides,
        assumptions: &FlexibleAssumptions,
        premium_this_month: f64,
        record_categories: bool,
        decrement_draw: Option<actuarial_math::policy_month::DiscreteDecrementDraws>,
    ) -> ActuarialResult<MonthlyPeriod> {
        if let Some(d) = decrement_draw
            && (!state.inforce.is_finite() || !d.mortality.is_finite() || !d.lapse.is_finite())
        {
            return Err(ActuarialError::Validation(format!(
                "non-finite inforce ({}) or decrement draws ({}, {}) at month {}",
                state.inforce, d.mortality, d.lapse, state.policy_month
            )));
        }
        let mut context = self.build_cycle_context_with_options(
            state,
            product,
            assumptions,
            premium_this_month,
            Some(overrides.face_amount),
            assumptions.lapse_prevention.is_some(),
        )?;
        context.decrement_draw = decrement_draw;
        self.run_cycle_with_context(state, product, context, assumptions, record_categories)
    }

    /// Freeze policy-year-one premium and book this month's projected company
    /// expense onto `period` (`spec/reserve-expenses` D-1).
    ///
    /// Called from every method that drives the cycle-step loop and produces a
    /// period a reserve may read. It exists once because its inputs are
    /// **beginning-of-month** values that the steps have already overwritten by
    /// the time it runs, and a copy of that capture per call site is a chance
    /// per call site to date an expense a month late — which is how it was got
    /// wrong the first time.
    ///
    /// The expense half is a no-op when `assumptions.expenses` is `None`, which
    /// is what keeps a bundle without expense rows byte-identical. The
    /// first-year-premium freeze is **not** conditional on it: commissions read
    /// the same field, and making it conditional would move a run that carries
    /// commissions and no expenses.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn book_projected_expense_with(
        &self,
        period: &mut MonthlyPeriod,
        assumptions: &FlexibleAssumptions,
        product: &UniversalLifeProduct,
        state: &mut PolicyState,
        context: &CycleContext,
        bom: BeginningOfMonth,
        record_categories: bool,
        expense_schema: Option<&std::sync::Arc<crate::category_map::CategorySchema>>,
    ) -> ActuarialResult<()> {
        // Policy year 1 premium, observed rather than assumed. Frozen once the
        // year closes so `PercentOfFirstYearPremium` rows stop moving.
        if bom.policy_month <= 12 {
            state.first_year_premium = state.cumulative_premiums;
        }

        // Projected company expense. Computed after the steps because the net
        // amount at risk is a step output, and skipped entirely when no
        // expense component resolved — which is what keeps an unconfigured run
        // byte-identical.
        if let Some(expenses) = assumptions.expenses {
            let drivers = ExpenseDrivers {
                policy_month: bom.policy_month,
                policy_year: u16::try_from(bom.policy_month.div_ceil(12)).unwrap_or(u16::MAX),
                face_amount: context.face_amount,
                account_value: bom.account_value.max(0.0) * bom.inforce,
                net_amount_at_risk: context.net_amount_at_risk * bom.inforce,
                premium: period.premium,
                first_year_premium: state.first_year_premium * bom.inforce,
                target_premium: product.target_premium * bom.inforce,
                death_count: if context.decrement_draw.is_some() {
                    if period.realized_decrement
                        == actuarial_math::policy_month::RealizedDecrement::Died
                    {
                        bom.inforce
                    } else {
                        0.0
                    }
                } else {
                    bom.inforce * context.mortality_rate
                },
                surrender_count: if context.decrement_draw.is_some() {
                    if period.realized_decrement
                        == actuarial_math::policy_month::RealizedDecrement::Lapsed
                    {
                        bom.inforce
                    } else {
                        0.0
                    }
                } else {
                    bom.inforce * context.lapse_rate
                },
                inforce: bom.inforce,
                // Maturity (`loans::mature`) is booked before this function runs
                // on the period reaching `maturity_age`, so `period.maturity_benefit`
                // and surviving `state.inforce` are already populated here.
                maturity_count: if period.maturity_benefit > 0.0 {
                    state.inforce
                } else {
                    0.0
                },
            };

            // Two clocks. Policy time is what the row model has; the calendar
            // clock is what a category column inflates on (`bom.calendar_month`:
            // the block clock on the outer march, months since the path started
            // on a path builder).
            //
            // A scenario-resolved inflation arrives as a pre-built cumulative
            // series (`spec/scenario-expense-inflation` D-2), because the
            // factor depends on the whole rate path up to the month rather
            // than the month's rate. It is built per reserve firing and keyed
            // by months since the valuation date, so both clocks read it at the
            // calendar month: the rate path has no issue-dated history to
            // offer a policy clock.
            let (issue_factor, calendar_factor) =
                match assumptions.expense_inflation_series.as_deref() {
                    Some(series) if !series.is_empty() => {
                        let i = (bom.calendar_month.saturating_sub(1)) as usize;
                        let f = series[i.min(series.len() - 1)];
                        (f, f)
                    }
                    // No series: the config resolves itself, which is unchanged for
                    // `Flat` and `Vector` and an error for `Scenario` — and that
                    // error is the point. A Scenario bundle reaching here means
                    // nobody resolved a series for it.
                    _ => {
                        let calendar = expenses.inflation_factor_at(bom.calendar_month)?;
                        let issue = if bom.policy_month == bom.calendar_month
                            || !expenses.has_issue_inflation()
                        {
                            calendar
                        } else {
                            expenses.inflation_factor_at(bom.policy_month)?
                        };
                        (issue, calendar)
                    }
                };

            // Categories: one amount per bucket, kept by name. The GAAP
            // split is summed from them, because `BlockCashFlows` and the
            // ledger still need two totals — the map is the detail
            // beneath, not a replacement for it.
            let factors = crate::expense_category::InflationFactors {
                calendar: calendar_factor,
                issue: issue_factor,
            };
            let adj_factors = expenses.category_adjustment_factors();
            if record_categories
                && let Some(schema) = expense_schema
                && schema.config_len() == expenses.categories.len()
            {
                let mut stack = [0.0_f64; 8];
                let mut heap: Vec<f64>;
                let buf: &mut [f64] = if schema.len() <= stack.len() {
                    &mut stack[..schema.len()]
                } else {
                    heap = vec![0.0_f64; schema.len()];
                    &mut heap
                };
                let mapping = schema.config_to_sorted();
                for (idx, sheet) in expenses.categories.iter().enumerate() {
                    let amount = match adj_factors.and_then(|v| v.get(idx).copied()) {
                        Some(adj) => sheet.monthly_amount_with_adj(&drivers, &factors, adj)?,
                        None => sheet.monthly_amount(&drivers, &factors)?,
                    };
                    buf[mapping[idx]] = amount;
                    if sheet.deferrable {
                        period.acquisition_expense += amount;
                    } else {
                        period.maintenance_expense += amount;
                    }
                }
                period.expenses_by_category =
                    crate::category_map::CategoryMap::from_schema_values(schema, buf);
            } else {
                for (idx, sheet) in expenses.categories.iter().enumerate() {
                    let amount = match adj_factors.and_then(|v| v.get(idx).copied()) {
                        Some(adj) => sheet.monthly_amount_with_adj(&drivers, &factors, adj)?,
                        None => sheet.monthly_amount(&drivers, &factors)?,
                    };
                    if record_categories {
                        period
                            .expenses_by_category
                            .insert(std::sync::Arc::clone(&sheet.name), amount);
                    }
                    if sheet.deferrable {
                        period.acquisition_expense += amount;
                    } else {
                        period.maintenance_expense += amount;
                    }
                }
            }
        }
        Ok(())
    }

    /// Run a cycle from a pre-built context (avoids redundant build_cycle_context call).
    fn run_cycle_with_context(
        &self,
        state: &mut PolicyState,
        product: &UniversalLifeProduct,
        mut context: CycleContext,
        assumptions: &FlexibleAssumptions,
        record_categories: bool,
    ) -> ActuarialResult<MonthlyPeriod> {
        // Beginning-of-month values, captured before the steps move them. An
        // expense assessed on the account value is assessed on the balance the
        // month opened with — and `policy_month` matters just as much, because
        // `RecordEndOfPeriod` advances it, so reading it after the steps dates
        // every expense a month late and an `AtIssue` row never fires at all.
        let bom_account_value = state.account_value;
        let bom_policy_month = state.policy_month;
        let bom_inforce = state.inforce;

        let mut period = MonthlyPeriod::new(
            state.policy_month,
            state.account_value * state.inforce,
            state.inforce,
        );
        if let Some(d) = context.decrement_draw {
            if !state.inforce.is_finite()
                || !d.mortality.is_finite()
                || !d.lapse.is_finite()
                || !context.mortality_rate.is_finite()
                || !context.lapse_rate.is_finite()
            {
                return Err(ActuarialError::Validation(format!(
                    "non-finite inforce ({}), decrement draws ({}, {}), or rates ({}, {}) at month {}",
                    state.inforce,
                    d.mortality,
                    d.lapse,
                    context.mortality_rate,
                    context.lapse_rate,
                    state.policy_month
                )));
            }
            period.realized_decrement = actuarial_math::policy_month::RealizedDecrement::Survived;
        }

        if self.trace.is_some() {
            self.trace_record_beginning_of_period(&context, state);
        }

        for &step in &product.cycle_steps {
            self.execute_step(step, state, &mut context, &mut period, product)?;
        }

        // Maturity: the cycle that carries attained age to `maturity_age`
        // endows the survivors' account value (gross, with the loan it settles
        // beside it). Booked BEFORE `book_projected_expense_with` so
        // `[columns.per_maturity]` sees `period.maturity_benefit > 0.0` and
        // surviving `state.inforce`.
        if state.attained_age_months >= product.maturity_age * 12 {
            crate::loans::mature(state, &mut period);
        }

        let bom = BeginningOfMonth {
            policy_month: bom_policy_month,
            account_value: bom_account_value,
            inforce: bom_inforce,
            calendar_month: assumptions.alm_month.saturating_add(1),
        };
        let exp_schema = if record_categories {
            assumptions.expenses.and_then(|e| e.category_schema())
        } else {
            None
        };
        let comm_schema = if record_categories {
            assumptions.commission_schema.as_ref()
        } else {
            None
        };
        self.book_projected_expense_with(
            &mut period,
            assumptions,
            product,
            state,
            &context,
            bom,
            record_categories,
            exp_schema,
        )?;

        self.book_commissions_with(
            &mut period,
            assumptions,
            product,
            state,
            bom,
            record_categories,
            comm_schema,
        )?;

        Ok(period)
    }

    /// Book this month's commissions onto `period`, on the same
    /// beginning-of-month drivers as the expense.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn book_commissions_with(
        &self,
        period: &mut MonthlyPeriod,
        assumptions: &FlexibleAssumptions,
        product: &UniversalLifeProduct,
        state: &PolicyState,
        bom: BeginningOfMonth,
        record_categories: bool,
        commission_schema: Option<&std::sync::Arc<crate::category_map::CategorySchema>>,
    ) -> ActuarialResult<()> {
        // Commissions. Separate from the expense block because they are a
        // separate assumption with separate accounts — `X5210` first year,
        // `X5220` renewal — and because a commission is not a company expense
        // in the sense the expense categories mean: it is paid to a producer on
        // a premium the policyholder paid.
        //
        // Rides the same beginning-of-month drivers, so the timing subtlety
        // that dated every expense a month late cannot recur here.
        if !assumptions.commissions.is_empty() {
            let drivers = ExpenseDrivers {
                policy_month: bom.policy_month,
                policy_year: u16::try_from(bom.policy_month.div_ceil(12)).unwrap_or(u16::MAX),
                premium: period.premium,
                target_premium: product.target_premium * bom.inforce,
                first_year_premium: state.first_year_premium * bom.inforce,
                inforce: bom.inforce,
                ..Default::default()
            };
            let adj_factors = assumptions.commission_adj_factors.as_deref();
            if record_categories
                && let Some(schema) = commission_schema
                && schema.config_len() == assumptions.commissions.len()
            {
                let mut stack = [0.0_f64; 8];
                let mut heap: Vec<f64>;
                let buf: &mut [f64] = if schema.len() <= stack.len() {
                    &mut stack[..schema.len()]
                } else {
                    heap = vec![0.0_f64; schema.len()];
                    &mut heap
                };
                let mapping = schema.config_to_sorted();
                for (idx, category) in assumptions.commissions.iter().enumerate() {
                    let amount = match adj_factors.and_then(|v| v.get(idx).copied()) {
                        Some(adj) => category.monthly_amount_with_adj(&drivers, adj)?,
                        None => category.monthly_amount(&drivers)?,
                    };
                    buf[mapping[idx]] = amount;
                }
                period.commissions_by_category =
                    crate::category_map::CategoryMap::from_schema_values(schema, buf);
            } else {
                for (idx, category) in assumptions.commissions.iter().enumerate() {
                    let amount = match adj_factors.and_then(|v| v.get(idx).copied()) {
                        Some(adj) => category.monthly_amount_with_adj(&drivers, adj)?,
                        None => category.monthly_amount(&drivers)?,
                    };
                    if record_categories {
                        period
                            .commissions_by_category
                            .insert(std::sync::Arc::clone(&category.name), amount);
                    }
                }
            }
        }
        Ok(())
    }

    /// Initialize a UL policy state for an outer march or solve-only march,
    /// preserving IUL bucket structure and attaching basic/enhanced NLG, loan,
    /// and withdrawal state uniformly across every projection entry point.
    fn init_ul_outer_state(
        product: &UniversalLifeProduct,
        face_amount: f64,
        initial_premium: f64,
        minimum_monthly_premium: Option<f64>,
        assumptions: &FlexibleAssumptions,
    ) -> ActuarialResult<PolicyState> {
        let mut state =
            PolicyState::from_ul_product_with_face(product, initial_premium, face_amount);
        state.basic_nlg = BasicNlgState::for_policy(
            product.basic_nlg.as_ref(),
            product.issue_age,
            face_amount,
            minimum_monthly_premium,
            assumptions.basic_nlg_mmp_table,
            0.0,
            1,
        )
        .map_err(ActuarialError::FlexibleProduct)?;
        state.engage_enhanced_nlg(product.nlg.as_ref());
        if product.loan_spec.is_some() {
            state.loan_state = Some(LoanState::default());
        }
        if let Some(ref wd) = product.withdrawal_spec {
            let loan_balance = state.loan_owed();
            state.withdrawal_state = Some(WithdrawalState {
                free_remaining_this_year: (state.account_value - loan_balance).max(0.0)
                    * wd.free_withdrawal_pct,
                cumulative_withdrawals: 0.0,
                cumulative_face_reduction: 0.0,
            });
        }
        Ok(state)
    }

    /// Unified UL outer-march builder shared by `project_ul`,
    /// `project_ul_with_reserves`, `project_ul_with_overrides`, and
    /// `project_ul_with_reserves_and_overrides_with_solves`.
    ///
    /// Guarantees identical state seeding (including IUL buckets), maturity
    /// horizon (`product.maturity_age * 12`), overloan termination, premium
    /// strategy (`Level`, `NlgMinimum`, `SolveToMaturity` with error propagation),
    /// and solve metadata across all four outer-march entry points.
    fn project_ul_outer(
        &self,
        product: &UniversalLifeProduct,
        overrides: Option<&PolicyOverrides>,
        assumptions: &FlexibleAssumptions,
        initial_premium: f64,
        inner_config: Option<&InnerLoopConfig>,
        shared_solves: Option<&[Option<std::sync::Arc<crate::dispatch::AtIssueSolve>>]>,
    ) -> ActuarialResult<FlexibleProjection> {
        let face_amount = overrides.map_or(product.face_amount, |o| o.face_amount);
        let planned_annual_premium = overrides.map_or(product.target_premium, |o| o.annual_premium);
        let premium_mode = overrides
            .and_then(|o| o.premium_mode)
            .unwrap_or(product.premium_mode);

        // Validate inputs
        validate_age(product.issue_age)?;
        validate_positive(face_amount, "face_amount")?;
        validate_non_negative(
            planned_annual_premium,
            if overrides.is_some() {
                "annual_premium"
            } else {
                "target_premium"
            },
        )?;
        validate_non_negative(initial_premium, "initial_premium")?;

        // Premium mode must evenly divide 12
        if product.premium_mode == 0 || 12 % product.premium_mode != 0 {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Invalid premium_mode {}. Must be 1 (annual), 2 (semi-annual), 4 (quarterly), or 12 (monthly).",
                product.premium_mode
            )));
        }
        if premium_mode == 0 || 12 % premium_mode != 0 {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Invalid premium_mode override {}. Must be 1, 2, 4, or 12.",
                premium_mode
            )));
        }

        // Determine projection length using `product.maturity_age` uniformly.
        let max_months = assumptions
            .max_months
            .unwrap_or(self.config.max_projection_months);
        let limiting_age_months: u32 = product.maturity_age * 12;
        let max_duration = limiting_age_months.saturating_sub(product.issue_age * 12);
        let projection_months = max_months.min(max_duration);

        let mut state = Self::init_ul_outer_state(
            product,
            face_amount,
            initial_premium,
            overrides.and_then(|o| o.minimum_monthly_premium),
            assumptions,
        )?;
        let mut projection =
            FlexibleProjection::with_capacity(&product.product_id, projection_months as usize);

        // SolveToMaturity pre-solve: if planned premium is 0, run bisection solver
        // before entering the projection loop (planned-premium-wins). Propagates
        // solver errors rather than silently falling back to $0 premium.
        let mut solve_result_opt: Option<solve_to_maturity::SolveToMaturityResult> = None;
        let base_annual_premium = match &assumptions.premium_strategy {
            PremiumStrategy::Level | PremiumStrategy::NlgMinimum => planned_annual_premium,
            PremiumStrategy::SolveToMaturity => {
                if planned_annual_premium > 0.0 {
                    planned_annual_premium
                } else {
                    let policy = match overrides {
                        Some(o) => solve_to_maturity::SolvePolicy {
                            face_amount: o.face_amount,
                            premium_mode,
                            minimum_monthly_premium: o.minimum_monthly_premium,
                        },
                        None => solve_to_maturity::SolvePolicy::of_product(product),
                    };
                    let result = solve_to_maturity::solve_to_maturity_premium(
                        self,
                        product,
                        policy,
                        assumptions,
                        0.0,
                    )?;
                    let premium = result.solved_premium;
                    solve_result_opt = Some(result);
                    premium
                }
            }
        };

        let (premium_per_payment, payment_interval) =
            actuarial_math::policy_month::conventions::modal_schedule(
                base_annual_premium,
                premium_mode,
            );
        let nlg_monthly_rate = product
            .nlg
            .as_ref()
            .filter(|s| s.enabled && s.accumulate_with_interest)
            .map(|s| s.accumulation_rate_monthly)
            .unwrap_or(0.0);
        let premium = if matches!(&assumptions.premium_strategy, PremiumStrategy::NlgMinimum) {
            PremiumPlan::NlgMinimum {
                annual: base_annual_premium,
                mode: premium_mode,
                accumulation_rate_monthly: nlg_monthly_rate,
            }
        } else {
            PremiumPlan::Modal {
                per_payment: premium_per_payment,
                interval: payment_interval,
            }
        };

        let owned_solves: Vec<Option<std::sync::Arc<crate::dispatch::AtIssueSolve>>> =
            match (inner_config, shared_solves) {
                (Some(inner), None) => inner
                    .valuations
                    .iter()
                    .map(|val| {
                        self.build_at_issue_solve(
                            product,
                            val,
                            premium_per_payment,
                            payment_interval,
                            face_amount,
                            state.issue_year,
                        )
                        .map(std::sync::Arc::new)
                    })
                    .collect(),
                _ => Vec::new(),
            };
        let precomputed_solves = shared_solves.unwrap_or(&owned_solves);

        let ended = self.march(
            &mut state,
            product,
            assumptions,
            &March {
                horizon_months: projection_months,
                premium,
                termination: Termination::Reported { overloan: true },
                face_amount_override: overrides.map(|o| o.face_amount),
                expense: ExpenseBooking::AtAlmMonth,
                suspends_premium: true,
                prevents_lapse: true,
            },
            &mut ProjectionCollector {
                projection: &mut projection,
                reserves: inner_config.map(|inner| OuterReserves {
                    engine: self,
                    product,
                    inner,
                    premium_per_payment,
                    payment_interval,
                    face_amount: overrides.map(|o| o.face_amount),
                    precomputed_solves,
                }),
            },
        )?;
        projection.termination_reason = ended.reason();

        // Finalize
        projection.finalize(assumptions.credited_rate_monthly);

        // Record solve metadata from SolveToMaturity (if the solve ran).
        if let Some(ref result) = solve_result_opt {
            projection.solved_premium = Some(result.solved_premium);
            projection.endowment_not_achievable = !result.achieved_endowment;
            if !result.achieved_endowment {
                tracing::warn!(
                    product_id = %product.product_id,
                    cap_premium = result.solved_premium,
                    final_residual = result.final_residual,
                    "SolveToMaturity: endowment not achievable within §7702 cap; \
                     projection continues with cap premium as Level premium"
                );
            }
        }

        Ok(projection)
    }

    /// Project a Universal Life product
    pub fn project_ul(
        &self,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        initial_premium: f64,
    ) -> ActuarialResult<FlexibleProjection> {
        self.project_ul_outer(product, None, assumptions, initial_premium, None, None)
    }

    /// Run an inner loop projection from a state snapshot.
    ///
    /// Executes the same cycle mechanics as `project_ul()` but accumulates
    /// PV scalars into an `InnerLoopAccumulator` instead of storing per-period
    /// detail. Returns an `InnerLoopResult` with the reserve computed by
    /// `reserve_fn`.
    pub fn project_inner_loop(
        &self,
        state_snapshot: &PolicyState,
        product: &UniversalLifeProduct,
        valuation: &InnerLoopValuation,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
    ) -> ActuarialResult<InnerLoopResult> {
        self.project_inner_loop_to(
            state_snapshot,
            product,
            valuation,
            outer_premium_per_payment,
            outer_payment_interval,
            None,
        )
        .map(|(result, _)| result)
    }

    /// `project_inner_loop` that also returns the projection's end state,
    /// stopping after `stop_after` cycles when given. The stopped variant is
    /// how a test reaches "the policy state `k` months later on the
    /// valuation basis" without a second copy of the loop
    /// (spec/reserve-carry-path acceptance test 2); its reserve is partial
    /// and not meaningful.
    pub(crate) fn project_inner_loop_to(
        &self,
        state_snapshot: &PolicyState,
        product: &UniversalLifeProduct,
        valuation: &InnerLoopValuation,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
        stop_after: Option<u32>,
    ) -> ActuarialResult<(InnerLoopResult, PolicyState)> {
        self.inner_loop_run(
            state_snapshot,
            product,
            valuation,
            outer_premium_per_payment,
            outer_payment_interval,
            None,
            stop_after,
            false,
            None,
            valuation.assumptions.emit_carry_path,
        )
    }

    /// The inner loop behind `project_inner_loop_to` and the identity
    /// fast path of `project_inner_loop_with_face_amount_recipe_aware_with_fund`:
    /// the march on the
    /// valuation basis, collecting present values. `face_amount_override`
    /// reaches the cycle context; `audit` keeps every month's period;
    /// `carry_fund` (with `emit_carry_path`) rolls the carry path to the
    /// anchor struck from the fund's end state. Projected company expense is
    /// booked when the basis has expense rows (#231); a basis set to
    /// `company_expense = "exclude"` has none.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn inner_loop_run(
        &self,
        state_snapshot: &PolicyState,
        product: &UniversalLifeProduct,
        valuation: &InnerLoopValuation,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
        face_amount_override: Option<f64>,
        stop_after: Option<u32>,
        audit: bool,
        carry_fund: Option<&CarryFund<'_>>,
        emit_carry_path: bool,
    ) -> ActuarialResult<(InnerLoopResult, PolicyState)> {
        let (outer_premium_per_payment, outer_payment_interval) = valuation
            .recipe
            .as_ref()
            .map(|r| r.premium_mode)
            .unwrap_or_default()
            .resolve_schedule(outer_premium_per_payment, outer_payment_interval);

        self.inner_loop_run_with_fn(
            state_snapshot,
            product,
            &valuation.assumptions,
            Some(valuation.basis_name.as_str()),
            valuation.premium_per_payment,
            valuation.floor_at_zero,
            valuation.reserve_fn.as_ref(),
            outer_premium_per_payment,
            outer_payment_interval,
            face_amount_override,
            stop_after,
            audit,
            carry_fund,
            emit_carry_path,
        )
    }

    /// Borrow-only core of [`Self::inner_loop_run`] that takes `&FlexibleAssumptions`
    /// and a borrowed `&dyn Fn` without cloning `FlexibleAssumptions`,
    /// allocating a placeholder `basis_name`, or boxing an `Arc` closure.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn inner_loop_run_with_fn(
        &self,
        state_snapshot: &PolicyState,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        basis_name: Option<&str>,
        valuation_premium_per_payment: Option<f64>,
        floor_at_zero: bool,
        reserve_fn: &dyn Fn(&InnerLoopAccumulator) -> f64,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
        face_amount_override: Option<f64>,
        stop_after: Option<u32>,
        audit: bool,
        carry_fund: Option<&CarryFund<'_>>,
        emit_carry_path: bool,
    ) -> ActuarialResult<(InnerLoopResult, PolicyState)> {
        let mut state = state_snapshot.for_inner_loop();

        let premium_per_payment =
            valuation_premium_per_payment.unwrap_or(outer_premium_per_payment);

        let max_months = assumptions
            .max_months
            .unwrap_or(self.config.max_projection_months);
        let remaining = (product.maturity_age * 12).saturating_sub(state.attained_age_months);
        let capacity = max_months.min(remaining) as usize;

        let discount_rate_monthly =
            actuarial_math::interest::monthly_equivalent(assumptions.discount_rate);
        // Same running-factor rewrite as `FlexibleProjection::finalize`:
        // one divide per month instead of `powi(-offset)` (600-month inner
        // loops × N bases × N policies). Curve path is unchanged. The curve
        // binding is loop-invariant, so resolve it once here.
        let one_plus_r = 1.0 + discount_rate_monthly;
        let discount_curve = match &assumptions.discount_source {
            Some(actuarial_math::interest::DiscountSource::Curve(c)) => Some(c),
            _ => None,
        };

        let mut collect = PvCollector::new(discount_curve, one_plus_r);
        // recipe-path-gpvad REQ-101: the monthly net cash flow, only when
        // the basis asked for it (no allocation otherwise).
        collect.net_cash_flows = assumptions
            .emit_net_cash_flows
            .then(|| Vec::with_capacity(capacity));
        // reserve-carry-path FR-2: the per-month stream, only when asked.
        collect.carry_stream =
            (emit_carry_path && carry_fund.is_none()).then(|| CarryStream::with_capacity(capacity));
        collect.audit_periods = audit.then(|| Vec::with_capacity(capacity));

        self.march(
            &mut state,
            product,
            assumptions,
            &March {
                horizon_months: stop_after.map_or(max_months, |s| max_months.min(s)),
                premium: PremiumPlan::Modal {
                    per_payment: premium_per_payment,
                    interval: outer_payment_interval,
                },
                termination: Termination::Standard,
                face_amount_override,
                // #231: the identity reserve books company expense like the
                // other valuation paths. Only when the basis has rows: a basis
                // without (or set to exclude, which strips them) stays
                // byte-identical, state included (reserve-expenses NFR-001).
                expense: if assumptions.expenses.is_some() {
                    ExpenseBooking::FromPathStart
                } else {
                    ExpenseBooking::None
                },
                suspends_premium: false,
                prevents_lapse: false,
            },
            &mut collect,
        )?
        .into_result()?;
        let PvCollector {
            mut acc,
            net_cash_flows,
            carry_stream,
            audit_periods,
            ..
        } = collect;

        acc.final_account_value = state.account_value;
        acc.final_surrender_value = state.surrender_value;

        let raw_reserve = reserve_fn(&acc);
        let reserve = if floor_at_zero {
            raw_reserve.max(0.0)
        } else {
            raw_reserve
        };

        // reserve-carry-path FR-2: the backward pass, with the same discount
        // the firing used — flat: (1+r)^-n; curve: the spot factor at tenor n.
        let df = |n: u32| match discount_curve {
            Some(c) => c.discount_factor(n),
            None => one_plus_r.powi(-(n as i32)),
        };
        let carry_path = match carry_fund.filter(|_| emit_carry_path) {
            Some(fund) => {
                // Roll to the anchor: the valuation reserve struck from the
                // expected state at the end of the walk, per unit in force
                // there (`for_inner_loop` resets in force to one).
                let (anchor, _) = self.inner_loop_run_with_fn(
                    fund.state_at_end,
                    product,
                    assumptions,
                    basis_name,
                    valuation_premium_per_payment,
                    floor_at_zero,
                    reserve_fn,
                    outer_premium_per_payment,
                    outer_payment_interval,
                    face_amount_override,
                    None,
                    audit,
                    None,
                    false,
                )?;
                Some(fund.per_unit_path_to_anchor(
                    &anchor.accumulator,
                    df,
                    reserve_fn,
                    floor_at_zero,
                ))
            }
            None => carry_stream.map(|cs| {
                cs.per_unit_path(
                    df,
                    (state.account_value, state.surrender_value),
                    reserve_fn,
                    floor_at_zero,
                )
            }),
        };

        Ok((
            InnerLoopResult {
                basis_name: basis_name.map(str::to_string).unwrap_or_default(),
                reserve,
                accumulator: acc,
                audit_periods: audit_periods.unwrap_or_default(),
                liability_duration: None,
                net_cash_flows,
                breakdown: None,
                carry_path,
            },
            state,
        ))
    }

    /// **Phase 9.5** — Recipe-aware inner-loop dispatcher.
    ///
    /// Delegates to `project_inner_loop` (the legacy fast path) when the
    /// valuation's recipe is `None` or `is_phase0_identity()`. Otherwise
    /// builds `DispatcherInputs` and routes through
    /// `compute_reserve_breakdown`, surfacing the recipe's reported
    /// reserve (`breakdown.reported_reserve.unwrap_or(breakdown.nsl)`)
    /// as the `InnerLoopResult.reserve`.
    ///
    /// **Identity-bypass invariant**: every Phase 0 recipe (= every
    /// legacy basis hydrated to a recipe via `from_legacy`) takes the
    /// fast path. The hot-path benchmarks (`ul_banded_benchmark`,
    /// `policy_id_clone_bench`) are unaffected by Phase 9.5 because
    /// none of the standard product TOMLs declare non-identity recipes.
    ///
    /// **Recipe limitations (Phase 9.5 first slice)**: recipes that
    /// require `prescribed_assumptions` (NPR floor) or a
    /// `scenario_registry` (SR fan-out) error clearly at dispatch time
    /// — the engine can't yet supply those on a per-month basis.
    /// Deterministic UL-CRVM / AG38 §7 / AG38 §8D recipes work
    /// end-to-end since they don't need either.
    pub fn project_inner_loop_recipe_aware(
        &self,
        state_snapshot: &PolicyState,
        product: &UniversalLifeProduct,
        valuation: &InnerLoopValuation,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
    ) -> ActuarialResult<InnerLoopResult> {
        self.project_inner_loop_recipe_aware_with_solve(
            state_snapshot,
            product,
            valuation,
            outer_premium_per_payment,
            outer_payment_interval,
            None,
            None,
        )
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn project_inner_loop_recipe_aware_with_solve(
        &self,
        state_snapshot: &PolicyState,
        product: &UniversalLifeProduct,
        valuation: &InnerLoopValuation,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
        face_amount_override: Option<f64>,
        precomputed_solve: Option<&crate::dispatch::AtIssueSolve>,
    ) -> ActuarialResult<InnerLoopResult> {
        // Route every recipe (including identity recipes) through the single
        // dispatcher; only recipe-less valuations fall back to `inner_loop_run`.
        let Some(recipe) = &valuation.recipe else {
            return self
                .inner_loop_run(
                    state_snapshot,
                    product,
                    valuation,
                    outer_premium_per_payment,
                    outer_payment_interval,
                    face_amount_override,
                    None,
                    valuation.assumptions.audit,
                    None,
                    valuation.assumptions.emit_carry_path,
                )
                .map(|(result, _)| result);
        };

        // Non-identity dispatch.
        let state = state_snapshot.for_inner_loop();
        let assumptions = &valuation.assumptions;
        let max_months = assumptions
            .max_months
            .unwrap_or(self.config.max_projection_months);
        let limiting_age_months: u32 = product.maturity_age * 12;
        let remaining = limiting_age_months.saturating_sub(state.attained_age_months);
        let horizon_months = max_months.min(remaining);
        let gross_annual_premium =
            outer_premium_per_payment * (12 / outer_payment_interval.max(1)) as f64;

        let inputs = crate::dispatch::DispatcherInputs {
            emit_carry_path: assumptions.emit_carry_path,
            carry_fund: None,
            recipe,
            engine: self,
            product,
            face_amount_override,
            assumptions,
            // Phase 9.6 — thread the optional prescribed / alt-min /
            // scenario-registry context from the valuation. Recipes
            // that don't need a particular field leave it None;
            // recipes that need it but the caller forgot to attach
            // error clearly inside the dispatcher.
            alt_min_assumptions: valuation.alt_min_assumptions.as_ref(),
            prescribed_assumptions: valuation.prescribed_assumptions.as_ref(),
            scenario_registry: valuation.scenario_registry,
            state: &state,
            gross_annual_premium,
            // The policy's actual mode, recovered from the outer schedule
            // (interval = 12/mode for the valid modes 1, 2, 4, 12).
            actual_premium_mode: (12 / outer_payment_interval.max(1)).max(1),
            horizon_months,
            precomputed_solve,
            // Settled at the top of the dispatch for a `gmp` recipe.
            policy_gmp: None,
            named_assumptions: None,
            bound_scenario: None,
            group_exclusion: None,
            valuation_date: None,
        };
        let breakdown = crate::dispatch::compute_reserve_breakdown(&inputs)?;
        // Reserve-trace emit (audit-flagged policies only). Same gate as
        // every other phase: production runs (no audit set configured)
        // hit `should_trace` returning false and emit nothing.
        if self.should_trace(&assumptions.policy_id) {
            crate::reserve_trace::emit_breakdown(
                self,
                &breakdown,
                &assumptions.policy_id,
                state.policy_month,
                &valuation.basis_name,
            );
        }
        // Phase 14: when MaxOf populated reported_reserve, that's the
        // posted value; otherwise fall back to NSL (the recipe's
        // primary computed reserve).
        let reserve = breakdown.reported_reserve.unwrap_or(breakdown.nsl);
        // Optional zero-floor (preserves legacy behavior). Phase 5+
        // recipes that include FloorKind::Zero already floor inside
        // the dispatcher; this guards the few cases where the
        // valuation says "always non-negative" but the recipe didn't
        // declare a Zero floor.
        let reserve = if valuation.floor_at_zero {
            reserve.max(0.0)
        } else {
            reserve
        };

        // reserve-carry-path PR-2b: the carried months get the same floor.
        let carry_path = breakdown.carry_path.clone().map(|mut p| {
            if valuation.floor_at_zero {
                for x in p.r.iter_mut() {
                    *x = x.max(0.0);
                }
            }
            p
        });

        // Build a placeholder accumulator. Phase 9.5 doesn't have a
        // PV-stream view of recipe-driven reserves (the dispatcher
        // produces a structural breakdown rather than discounted
        // cash-flow sums); future phases may surface NSL-line-items.
        let acc = InnerLoopAccumulator {
            final_account_value: state.account_value,
            final_surrender_value: state.surrender_value,
            ..Default::default()
        };

        Ok(InnerLoopResult {
            basis_name: valuation.basis_name.clone(),
            reserve,
            accumulator: acc,
            audit_periods: Vec::new(),
            // R6: surface the cash-flow-method liability duration (None unless
            // the basis requested accumulation) before the breakdown moves.
            liability_duration: breakdown.liability_duration,
            // recipe-path-gpvad REQ-105: the walk's net cash flow, read from
            // one place whether the recipe dispatched or not.
            net_cash_flows: breakdown.net_cash_flows.clone(),
            // Carry the breakdown so the ALM orchestrator can persist
            // comparison-value data (basic_reserve, alt_min, floors, NSL)
            // to policy_reserve_breakdown for audit policies.
            breakdown: Some(breakdown),
            carry_path,
        })
    }

    /// Build an **at-issue projection path** under guaranteed assumptions.
    ///
    /// Phase 1 of the reserve-recipe framework introduces this projection
    /// for UL-CRVM Alpha/Beta solving (and related pre-stochastic methods
    /// like AG38 segmented and XXX). The path starts from a fresh
    /// issue-date `PolicyState` (policy month 1, attained age = issue age,
    /// account value = `initial_premium`) and runs the same cycle steps
    /// as the engine's outer loop forward to the requested horizon.
    ///
    /// Returns the materialized `Vec<MonthlyPeriod>` so downstream slots
    /// (Phase 2's Alpha/Beta solver, Phase 4's deficiency overlay) can
    /// look up specific months — e.g. month 13 for the start-of-year-2
    /// PV(DB) used by Beta.
    ///
    /// # Path-storing vs PV-accumulating
    ///
    /// `project_inner_loop` accumulates PV scalars and discards per-period
    /// detail (zero allocation per cycle, suitable for inforce-pool reserve
    /// runs). The at-issue projection is *path-storing* — Phase 2 needs
    /// `guaranteed_db[t]` for every month from issue to maturity to solve
    /// Alpha/Beta. The cost is one `Vec<MonthlyPeriod>` per policy + basis
    /// where the recipe's `ProjectionsSpec` requires it. The Phase 1
    /// invariant is that this method is only called when
    /// `recipe.requires_at_issue_projection()` returns true.
    ///
    /// # Arguments
    ///
    /// - `product` — the UL product to project.
    /// - `assumptions` — guaranteed-basis assumptions (mortality, lapse,
    ///   interest). Typically built from the recipe's per-path
    ///   `assumption_set` override or the basis-level default.
    /// - `initial_premium` — the gross annual premium (or modal premium ×
    ///   premiums_per_year) used to seed the at-issue account value.
    /// - `horizon_months` — how far forward to project. For Alpha/Beta
    ///   solving this is typically a full lifetime (`maturity_age × 12 -
    ///   issue_age × 12`).
    pub fn project_at_issue_path(
        &self,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        initial_premium: f64,
        horizon_months: u32,
        face_amount_override: Option<f64>,
    ) -> ActuarialResult<Vec<MonthlyPeriod>> {
        self.project_at_issue_path_with_funding(
            product,
            assumptions,
            AtIssueFunding::HybridLegacy { initial_premium },
            horizon_months,
            face_amount_override,
        )
    }

    /// [`project_at_issue_path`](Self::project_at_issue_path) with an
    /// explicit funding pattern (ul-model-reg-gmf REQ-320 / DEC-304).
    ///
    /// `HybridLegacy` is byte-identical to `project_at_issue_path`;
    /// `LevelModal` is the Model Reg GMP-funded track (design §3.4).
    pub fn project_at_issue_path_with_funding(
        &self,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        funding: AtIssueFunding,
        horizon_months: u32,
        face_amount_override: Option<f64>,
    ) -> ActuarialResult<Vec<MonthlyPeriod>> {
        let remaining = (product.maturity_age * 12).saturating_sub(product.issue_age * 12);
        let mut path: Vec<MonthlyPeriod> =
            Vec::with_capacity(horizon_months.min(remaining) as usize);
        self.for_each_at_issue_period(
            product,
            assumptions,
            funding,
            horizon_months,
            face_amount_override,
            |period| path.push(period),
        )?;
        Ok(path)
    }

    /// The at-issue march behind
    /// [`project_at_issue_path_with_funding`](Self::project_at_issue_path_with_funding),
    /// handing each month's period to `emit` instead of storing it.
    pub(crate) fn for_each_at_issue_period(
        &self,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        funding: AtIssueFunding,
        horizon_months: u32,
        face_amount_override: Option<f64>,
        mut emit: impl FnMut(MonthlyPeriod),
    ) -> ActuarialResult<()> {
        struct EmitCollector<F>(F);

        impl<F: FnMut(MonthlyPeriod)> crate::march::Collect for EmitCollector<F> {
            #[inline]
            fn month(
                &mut self,
                _offset: u32,
                _period: &mut MonthlyPeriod,
                _state: &PolicyState,
                _matured: bool,
            ) -> ActuarialResult<()> {
                Ok(())
            }

            #[inline]
            fn keeps(&self) -> bool {
                true
            }

            #[inline]
            fn keep(&mut self, period: MonthlyPeriod) {
                (self.0)(period);
            }
        }

        self.march_at_issue(
            product,
            assumptions,
            funding,
            horizon_months,
            face_amount_override,
            &mut EmitCollector(&mut emit),
        )
    }

    /// Run the statutory at-issue march with a custom [`crate::march::Collect`]
    /// visitor so streaming callers (e.g. GMP trials) can inspect periods without
    /// populating category maps, moving `MonthlyPeriod`, or continuing past crash.
    pub(crate) fn march_at_issue<C: crate::march::Collect>(
        &self,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        funding: AtIssueFunding,
        horizon_months: u32,
        face_amount_override: Option<f64>,
        collect: &mut C,
    ) -> ActuarialResult<()> {
        let face_amount = face_amount_override.unwrap_or(product.face_amount);
        // The hybrid seed keeps the product's modal convention (the at-issue
        // boundary in `ReservePremiumMode`); GMP funding pays at the policy's.
        let payment_interval = match funding {
            AtIssueFunding::LevelModal { premium_mode, .. } => 12 / premium_mode.max(1),
            AtIssueFunding::HybridLegacy { .. } => 12 / product.premium_mode.max(1),
        };
        let (seed_av, premium_per_payment) = match funding {
            // Construct a fresh at-issue policy state. Mirrors `project_ul`'s
            // seeding so the at-issue projection produces an identical path
            // to the engine's production projector when called with matching
            // arguments — this is the cross-validation invariant Phase 1's
            // golden test pins. `from_ul_product` is exactly
            // `new_ul(premium, product.face_amount, issue_age)`, so a face
            // override seeds the identical state with `death_benefit` swapped —
            // byte-identical to cloning the product with the override.
            //
            // Recurring premium follows the product's `target_premium`
            // moded by `premium_mode` — the same convention `project_ul`
            // uses. The `initial_premium` parameter only seeds the initial
            // account value (one-time deposit at issue).
            AtIssueFunding::HybridLegacy { initial_premium } => (
                initial_premium,
                product.target_premium / product.premium_mode.max(1) as f64,
            ),
            // Model Reg GMP funding: the policy opens at ZERO AV and the
            // level modal premium is collected in-cycle at issue and at
            // every payment boundary (the PR #175 issue-collection
            // convention), so percent-of-premium loads apply to every
            // payment uniformly — unlike the hybrid seed, which bypasses
            // ApplyPremium for the opening deposit.
            AtIssueFunding::LevelModal { modal_premium, .. } => (0.0, modal_premium),
        };
        let mut state = PolicyState::from_ul_product_with_face(product, seed_av, face_amount);

        // No lapse in a statutory at-issue solve. This path feeds the CRVM
        // valuation net premium (Alpha/Beta), the NPR prescribed net premium,
        // and the AtEvent mid-life solves — all guaranteed-basis valuation
        // constructs that assume persistence to maturity (UL Model Reg). The
        // net premium is a mortality/interest quantity: `derive_commutation`
        // rebuilds survivorship `l[t]` from `q_m` alone and never reads the
        // path's lapse-laden `inforce`, so lapse only ever entered the solve by
        // *truncating the projection* — the `account_value < 0` (dynamic) and
        // `inforce <= 0.5` (decrement) breaks. Both are removed here so the
        // solve runs the full to-maturity survivorship, bounded only by the
        // horizon and mortality-table exhaustion. The reprojected
        // `AtValuation` path keeps policyholder lapse — it is a separate
        // projection (`project_reprojected_path`), so it is untouched.
        self.march(
            &mut state,
            product,
            assumptions,
            &March {
                horizon_months,
                premium: PremiumPlan::Modal {
                    per_payment: premium_per_payment,
                    interval: payment_interval,
                },
                termination: Termination::None,
                face_amount_override,
                expense: ExpenseBooking::FromPathStart,
                suspends_premium: false,
                prevents_lapse: false,
            },
            collect,
        )?
        .into_result()?;
        Ok(())
    }

    /// Build a **reprojected projection path** from a current policy
    /// state under guaranteed (or alternate-minimum) assumptions.
    ///
    /// Mirrors [`project_inner_loop`](Self::project_inner_loop) but is
    /// *path-storing* — every `MonthlyPeriod` is captured in a `Vec` so
    /// downstream slots can read specific months. Used by Phase 1's
    /// `build_projection_map` to populate the `"reprojected"` entry when
    /// the recipe's `ProjectionsSpec::Named` asks for it. The engine's
    /// existing reserve hot path continues to use the PV-accumulating
    /// `project_inner_loop` — this method is reserved for recipe-driven
    /// flows that need full path detail.
    #[expect(clippy::too_many_arguments)] // cohesive projection inputs + face override
    pub fn project_reprojected_path_to(
        &self,
        state_snapshot: &PolicyState,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
        horizon_months: u32,
        face_amount_override: Option<f64>,
    ) -> ActuarialResult<(Vec<MonthlyPeriod>, PolicyState)> {
        self.project_reprojected_path_to_with(
            state_snapshot,
            product,
            assumptions,
            outer_premium_per_payment,
            outer_payment_interval,
            horizon_months,
            face_amount_override,
            None,
        )
    }

    /// `project_reprojected_path_to` with the recipe's premium for a policy
    /// with a no-lapse guarantee. `None`, or a policy without a guarantee,
    /// pays the planned premium, as the carry paths always do.
    #[expect(clippy::too_many_arguments)]
    pub fn project_reprojected_path_to_with(
        &self,
        state_snapshot: &PolicyState,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
        horizon_months: u32,
        face_amount_override: Option<f64>,
        guaranteed_premium: Option<GuaranteedPremium>,
    ) -> ActuarialResult<(Vec<MonthlyPeriod>, PolicyState)> {
        // The per-policy face already rides on `state_snapshot.death_benefit`;
        // the override is threaded to the cycle context so per-month DB / NAAR
        // re-derivation matches the clone path for face-dependent (e.g.
        // increasing-DB) products. `None` ⇒ `product.face_amount`.
        let mut state = state_snapshot.for_inner_loop();
        let remaining = (product.maturity_age * 12).saturating_sub(state.attained_age_months);
        let mut path: Vec<MonthlyPeriod> =
            Vec::with_capacity(horizon_months.min(remaining) as usize);
        // Reserves honour no-lapse guarantees (actuary, 2026-09-29): a policy
        // whose product carries one is projected on the recipe's premium.
        let plan =
            guaranteed_premium.filter(|_| state.carries_no_lapse_guarantee(product.nlg.as_ref()));
        // A negative account value stays in force only under a no-lapse
        // guarantee; premium is the only way back from it (actuary,
        // 2026-09-29). The valuation state is in force by assumption.
        let (premium, termination) = match plan {
            Some(GuaranteedPremium::KeepInForce) => {
                (PremiumPlan::KeepInForce, Termination::KeepInForce)
            }
            // The GMP at the policy's own mode, from the valuation date.
            Some(GuaranteedPremium::Gmp {
                modal_premium,
                premium_mode,
            }) => (
                PremiumPlan::Modal {
                    per_payment: modal_premium,
                    interval: 12 / premium_mode.max(1),
                },
                Termination::Standard,
            ),
            None => (
                PremiumPlan::Modal {
                    per_payment: outer_premium_per_payment,
                    interval: outer_payment_interval,
                },
                Termination::Standard,
            ),
        };
        self.march(
            &mut state,
            product,
            assumptions,
            &March {
                horizon_months,
                premium,
                termination,
                face_amount_override,
                expense: ExpenseBooking::FromPathStart,
                suspends_premium: false,
                prevents_lapse: false,
            },
            &mut |period| path.push(period),
        )?
        .into_result()?;
        Ok((path, state))
    }

    /// `project_reprojected_path_to` without the end state.
    #[expect(clippy::too_many_arguments)]
    pub fn project_reprojected_path(
        &self,
        state_snapshot: &PolicyState,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
        horizon_months: u32,
        face_amount_override: Option<f64>,
    ) -> ActuarialResult<Vec<MonthlyPeriod>> {
        self.project_reprojected_path_to(
            state_snapshot,
            product,
            assumptions,
            outer_premium_per_payment,
            outer_payment_interval,
            horizon_months,
            face_amount_override,
        )
        .map(|(path, _)| path)
    }

    /// Build an **at-event projection path** starting from a specific
    /// in-force policy month under guaranteed assumptions.
    ///
    /// Phase 8 of the reserve-recipe framework introduces this for AG38
    /// §8D's shadow-fund projection (which mirrors the at-issue path's
    /// state schedule rather than the engine's current PolicyState) and
    /// §7's per-segment paths anchored at face-change boundaries.
    ///
    /// The implementation runs the at-issue projection up to
    /// `start_policy_month - 1` to reconstruct the state at that month,
    /// then projects forward to the requested horizon. The returned path
    /// starts at month `start_policy_month` (1-indexed) and runs to
    /// `start_policy_month + horizon - 1` or the maturity age, whichever
    /// is sooner.
    ///
    /// `start_policy_month = 1` is functionally equivalent to
    /// `project_at_issue_path` (the at-issue path is the AtEvent-at-month-1
    /// path). Returns an empty path if `start_policy_month` is past
    /// maturity.
    pub fn project_at_event_path(
        &self,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        initial_premium: f64,
        start_policy_month: u32,
        horizon_months: u32,
        face_amount_override: Option<f64>,
    ) -> ActuarialResult<Vec<MonthlyPeriod>> {
        if start_policy_month == 0 {
            return Err(ActuarialError::FlexibleProduct(
                "AtEvent anchor requires start_policy_month >= 1 (1-indexed)".into(),
            ));
        }
        // Build the at-issue path up to the maximum we'd need (start +
        // horizon), then slice off everything before the start month.
        let total_horizon = start_policy_month
            .saturating_sub(1)
            .saturating_add(horizon_months);
        let mut full_at_issue = self.project_at_issue_path(
            product,
            assumptions,
            initial_premium,
            total_horizon,
            face_amount_override,
        )?;
        if start_policy_month == 1 {
            return Ok(full_at_issue);
        }
        let start_idx = (start_policy_month - 1) as usize;
        if start_idx >= full_at_issue.len() {
            // Past horizon — return empty.
            return Ok(Vec::new());
        }
        Ok(full_at_issue.split_off(start_idx))
    }

    /// Build the named [`ProjectionMap`](crate::projections::ProjectionMap)
    /// that satisfies a recipe's [`ProjectionsSpec`](crate::reserve_recipe::ProjectionsSpec).
    ///
    /// Phase 1 wiring point: this is the orchestration entry that
    /// downstream slots (Phase 2's valuation_premium, Phase 3's
    /// adequacy_ratio, Phase 4's deficiency overlay) will call when the
    /// recipe declares multiple paths. Phase 1 ships only the two anchor
    /// variants (`AtIssue`, `AtValuation`); Phase 6 will add `AtEvent`.
    ///
    /// The engine's existing reserve hot path does *not* call this — only
    /// recipe-aware reserve dispatchers do. Default runs (everything
    /// using `ReserveRecipe::default()`, i.e. `ProjectionsSpec::Reprojected`)
    /// continue to use the PV-accumulating `project_inner_loop` path with
    /// no extra projection cost.
    ///
    /// # Arguments
    ///
    /// - `spec` — the recipe's `projections` slot. Validated for
    ///   uniqueness; an empty `Named` list or duplicate names returns
    ///   an error.
    /// - `state_snapshot` — current `PolicyState` at the valuation date.
    ///   Required for any `AtValuation`-anchored path; ignored for
    ///   `AtIssue`-anchored paths.
    /// - `product` — the UL product to project against.
    /// - `assumptions` — basis-level guaranteed assumptions. Per-path
    ///   overrides via `ProjectionPathSpec.assumption_set` are not yet
    ///   resolved here; Phase 4's deficiency wiring will plumb the
    ///   per-path lookup through. Phase 1 uses the supplied assumptions
    ///   for every path.
    /// - `initial_premium` — used to seed at-issue paths.
    /// - `outer_premium_per_payment`, `outer_payment_interval` — used by
    ///   the reprojected path.
    /// - `horizon_months` — projection horizon. The engine clamps to
    ///   maturity age internally.
    #[expect(clippy::too_many_arguments)]
    pub fn build_projection_map(
        &self,
        spec: &crate::reserve_recipe::ProjectionsSpec,
        state_snapshot: &PolicyState,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        initial_premium: f64,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
        horizon_months: u32,
        face_amount_override: Option<f64>,
        // When `Some(name)`, the named at-issue path is NOT built — its solve
        // has been injected from the cache and nothing else consumes it
        // (audit-perf P3 rework; gated by `cacheable_at_issue_solve`). Avoids
        // rebuilding the to-maturity at-issue projection on every firing.
        skip_at_issue_path: Option<&str>,
        // ul-model-reg-gmf: the solved level MODAL guaranteed maturity
        // premium, required when any path carries `funding = gmp_solve`
        // (the dispatcher pre-solves it — design §4.4).
        gmp: Option<(f64, u32)>,
        // The recipe's premium for a policy with a no-lapse guarantee, paid
        // on its valuation-date paths (`ReserveRecipe::guaranteed_policy_premium`).
        guaranteed_premium: Option<GuaranteedPremium>,
        named_assumptions: Option<&std::collections::HashMap<String, FlexibleAssumptions<'_>>>,
        scenario_registry: Option<&crate::scenario_registry::ScenarioRegistry>,
        recipe_for_binding: Option<&crate::reserve_recipe::ReserveRecipe>,
    ) -> ActuarialResult<crate::projections::ProjectionMap> {
        use crate::projections::{GuaranteedProjection, ProjectionMap, validate_projections_spec};
        use crate::reserve_recipe::{ProjectionAnchor, ProjectionsSpec};

        validate_projections_spec(spec).map_err(ActuarialError::FlexibleProduct)?;

        let mut map = ProjectionMap::new();
        match spec {
            ProjectionsSpec::Reprojected => {
                let (path, _) = self.project_reprojected_path_to_with(
                    state_snapshot,
                    product,
                    assumptions,
                    outer_premium_per_payment,
                    outer_payment_interval,
                    horizon_months,
                    face_amount_override,
                    guaranteed_premium,
                )?;
                map.insert(
                    "reprojected",
                    GuaranteedProjection {
                        anchor: ProjectionAnchor::AtValuation,
                        assumption_set_id: None,
                        path,
                    },
                );
            }
            ProjectionsSpec::Named { paths } => {
                // An at-issue projection feeds a *statutory solve* — the CRVM
                // valuation net premium (Alpha/Beta) and the guaranteed-maturity
                // fund. Those are solved to **maturity**, never to a shorter
                // window: the level net premium that zeroes the reserve at issue
                // is a function of the whole contract, not of where we happen to
                // be valuing. So the at-issue path always runs to maturity,
                // decoupled from `horizon_months` (which is the reserve's
                // `max_months` perf cap on the *reprojected* path only).
                let at_issue_horizon =
                    (product.maturity_age * 12).saturating_sub(product.issue_age * 12);
                for spec_entry in paths {
                    // Skip the at-issue path whose solve is cached (its sole
                    // consumer) — see `skip_at_issue_path`.
                    if Some(spec_entry.name.as_str()) == skip_at_issue_path {
                        continue;
                    }
                    let base_path_assumptions: &FlexibleAssumptions<'_> =
                        if let Some(ref set_name) = spec_entry.assumption_set {
                            let map_ref = named_assumptions.ok_or_else(|| {
                                ActuarialError::FlexibleProduct(format!(
                                    "Projection path '{}' declares assumption_set = '{}', but no \
                                     named_assumptions map was supplied to build_projection_map.",
                                    spec_entry.name, set_name
                                ))
                            })?;
                            map_ref.get(set_name).ok_or_else(|| {
                                let mut keys: Vec<&str> =
                                    map_ref.keys().map(String::as_str).collect();
                                keys.sort_unstable();
                                ActuarialError::FlexibleProduct(format!(
                                    "Projection path '{}' declares assumption_set = '{}', which \
                                     was not found in named_assumptions (available: [{}]).",
                                    spec_entry.name,
                                    set_name,
                                    keys.join(", ")
                                ))
                            })?
                        } else {
                            assumptions
                        };

                    let (pm0, path_horizon) = match spec_entry.anchor {
                        ProjectionAnchor::AtIssue => (1, at_issue_horizon),
                        ProjectionAnchor::AtValuation => {
                            (state_snapshot.policy_month.max(1), horizon_months)
                        }
                        ProjectionAnchor::AtEvent { policy_month } => (
                            1,
                            policy_month
                                .saturating_sub(1)
                                .saturating_add(horizon_months),
                        ),
                    };

                    let bound_assumptions_owned;
                    let effective_assumptions: &FlexibleAssumptions<'_> = if let Some(ref scen_id) =
                        spec_entry.scenario_id
                    {
                        let reg = scenario_registry.ok_or_else(|| {
                            ActuarialError::FlexibleProduct(format!(
                                "Projection path '{}' declares scenario_id = '{}', but no \
                                     scenario_registry was supplied to build_projection_map.",
                                spec_entry.name, scen_id
                            ))
                        })?;
                        let scen = reg.get(scen_id).ok_or_else(|| {
                            ActuarialError::FlexibleProduct(format!(
                                "Projection path '{}' declares scenario_id = '{}', which is \
                                     not in scenario_registry.",
                                spec_entry.name, scen_id
                            ))
                        })?;
                        bound_assumptions_owned = crate::dispatch::bind_scenario_to_assumptions(
                            base_path_assumptions,
                            scen,
                            recipe_for_binding,
                            product,
                            pm0,
                            path_horizon,
                        )?;
                        &bound_assumptions_owned
                    } else if let Some(r) = recipe_for_binding
                        && r.projection_basis == crate::product_config::InnerLoopBasis::Current
                        && r.nge_crediting.is_some()
                        && base_path_assumptions.credited_rate_series.is_none()
                    {
                        bound_assumptions_owned = crate::dispatch::bind_unbound_nge_to_assumptions(
                            base_path_assumptions,
                            r,
                            product,
                        )?;
                        &bound_assumptions_owned
                    } else {
                        base_path_assumptions
                    };

                    let path = match spec_entry.anchor {
                        ProjectionAnchor::AtIssue => {
                            use crate::reserve_recipe::PathFundingSpec;
                            let funding = match spec_entry.funding {
                                Some(PathFundingSpec::HybridSeed) => {
                                    AtIssueFunding::HybridLegacy { initial_premium }
                                }
                                Some(PathFundingSpec::GmpSolve) => {
                                    let (modal_premium, premium_mode) = gmp.ok_or_else(|| {
                                        ActuarialError::FlexibleProduct(format!(
                                            "path '{}' carries funding = gmp_solve but no \
                                             solved GMP was supplied to build_projection_map",
                                            spec_entry.name
                                        ))
                                    })?;
                                    AtIssueFunding::LevelModal {
                                        modal_premium,
                                        premium_mode,
                                    }
                                }
                                None => {
                                    return Err(ActuarialError::FlexibleProduct(format!(
                                        "at_issue path '{}' is missing explicit `funding` \
                                         (`gmp_solve` or `hybrid_seed`)",
                                        spec_entry.name
                                    )));
                                }
                            };
                            self.project_at_issue_path_with_funding(
                                product,
                                effective_assumptions,
                                funding,
                                at_issue_horizon,
                                face_amount_override,
                            )?
                        }
                        ProjectionAnchor::AtValuation => {
                            self.project_reprojected_path_to_with(
                                state_snapshot,
                                product,
                                effective_assumptions,
                                outer_premium_per_payment,
                                outer_payment_interval,
                                horizon_months,
                                face_amount_override,
                                guaranteed_premium,
                            )?
                            .0
                        }
                        ProjectionAnchor::AtEvent { policy_month } => self.project_at_event_path(
                            product,
                            effective_assumptions,
                            initial_premium,
                            policy_month,
                            horizon_months,
                            face_amount_override,
                        )?,
                    };
                    map.insert(
                        spec_entry.name.clone(),
                        GuaranteedProjection {
                            anchor: spec_entry.anchor,
                            assumption_set_id: spec_entry.assumption_set.clone(),
                            path,
                        },
                    );
                }
            }
        }
        Ok(map)
    }

    /// **Phase 9.6** — Recipe-aware inner loop with the policy's own face.
    /// Threads the face-amount
    /// override through the same identity-bypass logic as
    /// `project_inner_loop_recipe_aware`: legacy and Phase 0 identity
    /// recipes take the existing fast path; non-identity recipes route
    /// through `compute_reserve_breakdown` with the engine's current
    /// state and the valuation's attached `prescribed_assumptions` /
    /// `alt_min_assumptions` / `scenario_registry` (Phase 9.6).
    ///
    /// Used by `project_ul_with_overrides` (the batch / ALM projection
    /// path that overrides product face from per-policy data) and by
    /// the insurance-core ALM orchestrator's per-block reserve fan-out.
    /// Build the firing-invariant at-issue solve (commutation + Alpha/Beta)
    /// for a policy — **exactly** the work `compute_reserve_breakdown` does
    /// inline in Phase 2 (same at-issue path build, same derivation), exposed
    /// so the orchestrator can memoize it once per `(product, basis, face,
    /// premium)` and inject it across that policy's reserve firings (audit-perf
    /// P3 rework). Returns `None` when the recipe is not a cacheable at-issue
    /// solve (`cacheable_at_issue_solve`) or the build fails — in both cases
    /// the caller passes `None` and the dispatcher derives it fresh, so
    /// behavior is unchanged.
    ///
    /// Byte-identity: the at-issue path here is built with the same
    /// `(assumptions, gross_annual_premium, to-maturity horizon, face
    /// override)` as `build_projection_map`'s `AtIssue` arm, and the solve via
    /// the same [`crate::dispatch::derive_at_issue_solve`].
    pub fn build_at_issue_solve(
        &self,
        product: &UniversalLifeProduct,
        valuation: &InnerLoopValuation,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
        face_amount: f64,
        issue_year: Option<u32>,
    ) -> Option<crate::dispatch::AtIssueSolve> {
        use crate::reserve_recipe::DeficiencySpec;

        let recipe = valuation.recipe.as_ref()?;
        let primary = self.at_issue_solve_under(
            product,
            recipe,
            &valuation.assumptions,
            outer_premium_per_payment,
            outer_payment_interval,
            face_amount,
            issue_year,
        );
        let has_npr = recipe.has_npr_floor();
        if primary.is_none() && (!has_npr || valuation.prescribed_assumptions.is_none()) {
            return None;
        }
        let mut solve = primary.unwrap_or_default();
        // The alt-min deficiency overlay's own at-issue solve is just as
        // firing-invariant, under the alt-min basis — the same build, the
        // other assumptions.
        let alt_min_deficiency = matches!(
            recipe.deficiency,
            DeficiencySpec::AltMinBasis { .. } | DeficiencySpec::SegmentedAltMin { .. }
        );
        if alt_min_deficiency
            && recipe.cacheable_at_issue_solve().is_some()
            && let Some(alt_min_assumptions) = valuation.alt_min_assumptions.as_ref()
        {
            solve.alt_min = self
                .at_issue_solve_under(
                    product,
                    recipe,
                    alt_min_assumptions,
                    outer_premium_per_payment,
                    outer_payment_interval,
                    face_amount,
                    issue_year,
                )
                .map(Box::new);
        }
        if has_npr && let Some(prescribed) = valuation.prescribed_assumptions.as_ref() {
            let gross_annual_premium =
                outer_premium_per_payment * (12 / outer_payment_interval.max(1)) as f64;
            let npr_horizon = (product.maturity_age * 12).saturating_sub(product.issue_age * 12);
            if let Ok(path) = self.project_at_issue_path(
                product,
                prescribed,
                gross_annual_premium,
                npr_horizon,
                Some(face_amount),
            ) && let Ok(npr_solve) =
                crate::npr::NprSolve::derive(&path, prescribed, product.issue_age, issue_year)
            {
                solve.npr = Some(npr_solve);
            }
        }
        if solve.alpha_beta.is_none()
            && solve.commutation.is_none()
            && solve.segment_solves.is_none()
            && solve.gmp.is_none()
            && solve.gmf_track.is_none()
            && solve.npr.is_none()
            && solve.alt_min.is_none()
        {
            return None;
        }
        Some(solve)
    }

    /// [`Self::build_at_issue_solve`] under one basis's assumptions.
    #[expect(clippy::too_many_arguments)]
    fn at_issue_solve_under(
        &self,
        product: &UniversalLifeProduct,
        recipe: &crate::reserve_recipe::ReserveRecipe,
        assumptions: &FlexibleAssumptions,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
        face_amount: f64,
        issue_year: Option<u32>,
    ) -> Option<crate::dispatch::AtIssueSolve> {
        use crate::reserve_recipe::{PathFundingSpec, ProjectionsSpec};

        // A `gmp` recipe without a cacheable at-issue solve (the VM-20 legs)
        // still caches the policy's GMP: it is solved once at issue under the
        // basis's own assumptions and is firing- and scenario-invariant.
        let Some(solve_against) = recipe.cacheable_at_issue_solve() else {
            if recipe.guaranteed_policy_premium
                != Some(crate::reserve_recipe::GuaranteedPolicyPremium::Gmp)
            {
                return None;
            }
            let gmp = crate::solve_to_maturity::solve_guaranteed_maturity_premium(
                self,
                product,
                assumptions,
                Some(face_amount),
                (12 / outer_payment_interval.max(1)).max(1),
            )
            .ok()?;
            return Some(crate::dispatch::AtIssueSolve {
                alpha_beta: None,
                commutation: None,
                segment_solves: None,
                gmp: Some(gmp),
                gmf_track: None,
                npr: None,
                alt_min: None,
            });
        };
        // Matches `build_projection_map`'s `at_issue_horizon` — the at-issue
        // statutory solve runs to maturity (#141), independent of the firing.
        let at_issue_horizon = (product.maturity_age * 12).saturating_sub(product.issue_age * 12);

        // ul-model-reg-gmf (T-320): a GMP-funded solve path caches the GMP
        // and the per-contract GMF track alongside the Alpha/Beta solve, so
        // cache-hit firings need no denominator projection and no re-solve.
        let gmp_funded = match &recipe.projections {
            ProjectionsSpec::Named { paths } => paths
                .iter()
                .any(|p| p.name == solve_against && p.funding == Some(PathFundingSpec::GmpSolve)),
            ProjectionsSpec::Reprojected => false,
        };
        if gmp_funded {
            let gmp = crate::solve_to_maturity::solve_guaranteed_maturity_premium(
                self,
                product,
                assumptions,
                Some(face_amount),
                12 / outer_payment_interval.max(1),
            )
            .ok()?;
            let path = self
                .project_at_issue_path_with_funding(
                    product,
                    assumptions,
                    AtIssueFunding::LevelModal {
                        modal_premium: gmp.gmp_modal,
                        premium_mode: gmp.premium_mode,
                    },
                    at_issue_horizon,
                    Some(face_amount),
                )
                .ok()?;
            let mut solve = crate::dispatch::derive_at_issue_solve(
                &path,
                assumptions,
                product.issue_age,
                issue_year,
                &recipe.valuation_premium,
                &recipe.expense_allowance,
            )
            .ok()?;
            // Per-contract EOM AV per month (same division the dispatcher's
            // cold GMF(v) lookup performs — bit-identical on healthy tracks;
            // a non-positive inforce encodes as 0.0 and trips the same
            // GMF ≤ 0 hard error downstream).
            let track: Vec<f64> = path
                .iter()
                .map(|p| {
                    if p.eom_inforce > 0.0 {
                        p.eom_account_value / p.eom_inforce
                    } else {
                        0.0
                    }
                })
                .collect();
            solve.gmp = Some(gmp);
            solve.gmf_track = Some(std::sync::Arc::new(track));
            return Some(solve);
        }

        let gross_annual_premium =
            outer_premium_per_payment * (12 / outer_payment_interval.max(1)) as f64;
        let path = self
            .project_at_issue_path(
                product,
                assumptions,
                gross_annual_premium,
                at_issue_horizon,
                Some(face_amount),
            )
            .ok()?;
        crate::dispatch::derive_at_issue_solve(
            &path,
            assumptions,
            product.issue_age,
            issue_year,
            &recipe.valuation_premium,
            &recipe.expense_allowance,
        )
        .ok()
    }

    #[expect(clippy::too_many_arguments)]
    pub fn project_inner_loop_with_face_amount_recipe_aware(
        &self,
        state_snapshot: &PolicyState,
        product: &UniversalLifeProduct,
        valuation: &InnerLoopValuation,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
        face_amount: f64,
        precomputed_solve: Option<&crate::dispatch::AtIssueSolve>,
    ) -> ActuarialResult<InnerLoopResult> {
        self.project_inner_loop_with_face_amount_recipe_aware_with_fund(
            state_snapshot,
            product,
            valuation,
            outer_premium_per_payment,
            outer_payment_interval,
            face_amount,
            precomputed_solve,
            None,
            true,
        )
    }

    /// `project_inner_loop_with_face_amount_recipe_aware` with the policy's
    /// fund for the carry window supplied by the caller on the current basis
    /// (`DispatcherInputs::carry_fund`; spec/reserve-carry-path).
    #[expect(clippy::too_many_arguments)]
    pub fn project_inner_loop_with_face_amount_recipe_aware_with_fund(
        &self,
        state_snapshot: &PolicyState,
        product: &UniversalLifeProduct,
        valuation: &InnerLoopValuation,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
        face_amount: f64,
        // Cached firing-invariant at-issue solve for this policy, or `None` to
        // derive it fresh (audit-perf P3 rework). Built once per unique
        // `(product, basis, face, premium)` by the orchestrator.
        precomputed_solve: Option<&crate::dispatch::AtIssueSolve>,
        carry_fund: Option<&CarryFund<'_>>,
        want_carry_path: bool,
    ) -> ActuarialResult<InnerLoopResult> {
        self.project_inner_loop_with_face_amount_recipe_aware_with_sert(
            state_snapshot,
            product,
            valuation,
            outer_premium_per_payment,
            outer_payment_interval,
            face_amount,
            precomputed_solve,
            carry_fund,
            want_carry_path,
            None,
            None,
            None,
        )
    }

    /// `project_inner_loop_with_face_amount_recipe_aware_with_fund` extended
    /// with optional cached group-level VM-20 SERT decision, valuation date,
    /// and named assumption sets (`DispatcherInputs::group_exclusion`,
    /// `valuation_date`, `named_assumptions`).
    #[expect(clippy::too_many_arguments)]
    pub fn project_inner_loop_with_face_amount_recipe_aware_with_sert(
        &self,
        state_snapshot: &PolicyState,
        product: &UniversalLifeProduct,
        valuation: &InnerLoopValuation,
        outer_premium_per_payment: f64,
        outer_payment_interval: u32,
        face_amount: f64,
        precomputed_solve: Option<&crate::dispatch::AtIssueSolve>,
        carry_fund: Option<&CarryFund<'_>>,
        want_carry_path: bool,
        group_exclusion: Option<&crate::dispatch::GroupExclusionDecision>,
        valuation_date: Option<&str>,
        named_assumptions: Option<&std::collections::HashMap<String, FlexibleAssumptions<'_>>>,
    ) -> ActuarialResult<InnerLoopResult> {
        // Route every recipe (including identity recipes) through the single
        // dispatcher; only recipe-less valuations fall back to `inner_loop_run`.
        let Some(recipe) = &valuation.recipe else {
            return self
                .inner_loop_run(
                    state_snapshot,
                    product,
                    valuation,
                    outer_premium_per_payment,
                    outer_payment_interval,
                    Some(face_amount),
                    None,
                    valuation.assumptions.audit,
                    carry_fund,
                    want_carry_path && valuation.assumptions.emit_carry_path,
                )
                .map(|(result, _)| result);
        };

        // Non-identity dispatch — same shape as
        // `project_inner_loop_recipe_aware` but with face_amount
        // threaded onto a per-call product clone so the dispatcher's
        // floor / NAAR / DB calculations see the per-policy face.
        let state = state_snapshot.for_inner_loop();
        let assumptions = &valuation.assumptions;
        let max_months = assumptions
            .max_months
            .unwrap_or(self.config.max_projection_months);
        let limiting_age_months: u32 = product.maturity_age * 12;
        let remaining = limiting_age_months.saturating_sub(state.attained_age_months);
        let horizon_months = max_months.min(remaining);
        let gross_annual_premium =
            outer_premium_per_payment * (12 / outer_payment_interval.max(1)) as f64;

        // Thread the per-policy face via `face_amount_override` rather than
        // cloning the whole product (the clone was 32 allocs / ~1.1µs per
        // firing — the bulk of the recipe path's allocation churn). The
        // dispatcher and its path-storing projections read the override
        // everywhere they previously read the cloned product's face, so the
        // reserve is byte-identical to the clone path.
        let inputs = crate::dispatch::DispatcherInputs {
            emit_carry_path: want_carry_path && assumptions.emit_carry_path,
            // Settled at the top of the dispatch for a `gmp` recipe.
            policy_gmp: None,
            carry_fund,
            recipe,
            engine: self,
            product,
            face_amount_override: Some(face_amount),
            assumptions,
            alt_min_assumptions: valuation.alt_min_assumptions.as_ref(),
            prescribed_assumptions: valuation.prescribed_assumptions.as_ref(),
            scenario_registry: valuation.scenario_registry,
            state: &state,
            gross_annual_premium,
            // The policy's actual mode, recovered from the outer schedule
            // (interval = 12/mode for the valid modes 1, 2, 4, 12).
            actual_premium_mode: (12 / outer_payment_interval.max(1)).max(1),
            horizon_months,
            precomputed_solve,
            named_assumptions,
            bound_scenario: None,
            group_exclusion,
            valuation_date,
        };
        let breakdown = crate::dispatch::compute_reserve_breakdown(&inputs)?;
        if self.should_trace(&assumptions.policy_id) {
            crate::reserve_trace::emit_breakdown(
                self,
                &breakdown,
                &assumptions.policy_id,
                state.policy_month,
                &valuation.basis_name,
            );
        }
        let reserve = breakdown.reported_reserve.unwrap_or(breakdown.nsl);
        let reserve = if valuation.floor_at_zero {
            reserve.max(0.0)
        } else {
            reserve
        };
        // reserve-carry-path PR-2b: the carried months get the same floor.
        let carry_path = breakdown.carry_path.clone().map(|mut p| {
            if valuation.floor_at_zero {
                for x in p.r.iter_mut() {
                    *x = x.max(0.0);
                }
            }
            p
        });

        let acc = InnerLoopAccumulator {
            final_account_value: state.account_value,
            final_surrender_value: state.surrender_value,
            ..Default::default()
        };

        Ok(InnerLoopResult {
            basis_name: valuation.basis_name.clone(),
            reserve,
            accumulator: acc,
            audit_periods: Vec::new(),
            // R6: surface the cash-flow-method liability duration (None unless
            // the basis requested accumulation) before the breakdown moves.
            liability_duration: breakdown.liability_duration,
            // recipe-path-gpvad REQ-105: the walk's net cash flow, read from
            // one place whether the recipe dispatched or not.
            net_cash_flows: breakdown.net_cash_flows.clone(),
            // Carry the breakdown for comparison-value persistence.
            breakdown: Some(breakdown),
            carry_path,
        })
    }

    /// Project a Universal Life product with inner loop reserves.
    ///
    /// Runs the same outer loop as `project_ul()`, but at points determined by
    /// `inner_config.frequency`, snapshots the state and runs each inner loop
    /// valuation. Reserve results are attached to the period's `reserves` map.
    ///
    /// Callers who don't need reserves should use `project_ul()` — it remains
    /// unchanged and produces identical output.
    pub fn project_ul_with_reserves(
        &self,
        product: &UniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        initial_premium: f64,
        inner_config: &InnerLoopConfig,
    ) -> ActuarialResult<FlexibleProjection> {
        self.project_ul_outer(
            product,
            None,
            assumptions,
            initial_premium,
            Some(inner_config),
            None,
        )
    }

    /// Project a UL policy using a shared product template with per-policy overrides.
    ///
    /// Avoids cloning the `UniversalLifeProduct` by accepting face amount and
    /// premium as separate parameters. The product template provides all
    /// structural data (charges, cycle steps, corridor factors, etc.).
    pub fn project_ul_with_overrides(
        &self,
        product: &UniversalLifeProduct,
        overrides: &PolicyOverrides,
        assumptions: &FlexibleAssumptions,
        initial_premium: f64,
    ) -> ActuarialResult<FlexibleProjection> {
        self.project_ul_outer(
            product,
            Some(overrides),
            assumptions,
            initial_premium,
            None,
            None,
        )
    }

    /// Project a UL policy with reserves using a shared product template with per-policy overrides.
    ///
    /// Combines `project_ul_with_overrides` with inner loop reserve calculations.
    pub fn project_ul_with_reserves_and_overrides(
        &self,
        product: &UniversalLifeProduct,
        overrides: &PolicyOverrides,
        assumptions: &FlexibleAssumptions,
        initial_premium: f64,
        inner_config: &InnerLoopConfig,
    ) -> ActuarialResult<FlexibleProjection> {
        self.project_ul_outer(
            product,
            Some(overrides),
            assumptions,
            initial_premium,
            Some(inner_config),
            None,
        )
    }

    /// Internal variant of [`Self::project_ul_with_reserves_and_overrides`]
    /// accepting externally cached firing-invariant `AtIssueSolve`s (e.g.
    /// shared across policies in the same affinity group in `run_batch`).
    pub(crate) fn project_ul_with_reserves_and_overrides_with_solves(
        &self,
        product: &UniversalLifeProduct,
        overrides: &PolicyOverrides,
        assumptions: &FlexibleAssumptions,
        initial_premium: f64,
        inner_config: &InnerLoopConfig,
        shared_solves: Option<&[Option<std::sync::Arc<crate::dispatch::AtIssueSolve>>]>,
    ) -> ActuarialResult<FlexibleProjection> {
        self.project_ul_outer(
            product,
            Some(overrides),
            assumptions,
            initial_premium,
            Some(inner_config),
            shared_solves,
        )
    }

    /// Project a Variable Universal Life product.
    ///
    /// When `vul_returns` is set on the assumptions, `build_cycle_context`
    /// computes the per-month credited rate from the weighted asset class
    /// returns less M&E and fund expenses. Otherwise, falls back to the
    /// single `credited_rate_monthly` adjusted by the total expense ratio.
    pub fn project_vul(
        &self,
        product: &VariableUniversalLifeProduct,
        assumptions: &FlexibleAssumptions,
        initial_premium: f64,
    ) -> ActuarialResult<FlexibleProjection> {
        // Validate allocations
        product.validate_allocations()?;

        let monthly_expense_ratio = product.total_expense_ratio() / 12.0;

        // For the single-rate path (no vul_returns), pre-adjust the credited rate.
        // For the asset-class path, build_cycle_context handles the per-month
        // return and expense deduction.
        let adjusted_credited_rate = if assumptions.vul_returns.is_some() {
            // Placeholder — build_cycle_context will use vul_returns directly
            assumptions.credited_rate_monthly
        } else {
            assumptions.credited_rate_monthly - monthly_expense_ratio
        };

        // Clone caller assumptions so all fields (including company expenses,
        // riders, and future additions) are preserved, overriding only the
        // VUL-adjusted credited rate and monthly expense ratio.
        let mut vul_assumptions = assumptions.clone();
        vul_assumptions.credited_rate_monthly = adjusted_credited_rate;
        vul_assumptions.vul_expense_ratio_monthly = monthly_expense_ratio;

        // Use base UL projection logic
        self.project_ul(&product.base, &vul_assumptions, initial_premium)
    }

    /// Run a solve-only projection for the `SolveToMaturity` bisection.
    ///
    /// Executes **identical cycle math** to [`project_ul_with_overrides`] but
    /// skips all per-month output bookkeeping: no `Vec<MonthlyPeriod>` is
    /// accumulated, no `finalize` pass runs, and no trace records are emitted.
    /// The result contains only the final-month `surrender_value` and
    /// `death_benefit` that the bisection objective needs.
    ///
    /// ## Why this exists
    ///
    /// The bisection solver calls this function ~25 times per
    /// `SolveToMaturity` policy. Each call projects the full lifetime
    /// (typically 300–600 months). Skipping per-month output allocation
    /// reduces per-iteration cost substantially vs. the full
    /// `project_ul_with_overrides` path, which allocates a `Vec<MonthlyPeriod>`
    /// of ~600 elements and runs a PV-discount pass over all of them on
    /// every throwaway trial.
    ///
    /// ## Correctness guarantee
    ///
    /// It runs on the same march as the production projection, so the state
    /// evolution is identical. Each month's period is dropped where it was
    /// built (`SolveCollector` keeps only the last month's two values) rather
    /// than accumulated into a `Vec`.
    ///
    /// The regression test in `tests/solve_only_projection_equivalence.rs`
    /// asserts `|solve_sv - full_sv| < 1e-9` for plain UL, NLG-enabled UL,
    /// and banded-COI UL.
    ///
    /// ## What is NOT skipped
    ///
    /// - `build_cycle_context_impl` (rate lookups, COI table lookups)
    /// - All `execute_step` calls (the cycle steps themselves)
    /// - NLG evaluation, CG bucket logic, banded/tiered COI selection
    /// - Loan accrual, withdrawal logic, §7702 evaluation
    /// - `RecordEndOfPeriod` step (advances `state.policy_month`)
    /// - Maturity age check and lapse detection
    ///
    /// ## What IS skipped
    ///
    /// - `Vec<MonthlyPeriod>` allocation (no `with_capacity` call)
    /// - `projection.add_period(period)` (no per-period push)
    /// - `projection.finalize(...)` (no PV discount scan)
    /// - `FlexibleProjection` struct (no heap allocation for the outer wrapper)
    /// - `SolveToMaturity` recursive dispatch (leaf method; does not trigger
    ///   another solve)
    /// - Trace/diagnostic emission (caller uses `engine.without_trace()`)
    ///
    /// ## Arguments
    ///
    /// - `product` — the product to project. Read-only.
    /// - `overrides` — per-policy face amount and annual premium (the trial
    ///   premium set by the bisection).
    /// - `assumptions` — projection assumptions. The caller sets
    ///   `premium_strategy = Level` and `lapse_prevention = None` before
    ///   passing here (enforced in `solve_to_maturity.rs` via `trial_assumptions`).
    ///
    /// [`project_ul_with_overrides`]: Self::project_ul_with_overrides
    pub fn project_ul_for_solve(
        &self,
        product: &UniversalLifeProduct,
        overrides: &PolicyOverrides,
        assumptions: &FlexibleAssumptions,
    ) -> ActuarialResult<SolveMaturityState> {
        validate_age(product.issue_age)?;
        validate_positive(overrides.face_amount, "face_amount")?;
        validate_non_negative(overrides.annual_premium, "annual_premium")?;

        if product.premium_mode == 0 || 12 % product.premium_mode != 0 {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Invalid premium_mode {}. Must be 1, 2, 4, or 12.",
                product.premium_mode
            )));
        }

        // ── Projection horizon ────────────────────────────────────────────────
        // Use product.maturity_age so the solve-only horizon matches the full
        // projection path exactly (project_ul_with_overrides uses maturity_age
        // when set, 121 as the fallback).
        let max_months = assumptions
            .max_months
            .unwrap_or(self.config.max_projection_months);
        let limiting_age_months: u32 = product.maturity_age * 12;
        let max_duration = limiting_age_months.saturating_sub(product.issue_age * 12);
        let projection_months = max_months.min(max_duration);

        // ── State initialisation ──────────────────────────────────────────────
        // initial_premium = 0.0: the trial premium is supplied through
        // overrides.annual_premium and applied monthly; there is no lump-sum
        // deposit at issue in the solve path.
        let mut state = Self::init_ul_outer_state(
            product,
            overrides.face_amount,
            0.0,
            overrides.minimum_monthly_premium,
            assumptions,
        )?;

        // ── Premium schedule ──────────────────────────────────────────────────
        let premium_mode = overrides.premium_mode.unwrap_or(product.premium_mode);
        if premium_mode == 0 || 12 % premium_mode != 0 {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Invalid premium_mode override {}. Must be 1, 2, 4, or 12.",
                premium_mode
            )));
        }
        let premium_per_payment = overrides.annual_premium / premium_mode as f64;
        let payment_interval = 12 / premium_mode;

        // ── The march ─────────────────────────────────────────────────────────
        // Only the final month's surrender value and death benefit are kept;
        // no premium suspension (the solve targets the full-pay premium,
        // DEC-5) and no expense booking.
        let mut collect = SolveCollector::default();
        let ended = self
            .march(
                &mut state,
                product,
                assumptions,
                &March {
                    horizon_months: projection_months,
                    premium: PremiumPlan::Modal {
                        per_payment: premium_per_payment,
                        interval: payment_interval,
                    },
                    termination: Termination::Reported { overloan: true },
                    face_amount_override: Some(overrides.face_amount),
                    expense: ExpenseBooking::None,
                    suspends_premium: false,
                    prevents_lapse: true,
                },
                &mut collect,
            )?
            .into_result()?;

        Ok(SolveMaturityState {
            reached_maturity: matches!(ended, Ended::Matured),
            surrender_value: collect.surrender_value,
            death_benefit: collect.death_benefit,
        })
    }
}

impl Default for FlexibleProductEngine {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Tests
// ============================================================================
