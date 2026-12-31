//! ALM Phase-2 population observation capture and multi-scope reconciliation (`#633` PR 2).
//!
//! Captures per-policy-month [`PolicyMonthPopulationObservation`] records from
//! [`super::AlmOrchestrator`] Phase 2 across all five [`BlockProduct`] families,
//! pre-cycle lapses, and step-error forced exits, preserving exact `0 ULP`
//! invariance between sequential and Rayon-parallel chunk execution.

use std::collections::{HashMap, HashSet};
use std::fmt;

use actuarial_math::common::{
    ContractValueCursor, DecrementTiming, NumericalPolicy, OtherExitKind,
    PolicyMonthPopulationObservation, PopulationAdjustmentKind, PopulationCursor,
    PopulationRecordView, PopulationVerificationReport, PostExitCashFlowKind,
    ReportedBlockMonthTotals, reconcile_population,
};
use actuarial_math::policy_month::RealizedDecrement;
use actuarial_math::policy_month::conventions::INFORCE_FLOOR;
use flexible_engine::{CycleStep, MonthlyPeriod};

use super::block_product::BlockProduct;
use super::liability_step::PolicyStepBatchCtx;
use super::types::{MonthlyBlockResult, PolicyStateEntry};

/// Context for recording one stepped policy-month population observation.
pub(super) struct SteppedPolicyObsCtx<'a> {
    pub scenario_id: usize,
    pub block_id: &'a str,
    pub month: u32,
    pub entry: &'a PolicyStateEntry,
    pub bom_inforce: f64,
    pub bom_policy_month: u32,
    pub product: Option<&'a BlockProduct>,
    pub period: &'a MonthlyPeriod,
}

fn pre_retirement_inforce(
    bom: f64,
    timing: DecrementTiming,
    q: f64,
    w: f64,
    explicit_deaths: f64,
    explicit_lapses: f64,
) -> f64 {
    match timing {
        DecrementTiming::DeathBeforeLapse => {
            let deaths = bom * q;
            let lapses = (bom - deaths) * w;
            (bom - (deaths + lapses)).max(0.0)
        }
        DecrementTiming::LapseBeforeDeath => {
            let lapses = bom * w;
            let deaths = (bom - lapses) * q;
            (bom - (lapses + deaths)).max(0.0)
        }
        DecrementTiming::ExplicitCounts => (bom - (explicit_deaths + explicit_lapses)).max(0.0),
    }
}

fn has_settlement_cash_flow(period: &MonthlyPeriod) -> bool {
    period.death_claims > 0.0
        || period.surrender_benefits > 0.0
        || period.maturity_benefit > 0.0
        || period.glwb_payment > 0.0
        || period.av_released_at_death > 0.0
        || period.av_released_at_lapse > 0.0
        || period.av_released_at_maturity > 0.0
        || period.loan_loss > 0.0
        || period.loan_released_at_surrender > 0.0
        || period.loan_released_at_death > 0.0
}

/// One policy's identity-tagged inline continuity cursor (`#790`, `#791`).
///
/// `policy_id` is private to this module so cursor identities remain immutable
/// after `PolicyCursorSet::init_labeled`, guaranteeing positional validation
/// rejects duplicates without rebuilding a per-month `HashSet` (`#796`).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PolicyCursorEntry<S> {
    policy_id: Box<str>,
    pub(super) state: S,
}

/// Structured failure returned when inline policy cursors disagree with the active block (`#790`, `#791`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PolicyCursorError(String);

impl fmt::Display for PolicyCursorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Identity-validated per-block continuity cursor storage for inline Phase-2 checks (`#790`, `#791`).
#[derive(Debug, Clone)]
pub(super) struct PolicyCursorSet<S> {
    label: &'static str,
    scenario_id: usize,
    block_id: Box<str>,
    entries: Vec<PolicyCursorEntry<S>>,
}

impl<S: Default> PolicyCursorSet<S> {
    pub(super) fn init_labeled(
        label: &'static str,
        scenario_id: usize,
        block_id: &str,
        policies: &[PolicyStateEntry],
    ) -> Result<Self, PolicyCursorError> {
        let mut seen = HashSet::with_capacity(policies.len());
        let mut entries = Vec::with_capacity(policies.len());
        for p in policies {
            if !seen.insert(p.policy_id.as_str()) {
                return Err(PolicyCursorError(format!(
                    "duplicate policy_id '{}' in inline {label} cursor set (scenario={scenario_id}, block='{block_id}')",
                    p.policy_id
                )));
            }
            entries.push(PolicyCursorEntry {
                policy_id: Box::<str>::from(p.policy_id.as_str()),
                state: S::default(),
            });
        }
        Ok(Self {
            label,
            scenario_id,
            block_id: Box::<str>::from(block_id),
            entries,
        })
    }
}

impl<S> PolicyCursorSet<S> {
    pub(super) fn validate(
        &self,
        scenario_id: usize,
        block_id: &str,
        policies: &[PolicyStateEntry],
    ) -> Result<(), PolicyCursorError> {
        let label = self.label;
        if self.scenario_id != scenario_id {
            return Err(PolicyCursorError(format!(
                "inline {label} cursor scenario mismatch for block '{block_id}': expected={}, actual={scenario_id}",
                self.scenario_id
            )));
        }
        if self.block_id.as_ref() != block_id {
            return Err(PolicyCursorError(format!(
                "inline {label} cursor block mismatch: expected='{}', actual='{block_id}'",
                self.block_id
            )));
        }
        if self.entries.len() != policies.len() {
            return Err(PolicyCursorError(format!(
                "inline {label} cursor length mismatch (scenario={scenario_id}, block='{block_id}'): expected={}, actual={}",
                self.entries.len(),
                policies.len()
            )));
        }
        // Uniqueness of `self.entries[i].policy_id` is enforced at `init_labeled`,
        // and `policy_id` is immutable outside this module. Therefore positional
        // equality `self.entries[i].policy_id == policies[i].policy_id` strictly
        // implies `policies` has no duplicates, reorderings, or equal-length
        // replacements without rebuilding a per-month `HashSet` (`#796`).
        for (index, (cur, pol)) in self.entries.iter().zip(policies).enumerate() {
            if cur.policy_id.as_ref() != pol.policy_id.as_str() {
                return Err(PolicyCursorError(format!(
                    "inline {label} cursor identity mismatch at index {index} (scenario={scenario_id}, block='{block_id}'): expected='{}', actual='{}'",
                    cur.policy_id, pol.policy_id
                )));
            }
        }
        Ok(())
    }

    pub(super) fn entries_mut(&mut self) -> &mut [PolicyCursorEntry<S>] {
        &mut self.entries
    }

    /// Estimate total owned memory including stack struct, `Vec` capacity, boxed IDs, and cursor state heap bytes.
    #[cfg(test)]
    pub(super) fn heap_bytes_with(&self, state_heap: impl Fn(&S) -> usize) -> usize {
        std::mem::size_of::<Self>()
            + self.block_id.len()
            + self.entries.capacity() * std::mem::size_of::<PolicyCursorEntry<S>>()
            + self
                .entries
                .iter()
                .map(|e| e.policy_id.len() + state_heap(&e.state))
                .sum::<usize>()
    }
}

pub(super) type PopulationCursorEntry = PolicyCursorEntry<Option<PopulationCursor>>;
pub(super) type PopulationCursorSet = PolicyCursorSet<Option<PopulationCursor>>;
pub(super) type ContractValueCursorEntry = PolicyCursorEntry<ContractValueCursor>;
pub(super) type ContractValueCursorSet = PolicyCursorSet<ContractValueCursor>;

impl PopulationCursorSet {
    pub(super) fn init(
        scenario_id: usize,
        block_id: &str,
        policies: &[PolicyStateEntry],
    ) -> Result<Self, PolicyCursorError> {
        Self::init_labeled("population", scenario_id, block_id, policies)
    }

    #[cfg(test)]
    pub(super) fn heap_bytes_estimate(&self) -> usize {
        self.heap_bytes_with(|_| 0)
    }
}

impl ContractValueCursorSet {
    pub(super) fn init(
        scenario_id: usize,
        block_id: &str,
        policies: &[PolicyStateEntry],
    ) -> Result<Self, PolicyCursorError> {
        Self::init_labeled("contract_value", scenario_id, block_id, policies)
    }

    #[cfg(test)]
    pub(super) fn heap_bytes_estimate(&self) -> usize {
        self.heap_bytes_with(ContractValueCursor::heap_bytes)
    }
}

/// Build a zero-allocation borrowed observation view when `lapse_before_cycle` or step error retires a policy.
pub(super) fn observation_view_for_departure<'a>(
    ctx: &'a PolicyStepBatchCtx<'_, '_>,
    entry: &'a PolicyStateEntry,
    bom_inforce: f64,
    bom_policy_month: u32,
    exit_kind: OtherExitKind,
    dep: &MonthlyPeriod,
) -> PopulationRecordView<'a> {
    let product_family = match exit_kind {
        OtherExitKind::LapseBeforeCycle => "universal_life",
        _ => "unknown",
    };
    let settled = dep.loan_loss > 0.0 || dep.loan_released_at_surrender > 0.0;
    PopulationRecordView {
        scenario_id: ctx.scenario_id,
        block_id: ctx.block_id,
        month: ctx.month,
        policy_id: &entry.policy_id,
        product_family,
        timing: DecrementTiming::DeathBeforeLapse,
        is_anniversary: bom_policy_month > 0 && bom_policy_month.is_multiple_of(12),
        is_issue_month: bom_policy_month == 1,
        bom_inforce,
        entries: 0.0,
        reinstatements: 0.0,
        mortality_rate: 0.0,
        lapse_rate: 0.0,
        explicit_deaths: None,
        explicit_lapses: None,
        maturities: 0.0,
        other_exits: bom_inforce,
        other_exit_kind: Some(exit_kind),
        adjustment: 0.0,
        adjustment_kind: None,
        observed_eom_inforce: 0.0,
        bom_active_contracts: 1,
        entry_contracts: 0,
        reinstatement_contracts: 0,
        terminated_contracts: 1,
        eom_active_contracts: 0,
        has_exit_settlement_flow: settled,
        post_exit_cash_flow_kind: if settled {
            PostExitCashFlowKind::ContractualSettlement
        } else {
            PostExitCashFlowKind::None
        },
        post_exit_active_flow_amount: 0.0,
    }
}

/// Build a zero-allocation borrowed observation view for a successfully stepped policy.
pub(super) fn observation_view_for_stepped_policy<'a>(
    ctx: SteppedPolicyObsCtx<'a>,
) -> PopulationRecordView<'a> {
    let still_inforce = ctx.entry.state.is_inforce();
    let observed_eom_inforce = if still_inforce {
        ctx.entry.state.inforce
    } else {
        0.0
    };
    let eom_active_contracts = u64::from(still_inforce);
    let terminated_contracts = u64::from(!still_inforce);
    let settled = has_settlement_cash_flow(ctx.period);

    let mut maturities = 0.0;
    let mut other_exits = 0.0;
    let mut other_exit_kind = None;
    let mut adjustment = 0.0;
    let mut adjustment_kind = None;

    let realized = ctx.period.realized_decrement;
    let is_discrete = realized != RealizedDecrement::ExpectedFractional;
    let (explicit_deaths, explicit_lapses, exp_d, exp_l) = if is_discrete {
        let d = if realized == RealizedDecrement::Died {
            ctx.bom_inforce
        } else {
            0.0
        };
        let l = if realized == RealizedDecrement::Lapsed {
            ctx.bom_inforce
        } else {
            0.0
        };
        (Some(d), Some(l), d, l)
    } else {
        (None, None, 0.0, 0.0)
    };

    let (product_family, timing, mortality_rate, lapse_rate) = match ctx.product {
        Some(BlockProduct::UniversalLife(ul)) => {
            let mort_pos = ul
                .cycle_steps
                .iter()
                .position(|&s| s == CycleStep::ApplyMortality);
            let lapse_pos = ul
                .cycle_steps
                .iter()
                .position(|&s| s == CycleStep::ApplyLapse);
            let loan_pos = ul
                .cycle_steps
                .iter()
                .position(|&s| s == CycleStep::MaintainPolicyLoan);
            let timing = if is_discrete {
                DecrementTiming::ExplicitCounts
            } else {
                match (mort_pos, lapse_pos) {
                    (Some(mp), Some(lp)) if lp < mp => DecrementTiming::LapseBeforeDeath,
                    (None, Some(_)) => DecrementTiming::LapseBeforeDeath,
                    _ => DecrementTiming::DeathBeforeLapse,
                }
            };
            let (q, w) = if ctx.period.overloan {
                let mort_before = mort_pos.is_some_and(|mp| loan_pos.is_none_or(|lp| mp < lp));
                let lapse_before = lapse_pos.is_some_and(|wp| loan_pos.is_none_or(|lp| wp < lp));
                (
                    if mort_before {
                        ctx.period.mortality_rate
                    } else {
                        0.0
                    },
                    if lapse_before {
                        ctx.period.lapse_rate
                    } else {
                        0.0
                    },
                )
            } else {
                (ctx.period.mortality_rate, ctx.period.lapse_rate)
            };
            let post_dec = pre_retirement_inforce(ctx.bom_inforce, timing, q, w, exp_d, exp_l);
            if ctx.period.overloan && (!is_discrete || post_dec > 0.0) {
                other_exits = post_dec;
                other_exit_kind = Some(OtherExitKind::Overloan);
            } else if !still_inforce {
                if ctx.entry.state.attained_age_months >= ul.maturity_age * 12 {
                    maturities = post_dec;
                } else if post_dec > 0.0 && post_dec < INFORCE_FLOOR {
                    adjustment = -post_dec;
                    adjustment_kind = Some(PopulationAdjustmentKind::FloorRetirement);
                } else if post_dec >= INFORCE_FLOOR {
                    other_exits = post_dec;
                    other_exit_kind = Some(OtherExitKind::ContractExpired);
                }
            }
            ("universal_life", timing, q, w)
        }
        other_product => {
            let family = match other_product {
                Some(BlockProduct::Fixed(_)) => "fixed",
                Some(BlockProduct::DeferredAnnuity(_)) => "deferred_annuity",
                Some(BlockProduct::ParWl(_)) => "par_wl",
                Some(BlockProduct::Iswl(_)) => "iswl",
                Some(BlockProduct::UniversalLife(_)) => "universal_life",
                None => "unknown",
            };
            let timing = if is_discrete {
                DecrementTiming::ExplicitCounts
            } else {
                DecrementTiming::DeathBeforeLapse
            };
            let (q, w) = (ctx.period.mortality_rate, ctx.period.lapse_rate);
            let post_dec = pre_retirement_inforce(ctx.bom_inforce, timing, q, w, exp_d, exp_l);
            if !still_inforce {
                if ctx.period.overloan && (!is_discrete || post_dec > 0.0) {
                    other_exits = post_dec;
                    other_exit_kind = Some(OtherExitKind::Overloan);
                } else if post_dec > 0.0
                    && (ctx.period.maturity_benefit > 0.0
                        || ctx.period.av_released_at_maturity > 0.0)
                {
                    maturities = post_dec;
                } else if post_dec > 0.0 && post_dec < INFORCE_FLOOR {
                    adjustment = -post_dec;
                    adjustment_kind = Some(PopulationAdjustmentKind::FloorRetirement);
                } else if post_dec >= INFORCE_FLOOR {
                    other_exits = post_dec;
                    other_exit_kind = Some(OtherExitKind::ContractExpired);
                }
            }
            (family, timing, q, w)
        }
    };

    PopulationRecordView {
        scenario_id: ctx.scenario_id,
        block_id: ctx.block_id,
        month: ctx.month,
        policy_id: &ctx.entry.policy_id,
        product_family,
        timing,
        is_anniversary: ctx.bom_policy_month > 0 && ctx.bom_policy_month.is_multiple_of(12),
        is_issue_month: ctx.bom_policy_month == 1,
        bom_inforce: ctx.bom_inforce,
        entries: 0.0,
        reinstatements: 0.0,
        mortality_rate,
        lapse_rate,
        explicit_deaths,
        explicit_lapses,
        maturities,
        other_exits,
        other_exit_kind,
        adjustment,
        adjustment_kind,
        observed_eom_inforce,
        bom_active_contracts: 1,
        entry_contracts: 0,
        reinstatement_contracts: 0,
        terminated_contracts,
        eom_active_contracts,
        has_exit_settlement_flow: settled,
        post_exit_cash_flow_kind: if eom_active_contracts == 0 && settled {
            PostExitCashFlowKind::ContractualSettlement
        } else {
            PostExitCashFlowKind::None
        },
        post_exit_active_flow_amount: 0.0,
    }
}

/// Extract one block-month's reported totals (`None` for month 0, which is excluded from `POP-03`).
pub fn reported_totals_for_month(
    scenario_id: usize,
    block_id: &str,
    m: &MonthlyBlockResult,
) -> Option<ReportedBlockMonthTotals> {
    (m.month != 0).then(|| ReportedBlockMonthTotals {
        scenario_id,
        block_id: block_id.to_string(),
        month: m.month,
        reported_policy_count: m.policy_count,
        reported_total_eom_inforce: m.total_eom_inforce,
    })
}

/// Extract block-month reported totals from marched ALM [`MonthlyBlockResult`]s (`month >= 1`).
pub fn reported_totals_from_block_results(
    scenario_id: usize,
    block_results: &HashMap<String, Vec<MonthlyBlockResult>>,
) -> Vec<ReportedBlockMonthTotals> {
    let mut block_ids: Vec<&String> = block_results.keys().collect();
    block_ids.sort();
    let mut out = Vec::new();
    for block_id in block_ids {
        for m in &block_results[block_id] {
            if let Some(rep) = reported_totals_for_month(scenario_id, block_id, m) {
                out.push(rep);
            }
        }
    }
    out
}

/// Reconcile a scenario's Phase-2 population observations against its [`MonthlyBlockResult`]s.
pub fn reconcile_alm_population(
    scenario_id: usize,
    observations: &[PolicyMonthPopulationObservation],
    block_results: &HashMap<String, Vec<MonthlyBlockResult>>,
    numerical_policy: &NumericalPolicy,
) -> Result<PopulationVerificationReport, String> {
    let reported = reported_totals_from_block_results(scenario_id, block_results);
    reconcile_population(observations, &reported, numerical_policy)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;

    use actuarial_math::annuity::{DeferredAnnuityTemplate, FixedAnnuityTemplate};
    use actuarial_math::common::reconcile_population;
    use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
    use actuarial_math::fixed::FixedProductTemplate;
    use actuarial_math::scenario::{GeneratedMonth, GeneratedScenario};
    use chrono::NaiveDate;
    use flexible_engine::{
        FlexibleAssumptions, PolicyOverrides, PolicyState, UniversalLifeProduct,
    };

    use super::*;
    use crate::alm::asset_model::SimpleAssetModel;
    use crate::alm::credited_rate::PriorMonthEarned;
    use crate::alm::scenario_runner::{ScenarioRunConfig, ScenarioRunner};
    use crate::alm::tests::test_mortality;
    use crate::alm::types::{
        AlmRunConfig, AssetPortfolio, BlockState, ContractState, EconomicScenario,
        MonthlyEconomicData, PolicyStateEntry,
    };
    use crate::alm::{
        AlmOrchestrator, AlmParallelConfig, AssetModel, BlockProduct, CreditedRateStrategy,
        DeferredAnnuityBlockProduct, FixedBlockProduct,
    };

    fn mk_entry(
        id: &str,
        pid: &str,
        pkey: &str,
        age: u32,
        av: f64,
        inforce: f64,
        contract: ContractState,
    ) -> PolicyStateEntry {
        let mut state = PolicyState::with_details(av, 100_000.0, age);
        state.inforce = inforce;
        PolicyStateEntry {
            policy_id: id.into(),
            product_id: pid.into(),
            product_key: pkey.into(),
            issue_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            state,
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 1_200.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract,
        }
    }

    fn mk_block(block_id: &str, policies: Vec<PolicyStateEntry>) -> BlockState {
        BlockState {
            block_id: block_id.into(),
            asset_portfolio: AssetPortfolio::new(500_000.0),
            policies,
            credited_rates: BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        }
    }

    fn mk_products() -> HashMap<String, Arc<BlockProduct>> {
        let ul = UniversalLifeProduct::new("UL_TEST", 40, 100_000.0, 1_200.0);
        let term = FixedBlockProduct {
            product_code: "TERM_1".into(),
            issue_age: 40,
            template: FixedProductTemplate::Term {
                term_years: 1,
                premium_term: None,
                is_decreasing: false,
            },
            characteristics: HashMap::new(),
            loan_utilization: 0.0,
        };
        let da = DeferredAnnuityBlockProduct::new(
            "MYGA".into(),
            55,
            DeferredAnnuityTemplate::Fixed(FixedAnnuityTemplate {
                product_code: "MYGA".into(),
                declared_rate: 0.04,
                gmir: 0.01,
                guarantee_years: 5,
                nonforfeiture_rate: 0.02,
                surrender_charge: vec![0.05],
                free_withdrawal_pct: 0.10,
            }),
            HashMap::new(),
        );
        HashMap::from([
            ("ul_k".into(), Arc::new(BlockProduct::UniversalLife(ul))),
            ("term_k".into(), Arc::new(BlockProduct::Fixed(term))),
            ("myga_k".into(), Arc::new(BlockProduct::DeferredAnnuity(da))),
        ])
    }

    fn mk_econ(months: u32) -> AlmRunConfig {
        let months_vec = (0..=months)
            .map(|m| MonthlyEconomicData {
                month: m,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: None,
                factor_values: None,
                derived: Vec::new(),
                equity_return: Some(0.0),
            })
            .collect();
        AlmRunConfig {
            projection_months: months,
            seed_credited_rate: 0.04,
            economic_scenario: EconomicScenario { months: months_vec },
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        }
    }

    fn mk_lapse() -> LapseTable {
        LapseTable::new_simple(
            vec![0.02; 50],
            LapseMetadata::new(
                "L".into(),
                "UL".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            50,
        )
        .unwrap()
    }

    #[test]
    fn multi_family_alm_run_reconciles_cleanly_including_term_expiry_and_fractional_survivors() {
        let mortality = test_mortality();
        let lapse = mk_lapse();
        let base_a = FlexibleAssumptions::new(&mortality, 0.04).with_lapse(&lapse);
        let products = mk_products();
        let assumptions: HashMap<String, FlexibleAssumptions<'_>> = products
            .keys()
            .map(|k| (k.clone(), base_a.clone()))
            .collect();

        let block = mk_block(
            "mixed",
            vec![
                mk_entry(
                    "P_UL_FRAC",
                    "UL_TEST",
                    "ul_k",
                    40,
                    2_000.0,
                    0.75,
                    ContractState::None,
                ),
                mk_entry(
                    "P_UL_NEG",
                    "UL_TEST",
                    "ul_k",
                    40,
                    -10.0,
                    1.0,
                    ContractState::None,
                ),
                mk_entry(
                    "P_TERM1",
                    "TERM_1",
                    "term_k",
                    40,
                    0.0,
                    0.85,
                    ContractState::None,
                ),
                mk_entry(
                    "P_MYGA",
                    "MYGA",
                    "myga_k",
                    55,
                    10_000.0,
                    1.0,
                    ContractState::None,
                ),
            ],
        );

        let asset_models: HashMap<String, Box<dyn AssetModel>> =
            HashMap::from([("mixed".into(), Box::new(SimpleAssetModel) as _)]);
        let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("mixed".into(), Box::new(PriorMonthEarned) as _)]);

        let orch = AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
            .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit);
        let result = orch.run(
            &mut [block],
            &mk_econ(12),
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );
        let report = result
            .population_verification
            .as_ref()
            .expect("population_verification populated");
        assert!(report.all_passed(), "{:?}", report.exceptions);

        assert!(result.population_observations.iter().any(|o| {
            o.policy_id == "P_UL_NEG"
                && o.month == 1
                && o.other_exit_kind == Some(OtherExitKind::LapseBeforeCycle)
        }));
        assert!(result.population_observations.iter().any(|o| {
            o.policy_id == "P_TERM1"
                && o.month == 12
                && o.other_exit_kind == Some(OtherExitKind::ContractExpired)
                && o.eom_active_contracts == 0
        }));
        assert!(result.population_observations.iter().any(|o| {
            o.policy_id == "P_UL_FRAC"
                && o.month == 12
                && o.is_anniversary
                && o.observed_eom_inforce < 1.0
                && o.eom_active_contracts == 1
        }));
    }

    #[test]
    fn sequential_and_rayon_parallel_population_verification_are_bit_identical() {
        let mortality = test_mortality();
        let lapse = mk_lapse();
        let base_a = FlexibleAssumptions::new(&mortality, 0.04).with_lapse(&lapse);
        let products = mk_products();
        let assumptions: HashMap<String, FlexibleAssumptions<'_>> = products
            .keys()
            .map(|k| (k.clone(), base_a.clone()))
            .collect();

        let mut policies = Vec::with_capacity(80);
        for i in 0..80usize {
            if i % 5 == 0 {
                policies.push(mk_entry(
                    &format!("TERM_{i:02}"),
                    "TERM_1",
                    "term_k",
                    40,
                    0.0,
                    0.8,
                    ContractState::None,
                ));
            } else if i % 7 == 0 {
                policies.push(mk_entry(
                    &format!("NEG_{i:02}"),
                    "UL_TEST",
                    "ul_k",
                    40,
                    -5.0,
                    1.0,
                    ContractState::None,
                ));
            } else {
                policies.push(mk_entry(
                    &format!("UL_{i:02}"),
                    "UL_TEST",
                    "ul_k",
                    40,
                    1_500.0,
                    0.65,
                    ContractState::None,
                ));
            }
        }
        let mk_blocks = || vec![mk_block("big_blk", policies.clone())];
        let asset_models: HashMap<String, Box<dyn AssetModel>> =
            HashMap::from([("big_blk".into(), Box::new(SimpleAssetModel) as _)]);
        let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("big_blk".into(), Box::new(PriorMonthEarned) as _)]);
        let cfg = mk_econ(3);

        let seq_orch = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        )
        .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit);
        let par_orch = AlmOrchestrator::with_parallel_config(
            products,
            AlmParallelConfig {
                block_parallel_threshold: 1,
                policy_parallel_threshold: 1,
            },
        )
        .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit);

        let seq_res = seq_orch.run(
            &mut mk_blocks(),
            &cfg,
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );
        let par_res = par_orch.run(
            &mut mk_blocks(),
            &cfg,
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );

        assert_eq!(
            seq_res.population_observations.len(),
            par_res.population_observations.len()
        );
        for (a, b) in seq_res
            .population_observations
            .iter()
            .zip(par_res.population_observations.iter())
        {
            assert_eq!(a.policy_id, b.policy_id);
            assert_eq!(a.month, b.month);
            assert_eq!(a.bom_inforce.to_bits(), b.bom_inforce.to_bits());
            assert_eq!(
                a.observed_eom_inforce.to_bits(),
                b.observed_eom_inforce.to_bits()
            );
            assert_eq!(a.mortality_rate.to_bits(), b.mortality_rate.to_bits());
            assert_eq!(a.lapse_rate.to_bits(), b.lapse_rate.to_bits());
            assert_eq!(a.other_exits.to_bits(), b.other_exits.to_bits());
        }
        assert_eq!(
            seq_res.population_verification,
            par_res.population_verification
        );
        assert!(
            seq_res
                .population_verification
                .as_ref()
                .unwrap()
                .all_passed()
        );
    }

    #[test]
    fn multi_scenario_population_tagged_with_distinct_scenario_ids() {
        let mortality = test_mortality();
        let base_a = FlexibleAssumptions::new(&mortality, 0.04);
        let products = mk_products();
        let assumptions: HashMap<String, FlexibleAssumptions<'_>> = products
            .keys()
            .map(|k| (k.clone(), base_a.clone()))
            .collect();
        let block = mk_block(
            "blk",
            vec![mk_entry(
                "UL_1",
                "UL_TEST",
                "ul_k",
                40,
                1_500.0,
                1.0,
                ContractState::None,
            )],
        );
        let asset_models: HashMap<String, Box<dyn AssetModel>> =
            HashMap::from([("blk".into(), Box::new(SimpleAssetModel) as _)]);
        let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("blk".into(), Box::new(PriorMonthEarned) as _)]);

        let mk_scen = |scenario_index: u32| GeneratedScenario {
            scenario_index,
            months: (0..=2)
                .map(|m| GeneratedMonth {
                    month: m,
                    risk_free_rate: 0.04,
                    credit_spread: 0.01,
                    yield_curve: vec![(12, 0.04)],
                    equity_return: None,
                    asset_class_returns: None,
                    factor_values: [0.02, 0.01, 0.005],
                    derived: Vec::new(),
                })
                .collect(),
        };
        let scenarios = vec![mk_scen(0), mk_scen(1)];
        let s_cfg = ScenarioRunConfig {
            projection_months: 2,
            seed_credited_rate: 0.04,
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        };
        let orch = AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential())
            .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit);
        let out = ScenarioRunner::run(
            &scenarios,
            &s_cfg,
            &[block],
            &orch,
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );
        assert_eq!(out.scenario_results.len(), 2);

        let mut all_obs = Vec::new();
        let mut all_rep = Vec::new();
        for (sid, alm_res) in &out.scenario_results {
            assert!(
                alm_res
                    .population_verification
                    .as_ref()
                    .unwrap()
                    .all_passed()
            );
            assert!(
                alm_res
                    .population_observations
                    .iter()
                    .all(|o| o.scenario_id == *sid as usize)
            );
            all_obs.extend(alm_res.population_observations.iter().cloned());
            all_rep.extend(reported_totals_from_block_results(
                *sid as usize,
                &alm_res.block_results,
            ));
        }

        let combined =
            reconcile_population(&all_obs, &all_rep, &NumericalPolicy::default_policy()).unwrap();
        assert!(combined.all_passed(), "{:?}", combined.exceptions);
        assert_eq!(combined.scenarios.len(), 2);
    }

    #[test]
    fn inline_population_cursor_safety_parity_abort_and_audit_retention() {
        use actuarial_math::common::{FamilyReconciliationMode, ReconciliationMode};
        let p0 = mk_entry(
            "P0",
            "UL_TEST",
            "ul_k",
            40,
            2_000.0,
            0.8,
            ContractState::None,
        );
        let p1 = mk_entry(
            "P1",
            "UL_TEST",
            "ul_k",
            40,
            2_000.0,
            0.9,
            ContractState::None,
        );
        let p2 = mk_entry(
            "P2",
            "UL_TEST",
            "ul_k",
            40,
            2_000.0,
            1.0,
            ContractState::None,
        );
        // Duplicate init fails loudly.
        assert!(PopulationCursorSet::init(0, "blk", &[p0.clone(), p0.clone()]).is_err());
        let cs = PopulationCursorSet::init(0, "blk", &[p0.clone(), p1.clone()]).unwrap();
        assert!(cs.validate(0, "blk", &[p0.clone(), p1.clone()]).is_ok());
        assert!(cs.validate(1, "blk", &[p0.clone(), p1.clone()]).is_err()); // scenario mismatch
        assert!(cs.validate(0, "other", &[p0.clone(), p1.clone()]).is_err()); // block mismatch
        assert!(cs.validate(0, "blk", std::slice::from_ref(&p0)).is_err()); // length mismatch
        assert!(cs.validate(0, "blk", &[p1.clone(), p0.clone()]).is_err()); // equal-length reorder
        assert!(cs.validate(0, "blk", &[p0.clone(), p2.clone()]).is_err()); // equal-length replacement
        assert!(cs.validate(0, "blk", &[p0.clone(), p0.clone()]).is_err()); // duplicate
        let cs3 =
            PopulationCursorSet::init(0, "blk", &[p0.clone(), p1.clone(), p2.clone()]).unwrap();
        assert!(
            cs3.validate(0, "blk", &[p0.clone(), p0.clone(), p2.clone()])
                .is_err()
        ); // duplicate in middle
        let p3 = mk_entry(
            "P3",
            "UL_TEST",
            "ul_k",
            40,
            2_000.0,
            1.0,
            ContractState::None,
        );
        assert!(
            cs3.validate(0, "blk", &[p0.clone(), p3, p2.clone()])
                .is_err()
        ); // equal-length replacement in middle
        let heap = cs.heap_bytes_estimate();
        assert!(
            heap >= std::mem::size_of::<PopulationCursorSet>()
                + 2 * std::mem::size_of::<PopulationCursorEntry>()
                + 7
        );

        // End-to-end seq/par inline parity + zero/partial/complete audit retention + FullAudit comparison.
        let mortality = test_mortality();
        let lapse = mk_lapse();
        let base_a = FlexibleAssumptions::new(&mortality, 0.04).with_lapse(&lapse);
        let products = mk_products();
        let assumptions: HashMap<String, FlexibleAssumptions<'_>> = products
            .keys()
            .map(|k| (k.clone(), base_a.clone()))
            .collect();
        let mut policies = Vec::with_capacity(80);
        for i in 0..80usize {
            policies.push(mk_entry(
                &format!("P_{i:02}"),
                if i % 5 == 0 { "TERM_1" } else { "UL_TEST" },
                if i % 5 == 0 { "term_k" } else { "ul_k" },
                40,
                if i % 7 == 0 { -5.0 } else { 1_500.0 },
                0.75,
                ContractState::None,
            ));
        }
        let mk_blocks = || vec![mk_block("b", policies.clone())];
        let assets: HashMap<String, Box<dyn AssetModel>> =
            HashMap::from([("b".into(), Box::new(SimpleAssetModel) as _)]);
        let strats: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("b".into(), Box::new(PriorMonthEarned) as _)]);
        let cfg = mk_econ(3);
        let par_cfg = AlmParallelConfig {
            block_parallel_threshold: 1,
            policy_parallel_threshold: 1,
        };
        let fa_orch = AlmOrchestrator::with_parallel_config(products.clone(), par_cfg.clone())
            .with_reconciliation_mode(ReconciliationMode::FullAudit);
        let seq_orch = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        );
        let par_orch = AlmOrchestrator::with_parallel_config(products.clone(), par_cfg.clone());
        let mut part_orch =
            AlmOrchestrator::with_parallel_config(products.clone(), par_cfg.clone());
        part_orch.audit_policy_ids = HashSet::from(["P_01".into(), "P_02".into()]);
        let mut full_sel = AlmOrchestrator::with_parallel_config(products.clone(), par_cfg);
        full_sel.audit_policy_ids = policies.iter().map(|p| p.policy_id.clone()).collect();

        let rf = fa_orch.run(
            &mut mk_blocks(),
            &cfg,
            &assets,
            &strats,
            &assumptions,
            None,
            None,
        );
        let rs = seq_orch.run(
            &mut mk_blocks(),
            &cfg,
            &assets,
            &strats,
            &assumptions,
            None,
            None,
        );
        let rp = par_orch.run(
            &mut mk_blocks(),
            &cfg,
            &assets,
            &strats,
            &assumptions,
            None,
            None,
        );
        let rpart = part_orch.run(
            &mut mk_blocks(),
            &cfg,
            &assets,
            &strats,
            &assumptions,
            None,
            None,
        );
        let rsel = full_sel.run(
            &mut mk_blocks(),
            &cfg,
            &assets,
            &strats,
            &assumptions,
            None,
            None,
        );

        let vf = rf.population_verification.as_ref().unwrap();
        let vs = rs.population_verification.as_ref().unwrap();
        let vp = rp.population_verification.as_ref().unwrap();
        assert_eq!(
            serde_json::to_string(vs).unwrap(),
            serde_json::to_string(vp).unwrap()
        );
        assert!(
            vs.all_passed()
                && vs.cohort_bias.percentiles_omitted
                && !vf.cohort_bias.percentiles_omitted
        );
        assert_eq!(
            vs.portfolio.policy_month_count,
            vf.portfolio.policy_month_count
        );
        assert_eq!(vs.portfolio.exception_count, vf.portfolio.exception_count);
        assert_eq!(vs.total_exception_count, vf.total_exception_count);
        assert_eq!(
            vs.cohort_bias.worst_record_id,
            vf.cohort_bias.worst_record_id
        );
        // Reversed policy input order under InlineInvariants must keep identical worst_record_id.
        let mut rev_policies = policies.clone();
        rev_policies.reverse();
        let mut rev_blocks = vec![mk_block("b", rev_policies)];
        let r_rev = par_orch.run(
            &mut rev_blocks,
            &cfg,
            &assets,
            &strats,
            &assumptions,
            None,
            None,
        );
        let v_rev = r_rev.population_verification.as_ref().unwrap();
        assert_eq!(
            v_rev.cohort_bias.worst_record_id,
            vf.cohort_bias.worst_record_id
        );
        assert!((vs.portfolio.observed_eom_sum - vf.portfolio.observed_eom_sum).abs() <= 1e-9);
        assert_eq!(
            rs.assurance_timing.population.mode,
            Some(FamilyReconciliationMode::inline())
        );
        assert_eq!(
            rs.assurance_timing.population.evaluated[0].count,
            rf.population_observations.len() as u64
        );
        assert_eq!(rs.assurance_timing.population.retained[0].count, 0);
        assert!(rs.population_observations.is_empty());
        assert!(
            rpart
                .population_observations
                .iter()
                .all(|o| o.policy_id == "P_01" || o.policy_id == "P_02")
        );
        assert!(!rpart.population_observations.is_empty());
        assert_eq!(
            rpart.assurance_timing.population.retained[0].count as usize,
            rpart.population_observations.len()
        );
        assert_eq!(
            rsel.population_observations.len(),
            rf.population_observations.len()
        );
        assert_eq!(
            rs.assurance_timing.contract_value.mode,
            Some(FamilyReconciliationMode::inline())
        );

        // Missing asset model post-Phase-2 abort must fail closed for inline population.
        let abort_orch =
            AlmOrchestrator::with_parallel_config(products, AlmParallelConfig::sequential());
        abort_orch.begin_scenario_run();
        let st = abort_orch.scenario_state();
        let empty_assets: HashMap<String, Box<dyn AssetModel>> = HashMap::new();
        let mut ab = mk_blocks();
        let dc = crate::diagnostics::DiagnosticCollector::new();
        let out = abort_orch.run_block_month_step_outer(
            &mut ab[0],
            1,
            &cfg,
            &empty_assets,
            &strats,
            &assumptions,
            &dc,
            &abort_orch.event_dispatcher,
        );
        assert!(out.is_none());
        assert!(st.is_tainted(crate::alm::run_state::AlmEvidence::InlinePopulation));
        assert!(
            st.inline_population_error
                .lock()
                .unwrap()
                .as_deref()
                .is_some_and(|m| m.contains("missing asset model"))
        );
        assert!(
            dc.snapshot()
                .iter()
                .any(|d| d.message.contains("No asset model for block"))
        );
    }
}
