//! Flexible Product Engine (Cycle Driver)
//!
//! This module provides the `FlexibleProductEngine` for projecting path-dependent
//! products like Universal Life and Variable Universal Life.
//!
//! The engine is split into focused sub-modules:
//!
//! - [`types`] — Core enums (CycleStep, DeathBenefitOption, CoiRateConvention, PremiumStrategy, etc.)
//! - [`charges`] — Charge types, surrender schedules, expense calculations
//! - [`nlg`] — No-Lapse Guarantee (premium funding, shadow accounts, CG buckets)
//! - [`loans`] — Policy loan and withdrawal types
//! - [`state`] — PolicyState (account value, inforce, all sub-states)
//! - [`product`] — UniversalLifeProduct, VariableUniversalLifeProduct
//! - [`assumptions`] — Composable assumption recipes and resolvers
//! - [`engine_assumptions`] — FlexibleAssumptions, MortalityTiming
//! - [`context`] — CycleContext (per-month working data)
//! - [`output`] — MonthlyPeriod, FlexibleProjection
//! - [`inner_loop`] — Inner loop reserve computation types
//! - [`engine`] — FlexibleProductEngine, execute_step, all projection methods
//! - [`projection_assumptions`] — Per-run policyholder behavior assumptions from TOML

// `assert_matches!` is the one `#[macro_export]` macro in actuarial-math. While
// this code lived in that crate the macro was in textual scope everywhere below
// its definition; `#[macro_use]` restores exactly that scope here, so the 42
// call sites across 14 test modules move unchanged. actuarial-math exports no
// other macro, so nothing else is pulled into scope.
//
// `cfg(test)` because every call site is in a test module; without it the
// non-test build warns that the import is unused, and the clippy gate runs
// `-D warnings`.
#[cfg(test)]
#[macro_use]
extern crate actuarial_math;

// ── Pre-existing sub-modules ────────────────────────────────────────────────
pub mod adequacy;
pub mod aggregation;
pub mod assumption_bundle;
pub mod assumption_disposition;
pub mod aux_resolver;
pub mod batch;
pub mod breakdown;
pub mod category_map;
pub mod commission_category;
pub mod commutation;
pub mod deficiency;
pub mod derived;
pub mod discount_spec;
pub mod dispatch;
pub mod dr_phase_in;
pub mod duration_stats;
pub mod earned_rate_spec;
pub mod exclusion;
pub mod expense_category;
pub mod expenses;
pub mod floors;
pub mod fund_bucket;
pub mod inforce;
pub mod manifest_inputs;
pub mod naer;
pub mod npr;
pub mod offsets;
pub mod prescribed_vm20_registry;
pub mod product_config;
pub mod projections;
pub mod reserve_grading;
pub mod reserve_recipe;
pub mod reserve_trace;
pub mod scenario_registry;
pub mod segmentation;
pub mod valuation_assumptions;
pub mod valuation_method;
pub mod valuation_premium;
pub mod workbook_ul;

// ── Focused sub-modules ─────────────────────────────────────────────────────
/// Composable assumption recipes, moved wholesale from `actuarial-math`.
///
/// Nothing outside it in `actuarial-math` ever named it, and it names UL types
/// throughout — it was a leaf attached to the wrong crate
/// (`spec/separate-flexible-crate` design.md hard case 1).
pub mod assumptions;
pub mod charges;
pub mod context;
pub mod cycle;
pub mod engine;
pub mod engine_assumptions;
pub mod engine_trace;
pub mod inner_loop;
pub mod lapse_prevention;
pub mod loans;
mod march;
pub mod nlg;
pub mod output;
pub mod premium_suspension;
pub mod product;
pub mod projection_assumptions;
pub mod solve_to_maturity;
pub mod state;
mod steps;
pub mod tax7702;
pub mod types;

// ── Re-exports: preserve the flat `flexible::*` public API ──────────────────

// Types
pub use types::{
    AssetClass, CoiRateConvention, CycleStep, DeathBenefitOption, PremiumStrategy, ProjectionBasis,
};

/// The UL workbook adapter, moved here from `product` in Task 6.
pub use workbook_ul::UniversalLifeDefinition;

// Scenario-derived assumptions (derived-assumptions spec)
pub use derived::{
    BlendError, BlendMeasure, BlendPreview, BlendTerm, BlendWarning, GoesBlend, MonthStats,
};

// Charges
pub use charges::{
    Charge, ChargeBasis, ChargeFrequency, ExpenseCharges, SurrenderChargeSchedule,
    calculate_total_charges,
};

// NLG
pub use nlg::{
    BasicNlgState, BasicNoLapseGuaranteeSpec, CgBucketSpec, CgBucketState, MAX_BASIC_NLG_MONTHS,
    NlgType, NoLapseGuaranteeSpec, ShadowAccountSpec, ShadowAccountState,
};

// Loans & Withdrawals
pub use loans::{LoanState, PolicyLoanSpec, WithdrawalSpec, WithdrawalState};

// State
pub use state::PolicyState;

// Product
pub use product::{
    SubAccountAllocation, UniversalLifeProduct, VariableUniversalLifeProduct, Vm20ReservingCategory,
};

// Assumptions
pub use engine_assumptions::{FlexibleAssumptions, VulReturnAssumption};

// Context
pub use context::CycleContext;

// Output
pub use output::{FlexibleProjection, MonthlyPeriod, SolveMaturityState};

// Valuation Method Library
pub use breakdown::SertAuditMetadata;
pub use dispatch::{GroupExclusionDecision, GroupSertPolicy, evaluate_group_sert};
pub use reserve_recipe::{MissingSertPolicy, NgeCreditingConfig, SrDiscountRule};
pub use valuation_method::{ValuationMethodEntry, ValuationMethodLibrary};

// Inner Loop
pub use inner_loop::{
    InnerLoopAccumulator, InnerLoopConfig, InnerLoopFrequency, InnerLoopResult, InnerLoopValuation,
    StochasticInnerConfig, adjust_reserve_to_valuation_date,
};

pub use category_map::{CategoryMap, CategoryMapIter, CategorySchema};
// Engine
pub use engine::{FlexibleProductEngine, GuaranteedPremium, PolicyOverrides};
pub use inner_loop::FlexibleProductConfig;

// Projection Assumptions (per-run policyholder behavior from TOML)
pub use projection_assumptions::{ProjectionAssumptionsFile, load_projection_assumptions};

// SolveToMaturity bisection solver
pub use solve_to_maturity::{
    SolvePolicy, SolveToMaturityResult, solve_to_maturity_premium,
    solve_to_maturity_premium_with_bracket,
};

#[cfg(test)]
pub(crate) mod test_fixtures;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod ul_loan_tests;

/// Register the product kinds whose mechanics live in the flexible engine.
///
/// The counterpart to `product::register_kinds`, which covers the fixed-engine
/// products. A composition root that needs both calls both — and once this
/// module becomes its own crate, that is the only way it can work, because
/// `actuarial-math` will not be able to name `UniversalLifeDefinition`
/// (`spec/separate-flexible-crate` design.md hard case 5).
pub fn register_kinds(kinds: &mut actuarial_math::product::ProductKinds) {
    workbook_ul::register_kind(kinds);
}
