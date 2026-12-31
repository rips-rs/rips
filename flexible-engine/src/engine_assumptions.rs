//! Projection assumptions for flexible products.

use actuarial_math::common::rate_table::RateTable;
use actuarial_math::decrement::lapse::LapseTable;
use actuarial_math::interest::{DiscountSource, SpotCurve};
use actuarial_math::mortality::{MortalityAssumptionSet, UnderwritingAdjustments};

use super::assumptions::resolved::ResolvedExpenses;
use super::discount_spec::DiscountDeriveParams;
use super::earned_rate_spec::EarnedRateSpec;
use super::fund_bucket;
use super::lapse_prevention::LapsePreventionConfig;
use super::premium_suspension::PremiumSuspensionConfig;
use super::types::{AssetClass, PremiumStrategy, ProjectionBasis};
use std::collections::HashMap;
use std::sync::Arc;

/// Assumptions context for flexible product projections
#[derive(Debug, Clone)]
pub struct FlexibleAssumptions<'a> {
    /// Mortality assumption set
    pub mortality: &'a MortalityAssumptionSet,
    /// Optional underwriting adjustments
    pub underwriting: Option<&'a UnderwritingAdjustments>,
    /// Lapse table (optional)
    pub lapse: Option<&'a LapseTable>,
    /// Projected company expenses for this (product, basis).
    ///
    /// `None` leaves the projection exactly as it was before expenses were
    /// carried at all — the engine computes nothing and reports zero. Set from
    /// the resolved expense component by
    /// [`crate::assumptions::bridge::to_flexible_assumptions`], which dropped
    /// it silently until 2026-09-12 and is the reason `ResolvedExpenses` had
    /// no reader.
    pub expenses: Option<&'a ResolvedExpenses>,
    /// Commission categories for this (product, basis). Empty until a bundle
    /// states `[[commissions.categories]]`; the row form was never computed.
    pub commissions: &'a [crate::commission_category::CommissionCategory],
    /// Precomputed uniform adjustment factors positionally matching
    /// `commissions` (computed once in `with_commissions`, avoiding per-month
    /// adjustment-list re-validation). `None` when empty or when an adjustment
    /// is invalid (falling back to `monthly_amount` to surface the error).
    #[doc(hidden)]
    pub commission_adj_factors: Option<Arc<Vec<f64>>>,
    /// Shared sorted category schema for `commissions` (computed once in
    /// `with_commissions`).
    #[doc(hidden)]
    pub commission_schema: Option<Arc<crate::category_map::CategorySchema>>,
    /// Current COI rate table (numeric dimensions: Issue_Age × Duration)
    pub coi_table: Option<&'a RateTable>,
    /// Guaranteed COI rate table. If `None`, the engine uses `coi_table` for
    /// guaranteed projections (common when current = guaranteed COI).
    pub guaranteed_coi_table: Option<&'a RateTable>,
    /// Current credited interest rate (monthly equivalent)
    pub credited_rate_monthly: f64,
    /// Discount rate for present values (annual). Scalar form; the commutation
    /// path and the `Flat` fallback for the cash-flow path read this.
    pub discount_rate: f64,
    /// Optional spot-rate curve for cash-flow prospective discounting
    /// (spot-rate-discount feature). `None` => flat discounting at
    /// `discount_rate` (the pre-feature behavior). Set per basis at engine
    /// setup from the basis's `DiscountSpec`; consumed by
    /// `compute_cash_flow_prospective` via [`FlexibleAssumptions::discount_source`].
    pub discount_source: Option<DiscountSource>,
    /// Mode 2 (`curves_per_step`): spot curves keyed by ALM valuation month.
    /// `Arc`-wrapped so per-firing assumption clones are cheap. When present,
    /// the ALM reserve loop selects the curve for the current `alm_month` and
    /// sets `discount_source` for that firing (see `compute_block_reserves`).
    /// `None` => not a per-step basis (no behavior change).
    pub discount_curves_per_step: Option<Arc<HashMap<u32, SpotCurve>>>,
    /// Mode 3 (`derive_from_yield`): when present, the ALM reserve loop derives
    /// the spot curve at each valuation month from the economic-scenario yield
    /// curve + spread, bootstraps, and sets `discount_source` for that firing.
    /// `None` => not a derive basis (no behavior change).
    pub discount_derive: Option<DiscountDeriveParams>,
    /// **Earned-rate feature** — per-projection-month monthly credited rates,
    /// indexed by absolute `policy_month`. When `Some` (and `vul_returns` is
    /// `None`), the Current-basis cycle uses `series[policy_month]` (clamped to
    /// the last entry) as the credited rate instead of the scalar
    /// `credited_rate_monthly`. This carries the VM-20 NAER glidepath into the
    /// inner-loop reserve re-projection; the ALM sets it per firing (see
    /// `compute_block_reserves`). `None` => single-rate behavior (unchanged).
    pub credited_rate_series: Option<std::sync::Arc<Vec<f64>>>,
    /// Optional additive annual credited-rate spread shift applied on
    /// `ProjectionBasis::Current` for non-VUL UL policies (default `0.0`:
    /// zero-cost, 0-ULP bit-identical). Used by `FullEngineGreeksPolicy::BumpFullEngine`
    /// for `UlSensitivity::CreditingSpread` so crediting shocks do not mutate
    /// `scenario.risk_free_rate` (avoiding leaks into scenario expense inflation
    /// or VUL proxies while working across scalar rates and `credited_rate_series`).
    pub crediting_spread_shift_annual: f64,
    /// **`spec/scenario-expense-inflation`** — cumulative expense-inflation
    /// factor per projection month, resolved per firing from the scenario's
    /// nominal rate path (`cpi = risk_free_rate − real_rate + margin`).
    ///
    /// Present only for a basis whose bundle states `[inflation] mode =
    /// "Scenario"`. `None` ⇒ `expenses::inflation_factor` resolves the config
    /// as before, which is byte-identical for `Flat` and `Vector` and an error
    /// for `Scenario` — and that error is deliberate: reaching it means a
    /// Scenario bundle ran with nobody resolving a series.
    ///
    /// Keyed by `BeginningOfMonth::calendar_month` (months since the path's
    /// first month), clamped to the last entry. `book_projected_expense` reads
    /// both of its clocks at that month: the series is a calendar path from the
    /// valuation date and has no issue-dated history for a policy clock.
    pub expense_inflation_series: Option<std::sync::Arc<Vec<f64>>>,
    /// **Earned-rate feature** — the basis's earned-rate spec (input), carried
    /// from setup to the firing. Set by `build_inner_loop_configs` only when the
    /// basis's recipe has `requires_earned_rate = true`; `compute_block_reserves`
    /// resolves it per firing into `credited_rate_series` using the run's forward
    /// economic scenario. `None` => the basis consumes no earned rate (the
    /// guaranteed-rate / fund-value default; unchanged behavior).
    pub earned_rate_spec: Option<EarnedRateSpec>,
    /// Maximum projection months
    pub max_months: Option<u32>,
    /// Projection basis: Current (default) or Guaranteed
    pub projection_basis: ProjectionBasis,
    /// Index assumptions for IUL products (per-index return series + holding rate).
    /// When set, the engine builds per-period `BucketAssumptions` from these.
    pub index_assumptions: Option<fund_bucket::IndexAssumptions<'a>>,
    /// Dynamic general-account new-money crediting (new-money-crediting). When
    /// `Some` and the policy is bucketed, a premium deposited this month starts a
    /// fresh new-money cohort at `rate_annual` instead of landing in the fixed
    /// holding. `None` ⇒ premiums credit as today. The ALM refreshes the rate per
    /// month from the product's new-money strategy.
    pub new_money: Option<fund_bucket::NewMoneyCrediting>,
    /// NLG required premium schedule table (dimensions: Issue_Age × Policy_Year).
    /// Looked up during cycle context building to get the cumulative threshold.
    pub nlg_schedule: Option<&'a RateTable>,
    /// Basic no-lapse guarantee: Minimum Monthly Premium per $1,000 by
    /// issue age, the fallback for a policy that states none.
    pub basic_nlg_mmp_table: Option<&'a RateTable>,
    /// Shadow account COI tables, positionally aligned with shadow account specs.
    pub shadow_coi_tables: Vec<Option<&'a RateTable>>,
    /// Banded COI rate tables, positionally aligned with the product's
    /// `banded_coi.bands`. Each slot is `Some` only when the corresponding
    /// band's `rate_basis` is `RateTable`; otherwise `None`. Empty when the
    /// product has no `banded_coi` spec.
    pub banded_coi_tables: Vec<Option<&'a RateTable>>,
    /// CG bucket COI Table A (by policy year — used when CG3 = 0).
    pub cg_coi_table_a: Option<&'a RateTable>,
    /// CG bucket COI Table B (by attained age — used when CG3 ≠ 0).
    pub cg_coi_table_b: Option<&'a RateTable>,
    /// Loan utilization rate: fraction of AV assumed to be loaned (0.0–1.0).
    /// 0.0 = no loans modeled. Set from block-level assumption or inforce data.
    pub loan_utilization_rate: f64,
    /// Annual withdrawal rate: fraction of eligible amount (AV - loans) to withdraw per year.
    /// 0.0 = no withdrawals modeled.
    pub withdrawal_rate: f64,
    /// Variable annuity (`spec/variable-annuity` FR-7): the share of the
    /// free-withdrawal allowance taken each month it is available, from the
    /// bundle's `[behavior.withdrawals].utilization`. Read by the VA step
    /// only; 0 = no elective withdrawals.
    pub withdrawal_utilization: f64,
    /// Premium strategy: how the premium amount is determined each period.
    pub premium_strategy: PremiumStrategy,
    /// VUL return assumptions by asset class. When set, the engine computes
    /// a weighted return from the asset class allocations and return assumptions
    /// instead of using the single `credited_rate_monthly`.
    pub vul_returns: Option<VulReturnAssumption>,
    /// Monthly separate account expense ratio (M&E + fund expenses).
    /// Applied as a deduction from the VUL gross return each month.
    /// Set by `project_vul()` from the product's expense charges.
    pub vul_expense_ratio_monthly: f64,
    /// Whether this policy is selected for audit detail output.
    /// When true, the engine captures CG bucket waterfall intermediates
    /// on each `MonthlyPeriod`.
    pub audit: bool,
    /// Policy identifier, propagated into `CycleContext.policy_id` so
    /// calculation-trace records can be keyed correctly. Left empty
    /// for callers that don't have a logical policy ID (e.g. the
    /// standalone project_ul entry point). Per-policy callers (the
    /// ALM orchestrator) set this to the inforce policy_id.
    pub policy_id: String,
    /// Whether to capture PeriodSnapshot on each MonthlyPeriod.
    /// Enables state persistence to ClickHouse and mid-projection checkpointing.
    pub capture_snapshots: bool,
    // --- 7702 rate tables ---
    /// CVAT: NSP rate table per $1,000 by (Attained_Age [, Gender, Risk_Class]).
    pub cvat_nsp_table: Option<&'a RateTable>,
    /// GPT: Guideline Single Premium per $1,000 by (Issue_Age [, Gender, Risk_Class]).
    pub gpt_gsp_table: Option<&'a RateTable>,
    /// GPT: Guideline Level Premium per $1,000 by (Issue_Age [, Gender, Risk_Class]).
    pub gpt_glp_table: Option<&'a RateTable>,
    /// Mortality timing convention used by reserve commutation derivation.
    ///
    /// Default `EndOfMonth` (no gross-up) preserves the engine's pre-recipe
    /// behavior on every existing run. UL-CRVM recipes opt into
    /// `ImmediatePayment` to align with the half-month interest accumulation
    /// admin systems use when claims are paid mid-month rather than at
    /// month-end.
    ///
    /// Phase 3 wires this through to commutation derivation only — the
    /// engine's COI / mortality step remains unchanged. A future phase
    /// (or carrier-specific extension) may extend the gross-up convention
    /// to the engine's reserve dispatch where the data warrants.
    pub mortality_timing: MortalityTiming,
    /// Months since the projection start, set per block-month by the ALM
    /// orchestrator exactly as `credited_rate_monthly` is.
    ///
    /// The cycle otherwise knows only policy time, which cannot express a cost
    /// that is a calendar fact about the company rather than about the policy
    /// — the `calendar` inflation anchor on an expense category. Zero on the
    /// standalone march, where there is no block clock, so a calendar-anchored
    /// column does not inflate there. The reserve path builders run their own
    /// calendar clock from the path's first month instead.
    pub alm_month: u32,
    /// Lapse-prevention premium top-up configuration.
    ///
    /// When `Some(cfg)`, the engine computes, on each projection month,
    /// the additional premium needed to prevent policy lapse (backward-walk
    /// linear solve). The top-up is additive to the stated premium from the
    /// active `PremiumStrategy`; the strategy ratchet is not affected.
    ///
    /// `None` (the default) disables the feature entirely — no behavioral
    /// or performance change on existing runs (single branch check per month).
    ///
    /// # TOML
    ///
    /// ```toml
    /// [lapse_prevention]
    /// max_annual_top_up = 10000.0   # optional; omit for uncapped
    /// ```
    pub lapse_prevention: Option<LapsePreventionConfig>,

    /// Premium-suspension behavior assumption (a *non-decrementing decrement*).
    ///
    /// When `Some(cfg)`, the engine scales the monthly scheduled premium by the
    /// surviving full-pay share `cfg.paying_fraction(policy_year)` — modeling
    /// the share of contracts that have stopped remitting premium. It scales
    /// premium remitted only; inforce count is untouched.
    ///
    /// `None` (the default) is identity: `paying_fraction ≡ 1.0`, byte-identical
    /// to a run without the feature. Orthogonal to `lapse_prevention` — with
    /// that on, the suspended premium is floored at the minimum-to-survive
    /// ("resume only to save from lapsing"); with it off, a suspended policy
    /// lapses (the UL-as-term case).
    pub premium_suspension: Option<PremiumSuspensionConfig>,

    /// **reinvest-dynamic-strategy R6 (REQ-520)** — when `true`, the
    /// cash-flow-method inner-loop dispatch accumulates `Σ t·CF·vᵗ`
    /// alongside the PV it already computes and surfaces the per-policy
    /// Macaulay liability duration on `ReserveBreakdown.liability_duration`.
    ///
    /// `false` (the default) is byte-identical to pre-feature behavior:
    /// the duration walk is gated off entirely (no extra arithmetic). The
    /// ALM setup sets this only on the **best-estimate** basis and only
    /// when the run's reinvestment config carries `dynamic.duration_targeting`,
    /// so production runs without dynamic duration targeting pay nothing.
    pub accumulate_liability_duration: bool,

    /// **recipe-path-gpvad PR-1 (REQ-101/102)** — when `true`, the inner-loop
    /// projection also emits the path's monthly **net cash flow** from the
    /// valuation month — signed, inflow-positive, `premium − (death claims +
    /// surrender benefits + maturity benefit) − projected expenses` — on
    /// `ReserveBreakdown::net_cash_flows` (cash-flow-method dispatch) and
    /// `InnerLoopResult::net_cash_flows` (PV bases). The block-level GPVAD
    /// reserve (PR-2) folds these across the block.
    ///
    /// `false` (the default) is byte-identical to pre-feature behaviour: no
    /// vector is allocated and no arithmetic runs. The ALM orchestrator sets
    /// it only on the per-scenario assumptions of GPVAD-eligible bases.
    pub emit_net_cash_flows: bool,
    /// **reserve-carry-path PR-2 (FR-2)** — capture the projection's monthly
    /// stream and hand back the twelve-month per-unit reserve path on
    /// `InnerLoopResult::carry_path`. `false` (the default) allocates
    /// nothing and is byte-identical to pre-feature behaviour.
    pub emit_carry_path: bool,
}

/// How death claims are presumed to be paid within the month — affects
/// the interest accumulation factor in commutation `Cx`.
///
/// `EndOfMonth` (default) is the engine's pre-recipe behavior — no
/// adjustment, claims discounted to month-end. `ImmediatePayment` adds
/// half a month of interest to each claim, the UL-CRVM convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MortalityTiming {
    /// `ipc_adj = 1.0` — claims paid at month-end, no interest adjustment.
    /// Engine default.
    #[default]
    EndOfMonth,
    /// `ipc_adj = (1 + i_annual)^(1/24)` — claims paid mid-month, half a
    /// month of interest added. UL-CRVM convention.
    ImmediatePayment,
}

/// Re-export: `VulReturnAssumption` now lives in `scenario`.
///
/// `scenario` builds these — `equity_classes::scenario_to_vul_returns` is their
/// constructor — while `flexible` only stores and reads one. The dependency was
/// pointing the wrong way, which is what made `scenario` import `flexible`.
/// Re-exported so existing paths keep resolving until Phase 4
/// (`spec/separate-flexible-crate` Task 3).
pub use actuarial_math::scenario::VulReturnAssumption;

/// The scenario's monthly path per strategy index
/// (spec/iul-indexed-crediting FR-6 source 2). An index binds only when its
/// asset class is present in every scenario month; entry `i` is the class's
/// return in scenario month `i`, read by policy month `i + 1`.
pub fn index_series_from_scenario(
    ic: &crate::product::IndexedCrediting,
    scenario: &actuarial_math::scenario::GeneratedScenario,
) -> HashMap<String, Arc<Vec<f64>>> {
    let mut out = HashMap::new();
    for id in ic.index_ids() {
        let Some(class) = ic.asset_class_for(id) else {
            continue;
        };
        let series: Option<Vec<f64>> = scenario
            .months
            .iter()
            .map(|m| {
                m.asset_class_returns
                    .as_ref()?
                    .iter()
                    .find(|(c, _)| *c == class)
                    .map(|(_, r)| *r)
            })
            .collect();
        if let Some(series) = series
            && !series.is_empty()
        {
            out.insert(id.to_string(), Arc::new(series));
        }
    }
    out
}

impl<'a> FlexibleAssumptions<'a> {
    /// Create new assumptions with required fields
    pub fn new(mortality: &'a MortalityAssumptionSet, credited_rate_annual: f64) -> Self {
        // Convert annual rate to monthly equivalent
        let credited_rate_monthly =
            actuarial_math::common::det_math::compound_monthly_rate(credited_rate_annual);

        Self {
            mortality,
            underwriting: None,
            lapse: None,
            expenses: None,
            commissions: &[],
            commission_adj_factors: None,
            commission_schema: None,
            coi_table: None,
            guaranteed_coi_table: None,
            credited_rate_monthly,
            discount_rate: credited_rate_annual,
            discount_source: None,
            discount_curves_per_step: None,
            discount_derive: None,
            credited_rate_series: None,
            crediting_spread_shift_annual: 0.0,
            expense_inflation_series: None,
            earned_rate_spec: None,
            max_months: None,
            projection_basis: ProjectionBasis::default(),
            index_assumptions: None,
            new_money: None,
            nlg_schedule: None,
            basic_nlg_mmp_table: None,
            shadow_coi_tables: Vec::new(),
            banded_coi_tables: Vec::new(),
            cg_coi_table_a: None,
            cg_coi_table_b: None,
            loan_utilization_rate: 0.0,
            withdrawal_rate: 0.0,
            withdrawal_utilization: 0.0,
            premium_strategy: PremiumStrategy::default(),
            vul_returns: None,
            vul_expense_ratio_monthly: 0.0,
            audit: false,
            policy_id: String::new(),
            capture_snapshots: false,
            cvat_nsp_table: None,
            gpt_gsp_table: None,
            gpt_glp_table: None,
            mortality_timing: MortalityTiming::default(),
            alm_month: 0,
            lapse_prevention: None,
            premium_suspension: None,
            accumulate_liability_duration: false,
            emit_net_cash_flows: false,
            emit_carry_path: false,
        }
    }

    /// Hand back the twelve-month per-unit reserve path from each firing
    /// (spec/reserve-carry-path FR-2).
    pub fn with_carry_path(mut self) -> Self {
        self.emit_carry_path = true;
        self
    }

    /// Emit the projection's monthly net cash flow (recipe-path-gpvad REQ-101).
    pub fn with_net_cash_flows(mut self) -> Self {
        self.emit_net_cash_flows = true;
        self
    }

    /// Set the mortality timing convention. Default is `EndOfMonth` (no
    /// gross-up) which matches the engine's pre-recipe behavior.
    /// `ImmediatePayment` adds half a month of interest to commutation Cx,
    /// the UL-CRVM convention.
    pub fn with_mortality_timing(mut self, timing: MortalityTiming) -> Self {
        self.mortality_timing = timing;
        self
    }

    /// **Phase 12** — Override discount and credited rates from a bound
    /// scenario's first-month risk-free rate (a Phase 12 simplification).
    /// Production VM-20 uses per-period rate variation through the
    /// projection horizon; the first-month proxy is appropriate for
    /// deterministic scenario binding and short-horizon stress testing.
    /// Phase 13+ wires per-period scenario rates into the engine's path
    /// loops.
    ///
    /// Returns `Self` with `discount_rate` and `credited_rate_monthly`
    /// overridden; all other fields preserved.
    pub fn with_scenario_proxy(
        mut self,
        scenario: &actuarial_math::scenario::GeneratedScenario,
    ) -> Self {
        if let Some(first_month) = scenario.months.first() {
            self.discount_rate = first_month.risk_free_rate;
            // Convert annual to monthly equivalent.
            self.credited_rate_monthly =
                actuarial_math::common::det_math::compound_monthly_rate(first_month.risk_free_rate);
        }
        self
    }

    /// Add underwriting adjustments
    pub fn with_underwriting(mut self, underwriting: &'a UnderwritingAdjustments) -> Self {
        self.underwriting = Some(underwriting);
        self
    }

    /// Add lapse assumptions
    pub fn with_lapse(mut self, lapse: &'a LapseTable) -> Self {
        self.lapse = Some(lapse);
        self
    }

    /// Attach commission categories for this (product, basis).
    pub fn with_commissions(
        mut self,
        commissions: &'a [crate::commission_category::CommissionCategory],
    ) -> Self {
        self.commissions = commissions;
        self.commission_adj_factors = if commissions.is_empty() {
            None
        } else {
            commissions
                .iter()
                .map(|c| {
                    if c.adjustments.is_empty() {
                        Ok(1.0)
                    } else {
                        crate::expenses::uniform_adjustment_factor(&c.adjustments, &c.name)
                    }
                })
                .collect::<Result<Vec<f64>, _>>()
                .ok()
                .map(Arc::new)
        };
        self.commission_schema = if commissions.is_empty() {
            None
        } else {
            Some(crate::category_map::CategorySchema::from_names(
                commissions.iter().map(|c| &c.name),
            ))
        };
        self
    }

    pub fn with_expenses(mut self, expenses: &'a ResolvedExpenses) -> Self {
        self.expenses = Some(expenses);
        self
    }

    /// Add current COI table (a `RateTable` with dimensions Issue_Age × Duration)
    pub fn with_coi_table(mut self, coi: &'a RateTable) -> Self {
        self.coi_table = Some(coi);
        self
    }

    /// Add guaranteed COI table. If not set, guaranteed projections use the
    /// current COI table (appropriate when current = guaranteed).
    pub fn with_guaranteed_coi_table(mut self, coi: &'a RateTable) -> Self {
        self.guaranteed_coi_table = Some(coi);
        self
    }

    /// Set the projection basis (Current or Guaranteed).
    pub fn with_projection_basis(mut self, basis: ProjectionBasis) -> Self {
        self.projection_basis = basis;
        self
    }

    /// Set discount rate
    pub fn with_discount_rate(mut self, rate: f64) -> Self {
        self.discount_rate = rate;
        self
    }

    /// Set the resolved spot-rate discount source for the cash-flow path.
    /// When unset, discounting falls back to flat at `discount_rate`.
    pub fn with_discount_source(mut self, source: DiscountSource) -> Self {
        self.discount_source = Some(source);
        self
    }

    /// Resolve the effective discount source for the cash-flow prospective
    /// path: the configured curve if present, otherwise flat at `discount_rate`
    /// (bit-identical to the pre-feature behavior).
    pub fn discount_source(&self) -> DiscountSource {
        self.discount_source
            .clone()
            .unwrap_or(DiscountSource::Flat(self.discount_rate))
    }

    /// Set the Mode 2 per-valuation-step spot-curve map (keyed by ALM month).
    /// The ALM reserve loop selects the curve for the current valuation month.
    pub fn with_discount_curves_per_step(mut self, curves: Arc<HashMap<u32, SpotCurve>>) -> Self {
        self.discount_curves_per_step = Some(curves);
        self
    }

    /// Set the Mode 3 derive-from-yield parameters. The ALM reserve loop
    /// bootstraps a spot curve from the economic-scenario yield curve + spread
    /// at each valuation month.
    pub fn with_discount_derive(mut self, params: DiscountDeriveParams) -> Self {
        self.discount_derive = Some(params);
        self
    }

    /// Set the per-projection-month credited-rate series (earned-rate feature).
    /// Indexed by absolute `policy_month`; the Current-basis cycle uses it
    /// (clamped to the last entry) in place of the scalar credited rate.
    pub fn with_credited_rate_series(mut self, series: std::sync::Arc<Vec<f64>>) -> Self {
        self.credited_rate_series = Some(series);
        self
    }

    /// Set the per-projection-month cumulative expense-inflation factor series
    /// (`spec/scenario-expense-inflation`). Built by
    /// [`crate::expenses::scenario_inflation_series`] from the firing's forward
    /// rate path; set only for a basis whose bundle states
    /// `[inflation] mode = "Scenario"`.
    pub fn with_expense_inflation_series(mut self, series: std::sync::Arc<Vec<f64>>) -> Self {
        self.expense_inflation_series = Some(series);
        self
    }

    /// Set the basis's earned-rate spec (earned-rate feature). The ALM resolves
    /// it per firing into `credited_rate_series`. Set only for bases whose
    /// recipe requires an earned rate.
    pub fn with_earned_rate_spec(mut self, spec: EarnedRateSpec) -> Self {
        self.earned_rate_spec = Some(spec);
        self
    }

    /// Set maximum projection months
    pub fn with_max_months(mut self, months: u32) -> Self {
        self.max_months = Some(months);
        self
    }

    /// Enable dynamic new-money crediting for this month (new-money-crediting).
    pub fn with_new_money(mut self, new_money: fund_bucket::NewMoneyCrediting) -> Self {
        self.new_money = Some(new_money);
        self
    }

    /// Set index assumptions for IUL products.
    pub fn with_index_assumptions(
        mut self,
        index_assumptions: fund_bucket::IndexAssumptions<'a>,
    ) -> Self {
        self.index_assumptions = Some(index_assumptions);
        self
    }

    /// Set NLG required premium schedule table.
    pub fn with_nlg_schedule(mut self, schedule: &'a RateTable) -> Self {
        self.nlg_schedule = Some(schedule);
        self
    }

    /// Attach the basic guarantee's Minimum Monthly Premium rate table.
    pub fn with_basic_nlg_mmp_table(mut self, table: &'a RateTable) -> Self {
        self.basic_nlg_mmp_table = Some(table);
        self
    }

    /// Set shadow account COI tables (positionally aligned with product's shadow specs).
    pub fn with_shadow_coi_tables(mut self, tables: Vec<Option<&'a RateTable>>) -> Self {
        self.shadow_coi_tables = tables;
        self
    }

    /// Set banded COI rate tables (positionally aligned with `product.banded_coi.bands`).
    pub fn with_banded_coi_tables(mut self, tables: Vec<Option<&'a RateTable>>) -> Self {
        self.banded_coi_tables = tables;
        self
    }

    /// Set premium strategy.
    pub fn with_premium_strategy(mut self, strategy: PremiumStrategy) -> Self {
        self.premium_strategy = strategy;
        self
    }

    /// Set annual withdrawal rate (0.0–1.0).
    pub fn with_withdrawal_rate(mut self, rate: f64) -> Self {
        self.withdrawal_rate = rate;
        self
    }

    /// Set the variable annuity's elective-withdrawal utilization.
    pub fn with_withdrawal_utilization(mut self, utilization: f64) -> Self {
        self.withdrawal_utilization = utilization;
        self
    }

    /// Set loan utilization rate (0.0–1.0).
    pub fn with_loan_utilization_rate(mut self, rate: f64) -> Self {
        self.loan_utilization_rate = rate;
        self
    }

    /// Set CG bucket COI tables (Table A by policy year, Table B by attained age).
    pub fn with_cg_coi_tables(mut self, table_a: &'a RateTable, table_b: &'a RateTable) -> Self {
        self.cg_coi_table_a = Some(table_a);
        self.cg_coi_table_b = Some(table_b);
        self
    }

    /// Set VUL return assumptions (asset class allocations + returns).
    pub fn with_vul_returns(mut self, returns: VulReturnAssumption) -> Self {
        self.vul_returns = Some(returns);
        self
    }

    /// Bind VUL returns from a generated scenario plus per-policy
    /// allocations. Convenience wrapper over
    /// [`actuarial_math::scenario::vul_return_assumption_from_scenario_strict`].
    /// Validates allocations and that every allocation class is present
    /// in every month of the scenario's `asset_class_returns`.
    pub fn with_vul_returns_from_scenario(
        mut self,
        scenario: &actuarial_math::scenario::GeneratedScenario,
        allocations: HashMap<AssetClass, f64>,
    ) -> Result<Self, actuarial_math::scenario::ScenarioError> {
        self.vul_returns = Some(
            actuarial_math::scenario::vul_return_assumption_from_scenario_strict(
                scenario,
                allocations,
            )?,
        );
        Ok(self)
    }

    /// Bind an IUL product's index series from a generated scenario
    /// (spec/iul-indexed-crediting FR-6 source 2): each strategy index whose
    /// asset class the scenario carries every month reads that class's
    /// monthly path, on the policy-month indexing the VUL returns use. An
    /// index the scenario does not carry keeps whatever series it had.
    pub fn with_index_series_from_scenario(
        mut self,
        ic: &crate::product::IndexedCrediting,
        scenario: &actuarial_math::scenario::GeneratedScenario,
    ) -> Self {
        let bound = index_series_from_scenario(ic, scenario);
        if bound.is_empty() {
            return self;
        }
        let mut ia = self.index_assumptions.take().unwrap_or_default();
        ia.monthly_by_index.extend(bound);
        self.index_assumptions = Some(ia);
        self
    }

    /// Enable audit detail output for this policy.
    pub fn with_audit(mut self, enabled: bool) -> Self {
        self.audit = enabled;
        self
    }

    /// Enable per-period state snapshot capture.
    pub fn with_snapshots(mut self, enabled: bool) -> Self {
        self.capture_snapshots = enabled;
        self
    }

    /// Set CVAT NSP rate table.
    pub fn with_cvat_nsp_table(mut self, table: &'a RateTable) -> Self {
        self.cvat_nsp_table = Some(table);
        self
    }

    /// Set GPT GSP rate table.
    pub fn with_gpt_gsp_table(mut self, table: &'a RateTable) -> Self {
        self.gpt_gsp_table = Some(table);
        self
    }

    /// Set GPT GLP rate table.
    pub fn with_gpt_glp_table(mut self, table: &'a RateTable) -> Self {
        self.gpt_glp_table = Some(table);
        self
    }

    /// Enable lapse-prevention premium top-up with the given configuration.
    ///
    /// When set, the engine computes on each projection month the additional
    /// premium needed to prevent the policy from lapsing (backward-walk linear
    /// solve). The top-up is additive to the stated premium from the active
    /// []; the strategy ratchet is not affected.
    ///
    /// Pass  for uncapped (full gap always applied).
    ///
    /// []: crate::types::PremiumStrategy
    pub fn with_lapse_prevention(mut self, cfg: LapsePreventionConfig) -> Self {
        self.lapse_prevention = Some(cfg);
        self
    }

    /// Set the premium-suspension behavior assumption. `None` (the default)
    /// leaves premium unscaled (identity). See [`PremiumSuspensionConfig`].
    pub fn with_premium_suspension(mut self, cfg: PremiumSuspensionConfig) -> Self {
        self.premium_suspension = Some(cfg);
        self
    }
}
