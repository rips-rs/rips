//! Pure functions for applying reinsurance treaties to gross cash flows.
//!
//! [`apply_policy_month`] is the single source of truth for both `Coinsurance`
//! and `Yrt` treaty math (`spec/reinsurance-engine-wiring` REQ-101..103).
//! Legacy slice adapters [`apply_treaty`], [`apply_coinsurance`], and
//! [`apply_yrt`] delegate directly to [`apply_policy_month`].

use std::collections::{BTreeMap, HashMap};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::ActuarialError;
use crate::product::{CashFlowCategory, CashFlowDirection, CashFlowItem, PeriodCashFlows};

use super::treaty::{CoinsuranceTreaty, Treaty, YrtTreaty};

/// Zero-allocation per-policy-month inputs for [`apply_policy_month`].
///
/// Unit quantities (`death_benefit_unit`, `reserve_or_av_unit`) are unweighted
/// per-policy values so YRT retention is always evaluated per policy before
/// scaling YRT premium by `bom_inforce` (`REQ-103`). Cash-flow fields
/// (`first_year_premium`, `renewal_premium`, `death_claims`, `surrender_benefits`,
/// `maturity_benefit`) are already in-force-weighted period flows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PolicyMonthReinsuranceInput {
    pub projection_date: NaiveDate,
    pub attained_age: u32,
    pub bom_inforce: f64,
    pub death_benefit_unit: f64,
    pub reserve_or_av_unit: f64,
    pub first_year_premium: f64,
    pub renewal_premium: f64,
    pub death_claims: f64,
    pub surrender_benefits: f64,
    pub maturity_benefit: f64,
    pub monthly: bool,
}

/// Ceded cash flows produced for one policy-month (or aggregated across policies).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct CededMonthFlows {
    pub ceded_premium: f64,
    pub yrt_premium: f64,
    pub ceding_commission: f64,
    pub ceded_death_claim: f64,
    pub ceded_surrender: f64,
    pub ceded_maturity_benefit: f64,
}

impl CededMonthFlows {
    /// Net cash flow into the cedant's general account (`recoveries + commission - premiums`).
    pub fn net_ceded_cash_flow(&self) -> f64 {
        self.ceded_death_claim
            + self.ceded_surrender
            + self.ceded_maturity_benefit
            + self.ceding_commission
            - self.ceded_premium
            - self.yrt_premium
    }

    /// Accumulate another policy's ceded flows into `self`.
    pub fn add_assign(&mut self, other: Self) {
        self.ceded_premium += other.ceded_premium;
        self.yrt_premium += other.yrt_premium;
        self.ceding_commission += other.ceding_commission;
        self.ceded_death_claim += other.ceded_death_claim;
        self.ceded_surrender += other.ceded_surrender;
        self.ceded_maturity_benefit += other.ceded_maturity_benefit;
    }

    /// Whether every ceded cash flow field is zero (within floating-point noise).
    pub fn is_zero(&self) -> bool {
        self.ceded_premium.abs() <= 1e-10
            && self.yrt_premium.abs() <= 1e-10
            && self.ceding_commission.abs() <= 1e-10
            && self.ceded_death_claim.abs() <= 1e-10
            && self.ceded_surrender.abs() <= 1e-10
            && self.ceded_maturity_benefit.abs() <= 1e-10
    }
}

/// Per-treaty ceded cash flows recorded on one block-month.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MonthlyTreatyReinsurance {
    pub treaty_id: String,
    /// `"coinsurance"` or `"yrt"`.
    pub treaty_kind: String,
    pub flows: CededMonthFlows,
    /// Month-0 coinsurance opening consideration (`Outgo` on `00519000`) when a
    /// seasoned in-force block opens with `reserve_credit_0 > 0`. Zero on `month > 0`.
    #[serde(default)]
    pub initial_consideration: f64,
    /// Month-0 coinsurance initial ceding commission (`Income` on `00419042`). Zero on `month > 0`.
    #[serde(default)]
    pub initial_commission: f64,
}

impl MonthlyTreatyReinsurance {
    /// Total net cash flow for this treaty-month (including Month-0 opening transfer).
    pub fn net_cash_flow(&self) -> f64 {
        self.flows.net_ceded_cash_flow() + self.initial_commission - self.initial_consideration
    }
}

/// Per-block reinsurance attribution recorded on `MonthlyBlockResult.reinsurance`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MonthlyBlockReinsurance {
    /// Per-treaty ceded flows keyed by `treaty_id` in deterministic `BTreeMap` order.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_treaty: BTreeMap<String, MonthlyTreatyReinsurance>,
    /// Coinsurance ceded reserve credit per valuation basis (`net_reserve = gross - credit`).
    /// Always `0.0` for YRT treaties in v1 (`yrt_reserve_credit_policy = "none_v1"`).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub reserve_credit: HashMap<String, f64>,
    /// Total net ceded cash flow added to `BlockCashFlows.net_cash_flow` / `AssetPortfolio` this month.
    pub net_ceded_cash_flow: f64,
}

/// Single-scenario cumulative end-of-run per-block reinsurance summary surfaced
/// on `AlmRunResult`, per-scenario `ScenarioSummary`, per-scenario entries in
/// `{run_id}_scenarios.json`, and single-projection `RunManifest.reinsurance.blocks`.
///
/// Multi-scenario sweeps aggregate per-scenario instances via
/// [`aggregate_multi_scenario_reinsurance`] into [`MultiScenarioBlockReinsuranceSummary`]
/// so closing reserve credits (balance-sheet stocks) are never summed across scenarios
/// (`#628` PR 1C, `#636` REI-03).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BlockReinsuranceSummary {
    pub total_ceded_premium: f64,
    pub total_yrt_premium: f64,
    pub total_ceding_commission: f64,
    pub total_ceded_death_claims: f64,
    pub total_ceded_surrenders: f64,
    pub total_ceded_maturity_benefits: f64,
    pub total_initial_consideration: f64,
    pub total_initial_commission: f64,
    pub total_net_ceded_cash_flow: f64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ending_reserve_credit: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_treaties: Vec<String>,
    pub active_months: u32,
}

impl BlockReinsuranceSummary {
    /// Fold one month's [`MonthlyBlockReinsurance`] into this single-scenario summary.
    pub fn record_month(&mut self, monthly: &MonthlyBlockReinsurance) {
        self.active_months += 1;
        self.total_net_ceded_cash_flow += monthly.net_ceded_cash_flow;
        for (tid, tr) in &monthly.by_treaty {
            self.total_ceded_premium += tr.flows.ceded_premium;
            self.total_yrt_premium += tr.flows.yrt_premium;
            self.total_ceding_commission += tr.flows.ceding_commission;
            self.total_ceded_death_claims += tr.flows.ceded_death_claim;
            self.total_ceded_surrenders += tr.flows.ceded_surrender;
            self.total_ceded_maturity_benefits += tr.flows.ceded_maturity_benefit;
            self.total_initial_consideration += tr.initial_consideration;
            self.total_initial_commission += tr.initial_commission;
            if !self.active_treaties.iter().any(|existing| existing == tid) {
                self.active_treaties.push(tid.clone());
            }
        }
        self.active_treaties.sort();
        self.ending_reserve_credit.clear();
        for (basis, &val) in &monthly.reserve_credit {
            self.ending_reserve_credit.insert(basis.clone(), val);
        }
    }
}

/// Scenario-weighted expected per-scenario ceded cash flows and closing reserve
/// credits for a block across an outer scenario fan (`#628` PR 1C, `#636` REI-03).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExpectedBlockReinsuranceSummary {
    pub ceded_premium: f64,
    pub yrt_premium: f64,
    pub ceding_commission: f64,
    pub ceded_death_claims: f64,
    pub ceded_surrenders: f64,
    pub ceded_maturity_benefits: f64,
    pub initial_consideration: f64,
    pub initial_commission: f64,
    pub net_ceded_cash_flow: f64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ending_reserve_credit: BTreeMap<String, f64>,
}

/// Distribution statistics (`mean`, `min`, `max`, `cte70`, `cte95`) across outer
/// scenarios for key reinsurance financial outcomes (`#628` PR 1C, `#636` REI-03).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BlockReinsuranceDistributions {
    pub ceded_premium: crate::common::ScenarioMetricDistribution,
    pub net_ceded_cash_flow: crate::common::ScenarioMetricDistribution,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ending_reserve_credit: BTreeMap<String, crate::common::ScenarioMetricDistribution>,
}

/// Operational execution counters across an outer scenario sweep (`#636` REI-03).
/// Intentionally excludes summed balance-sheet stocks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReinsuranceExecutionTotals {
    pub scenarios_executed: usize,
    pub scenarios_with_block: usize,
    pub total_active_months: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_treaties: Vec<String>,
}

/// Disambiguated multi-scenario per-block reinsurance summary (`#628` PR 1C, `#636` REI-03).
///
/// Separates scenario weighting, expected financial outcomes, cross-scenario
/// distributions, and operational execution totals so repeating an identical
/// scenario $N$ times preserves $1\times$ expected ending reserve credit while
/// recording `scenarios_executed == N`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultiScenarioBlockReinsuranceSummary {
    pub scenario_weighting: crate::common::ScenarioWeightingSummary,
    pub expected: ExpectedBlockReinsuranceSummary,
    pub distribution: BlockReinsuranceDistributions,
    pub execution_totals: ReinsuranceExecutionTotals,
}

/// Aggregate per-scenario [`BlockReinsuranceSummary`] maps across an outer
/// scenario sweep of `num_scenarios` scenarios (`#628` PR 1C, `#636` REI-03).
pub fn aggregate_multi_scenario_reinsurance<'a, I>(
    num_scenarios: usize,
    per_scenario_maps: I,
) -> BTreeMap<String, MultiScenarioBlockReinsuranceSummary>
where
    I: IntoIterator<Item = &'a BTreeMap<String, BlockReinsuranceSummary>>,
{
    use crate::common::manifest::equal_weight_mean;
    use crate::common::{ScenarioMetricDistribution, ScenarioWeightingSummary};
    use std::collections::BTreeSet;

    let maps: Vec<&BTreeMap<String, BlockReinsuranceSummary>> =
        per_scenario_maps.into_iter().collect();
    let n = num_scenarios.max(maps.len());
    if n == 0 || maps.is_empty() {
        return BTreeMap::new();
    }
    let block_ids: BTreeSet<&String> = maps.iter().flat_map(|m| m.keys()).collect();
    if block_ids.is_empty() {
        return BTreeMap::new();
    }

    let weighting = ScenarioWeightingSummary::equal_weight(n);
    let mut out = BTreeMap::new();

    for block_id in block_ids {
        let mut ceded_premium = Vec::with_capacity(n);
        let mut yrt_premium = Vec::with_capacity(n);
        let mut ceding_commission = Vec::with_capacity(n);
        let mut ceded_death_claims = Vec::with_capacity(n);
        let mut ceded_surrenders = Vec::with_capacity(n);
        let mut ceded_maturity_benefits = Vec::with_capacity(n);
        let mut initial_consideration = Vec::with_capacity(n);
        let mut initial_commission = Vec::with_capacity(n);
        let mut net_ceded_cash_flow = Vec::with_capacity(n);
        let mut scenarios_with_block = 0usize;
        let mut total_active_months = 0u64;
        let mut treaties = BTreeSet::new();
        let mut credit_bases = BTreeSet::new();

        for i in 0..n {
            if let Some(blk) = maps.get(i).and_then(|m| m.get(block_id)) {
                scenarios_with_block += 1;
                total_active_months += u64::from(blk.active_months);
                ceded_premium.push(blk.total_ceded_premium);
                yrt_premium.push(blk.total_yrt_premium);
                ceding_commission.push(blk.total_ceding_commission);
                ceded_death_claims.push(blk.total_ceded_death_claims);
                ceded_surrenders.push(blk.total_ceded_surrenders);
                ceded_maturity_benefits.push(blk.total_ceded_maturity_benefits);
                initial_consideration.push(blk.total_initial_consideration);
                initial_commission.push(blk.total_initial_commission);
                net_ceded_cash_flow.push(blk.total_net_ceded_cash_flow);
                for t in &blk.active_treaties {
                    treaties.insert(t.clone());
                }
                for basis in blk.ending_reserve_credit.keys() {
                    credit_bases.insert(basis.clone());
                }
            } else {
                ceded_premium.push(0.0);
                yrt_premium.push(0.0);
                ceding_commission.push(0.0);
                ceded_death_claims.push(0.0);
                ceded_surrenders.push(0.0);
                ceded_maturity_benefits.push(0.0);
                initial_consideration.push(0.0);
                initial_commission.push(0.0);
                net_ceded_cash_flow.push(0.0);
            }
        }

        let mut expected_ending_credit = BTreeMap::new();
        let mut dist_ending_credit = BTreeMap::new();
        for basis in credit_bases {
            let mut samples = Vec::with_capacity(n);
            for i in 0..n {
                let val = maps
                    .get(i)
                    .and_then(|m| m.get(block_id))
                    .and_then(|b| b.ending_reserve_credit.get(&basis))
                    .copied()
                    .unwrap_or(0.0);
                samples.push(val);
            }
            expected_ending_credit.insert(basis.clone(), equal_weight_mean(&samples));
            dist_ending_credit.insert(basis, ScenarioMetricDistribution::from_samples(&samples));
        }

        out.insert(
            block_id.clone(),
            MultiScenarioBlockReinsuranceSummary {
                scenario_weighting: weighting.clone(),
                expected: ExpectedBlockReinsuranceSummary {
                    ceded_premium: equal_weight_mean(&ceded_premium),
                    yrt_premium: equal_weight_mean(&yrt_premium),
                    ceding_commission: equal_weight_mean(&ceding_commission),
                    ceded_death_claims: equal_weight_mean(&ceded_death_claims),
                    ceded_surrenders: equal_weight_mean(&ceded_surrenders),
                    ceded_maturity_benefits: equal_weight_mean(&ceded_maturity_benefits),
                    initial_consideration: equal_weight_mean(&initial_consideration),
                    initial_commission: equal_weight_mean(&initial_commission),
                    net_ceded_cash_flow: equal_weight_mean(&net_ceded_cash_flow),
                    ending_reserve_credit: expected_ending_credit,
                },
                distribution: BlockReinsuranceDistributions {
                    ceded_premium: ScenarioMetricDistribution::from_samples(&ceded_premium),
                    net_ceded_cash_flow: ScenarioMetricDistribution::from_samples(
                        &net_ceded_cash_flow,
                    ),
                    ending_reserve_credit: dist_ending_credit,
                },
                execution_totals: ReinsuranceExecutionTotals {
                    scenarios_executed: n,
                    scenarios_with_block,
                    total_active_months,
                    active_treaties: treaties.into_iter().collect(),
                },
            },
        );
    }

    out
}

/// Canonical single-source treaty math for one policy-month (`REQ-101..103`).
///
/// Validates finite inputs and treaty rates, evaluates retention on unweighted
/// unit NAAR before scaling YRT premium by `bom_inforce`, and uses an explicit
/// `match` on `commission_rate` with zero silent defaults.
pub fn apply_policy_month(
    treaty: &Treaty,
    input: &PolicyMonthReinsuranceInput,
) -> Result<CededMonthFlows, ActuarialError> {
    for (name, val) in [
        ("bom_inforce", input.bom_inforce),
        ("death_benefit_unit", input.death_benefit_unit),
        ("reserve_or_av_unit", input.reserve_or_av_unit),
        ("first_year_premium", input.first_year_premium),
        ("renewal_premium", input.renewal_premium),
        ("death_claims", input.death_claims),
        ("surrender_benefits", input.surrender_benefits),
        ("maturity_benefit", input.maturity_benefit),
    ] {
        if !val.is_finite() {
            return Err(ActuarialError::Validation(format!(
                "treaty '{}': non-finite input {name} ({val})",
                treaty.id()
            )));
        }
    }

    if !treaty.is_active_on(input.projection_date) {
        return Ok(CededMonthFlows::default());
    }

    match treaty {
        Treaty::Coinsurance(c) => {
            if !c.ceded_percentage.is_finite() || !(0.0..=1.0).contains(&c.ceded_percentage) {
                return Err(ActuarialError::Validation(format!(
                    "coinsurance treaty '{}': invalid ceded_percentage ({})",
                    c.treaty_id, c.ceded_percentage
                )));
            }
            let pct = c.ceded_percentage;
            if pct == 0.0 {
                return Ok(CededMonthFlows::default());
            }
            let gross_premium = input.first_year_premium + input.renewal_premium;
            let ceded_premium = gross_premium * pct;
            let ceding_commission = match c.commission_rate {
                Some(comm_rate) => {
                    if !comm_rate.is_finite() || !(0.0..=1.0).contains(&comm_rate) {
                        return Err(ActuarialError::Validation(format!(
                            "coinsurance treaty '{}': invalid commission_rate ({comm_rate})",
                            c.treaty_id
                        )));
                    }
                    ceded_premium * comm_rate
                }
                None => 0.0,
            };
            Ok(CededMonthFlows {
                ceded_premium,
                yrt_premium: 0.0,
                ceding_commission,
                ceded_death_claim: input.death_claims * pct,
                ceded_surrender: input.surrender_benefits * pct,
                ceded_maturity_benefit: input.maturity_benefit * pct,
            })
        }
        Treaty::Yrt(y) => {
            if !y.retention.is_finite() || y.retention < 0.0 {
                return Err(ActuarialError::Validation(format!(
                    "YRT treaty '{}': invalid retention ({})",
                    y.treaty_id, y.retention
                )));
            }
            if input.bom_inforce <= 0.0 {
                return Ok(CededMonthFlows::default());
            }
            let naar_unit = (input.death_benefit_unit - input.reserve_or_av_unit).max(0.0);
            let ceded_aar_unit = (naar_unit - y.retention).max(0.0);
            if ceded_aar_unit < 1e-10 {
                return Ok(CededMonthFlows::default());
            }

            let annual_yrt_rate = y.rate_at_age(input.attained_age).ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "YRT treaty '{}': attained age {} outside rate table range ({}..{})",
                    y.treaty_id,
                    input.attained_age,
                    y.min_age,
                    y.min_age.saturating_add(y.yrt_rates.len() as u32)
                ))
            })?;
            if !annual_yrt_rate.is_finite() || annual_yrt_rate < 0.0 {
                return Err(ActuarialError::Validation(format!(
                    "YRT treaty '{}': invalid rate ({annual_yrt_rate}) at attained age {}",
                    y.treaty_id, input.attained_age
                )));
            }
            let period_rate = if input.monthly {
                annual_yrt_rate / 12.0
            } else {
                annual_yrt_rate
            };
            let yrt_premium = ceded_aar_unit * period_rate * input.bom_inforce;
            let ceded_death_claim = if input.death_claims.abs() > 1e-10 && naar_unit > 1e-10 {
                input.death_claims * (ceded_aar_unit / naar_unit)
            } else {
                0.0
            };
            Ok(CededMonthFlows {
                ceded_premium: 0.0,
                yrt_premium,
                ceding_commission: 0.0,
                ceded_death_claim,
                ceded_surrender: 0.0,
                ceded_maturity_benefit: 0.0,
            })
        }
    }
}

/// Context data needed for [`apply_treaty`] / [`apply_yrt`] `PeriodCashFlows` adapters.
///
/// For coinsurance, only the gross cash flows are needed. For YRT,
/// the death benefit and reserve/account value schedules are required
/// to compute the Net Amount at Risk.
#[derive(Debug, Clone, Default)]
pub struct TreatyContext {
    /// Issue age of the insured.
    pub issue_age: u32,
    /// Death benefit per period (indexed by period_number - 1).
    pub death_benefit_by_period: Vec<f64>,
    /// Reserve or account value per period (indexed by period_number - 1).
    pub reserve_or_av_by_period: Vec<f64>,
    /// Whether periods are monthly (true) or annual (false).
    pub monthly: bool,
}

/// Apply a treaty to gross cash flows, returning the ceded cash flows.
pub fn apply_treaty(
    gross: &[PeriodCashFlows],
    treaty: &Treaty,
    context: &TreatyContext,
) -> Result<Vec<PeriodCashFlows>, ActuarialError> {
    match treaty {
        Treaty::Coinsurance(t) => Ok(apply_coinsurance(gross, t)),
        Treaty::Yrt(t) => apply_yrt(gross, t, context),
    }
}

/// Apply coinsurance to a `PeriodCashFlows` stream by delegating to [`apply_policy_month`].
///
/// Recognizes `PremiumReceived`, `Custom("first_year_premium")`, and
/// `Custom("renewal_premium")` as gross premiums, plus `DeathClaim`,
/// `SurrenderBenefit`, `MaturityBenefit`, and `ReserveChange` (ceded as
/// `CEDED_RESERVE_CHANGE` Income per SSAP No. 61R ¶37).
pub fn apply_coinsurance(
    gross: &[PeriodCashFlows],
    treaty: &CoinsuranceTreaty,
) -> Vec<PeriodCashFlows> {
    let wrapped = Treaty::Coinsurance(treaty.clone());
    let pct = treaty.ceded_percentage;

    gross
        .iter()
        .map(|period| {
            let mut ceded = PeriodCashFlows::new(period.period_number, period.projection_date);
            if !treaty.is_active_on(period.projection_date) {
                return ceded;
            }

            let mut first_year_premium = 0.0;
            let mut renewal_premium = 0.0;
            let mut death_claims = 0.0;
            let mut surrender_benefits = 0.0;
            let mut maturity_benefit = 0.0;
            let mut reserve_changes = Vec::new();

            for item in &period.items {
                match &item.category {
                    CashFlowCategory::PremiumReceived => first_year_premium += item.amount,
                    CashFlowCategory::Custom(s) if s == "first_year_premium" => {
                        first_year_premium += item.amount;
                    }
                    CashFlowCategory::Custom(s) if s == "renewal_premium" => {
                        renewal_premium += item.amount;
                    }
                    CashFlowCategory::DeathClaim => death_claims += item.amount,
                    CashFlowCategory::SurrenderBenefit => surrender_benefits += item.amount,
                    CashFlowCategory::MaturityBenefit => maturity_benefit += item.amount,
                    CashFlowCategory::ReserveChange => reserve_changes.push(item.amount),
                    CashFlowCategory::RealizedCapitalGainLoss | CashFlowCategory::Custom(_) => {}
                }
            }

            let input = PolicyMonthReinsuranceInput {
                projection_date: period.projection_date,
                attained_age: 0,
                bom_inforce: 1.0,
                death_benefit_unit: 0.0,
                reserve_or_av_unit: 0.0,
                first_year_premium,
                renewal_premium,
                death_claims,
                surrender_benefits,
                maturity_benefit,
                monthly: true,
            };

            if let Ok(flows) = apply_policy_month(&wrapped, &input) {
                if flows.ceded_premium.abs() > 1e-10 {
                    ceded.items.push(CashFlowItem::with_direction(
                        CashFlowCategory::Custom("ceded_premium".into()),
                        flows.ceded_premium,
                        CashFlowDirection::Outgo,
                    ));
                }
                if flows.ceded_death_claim.abs() > 1e-10 {
                    ceded.items.push(CashFlowItem::with_direction(
                        CashFlowCategory::Custom("ceded_death_claim".into()),
                        flows.ceded_death_claim,
                        CashFlowDirection::Income,
                    ));
                }
                if flows.ceded_surrender.abs() > 1e-10 {
                    ceded.items.push(CashFlowItem::with_direction(
                        CashFlowCategory::Custom("ceded_surrender".into()),
                        flows.ceded_surrender,
                        CashFlowDirection::Income,
                    ));
                }
                if flows.ceded_maturity_benefit.abs() > 1e-10 {
                    ceded.items.push(CashFlowItem::with_direction(
                        CashFlowCategory::Custom("ceded_maturity_benefit".into()),
                        flows.ceded_maturity_benefit,
                        CashFlowDirection::Income,
                    ));
                }
                for rc in reserve_changes {
                    let amt = rc * pct;
                    if amt.abs() > 1e-10 {
                        ceded.items.push(CashFlowItem::with_direction(
                            CashFlowCategory::Custom(CashFlowCategory::CEDED_RESERVE_CHANGE.into()),
                            amt,
                            CashFlowDirection::Income,
                        ));
                    }
                }
                if flows.ceding_commission.abs() > 1e-10 {
                    ceded.items.push(CashFlowItem::with_direction(
                        CashFlowCategory::Custom("ceding_commission".into()),
                        flows.ceding_commission,
                        CashFlowDirection::Income,
                    ));
                }
            }
            ceded
        })
        .collect()
}

/// Apply YRT to a `PeriodCashFlows` stream by delegating to [`apply_policy_month`].
pub fn apply_yrt(
    gross: &[PeriodCashFlows],
    treaty: &YrtTreaty,
    context: &TreatyContext,
) -> Result<Vec<PeriodCashFlows>, ActuarialError> {
    if context.death_benefit_by_period.is_empty() {
        return Err(ActuarialError::Validation(
            "YRT requires death_benefit_by_period in TreatyContext".into(),
        ));
    }

    let wrapped = Treaty::Yrt(treaty.clone());
    let mut result = Vec::with_capacity(gross.len());

    for period in gross {
        let idx = (period.period_number as usize).saturating_sub(1);
        let mut ceded = PeriodCashFlows::new(period.period_number, period.projection_date);
        if !treaty.is_active_on(period.projection_date) {
            result.push(ceded);
            continue;
        }

        let death_benefit_unit = context
            .death_benefit_by_period
            .get(idx)
            .copied()
            .ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "YRT treaty '{}': death_benefit_by_period has {} entries, missing period {}",
                    treaty.treaty_id,
                    context.death_benefit_by_period.len(),
                    period.period_number
                ))
            })?;
        let reserve_or_av_unit = if context.reserve_or_av_by_period.is_empty() {
            0.0
        } else {
            context
                .reserve_or_av_by_period
                .get(idx)
                .copied()
                .ok_or_else(|| {
                    ActuarialError::MissingData(format!(
                        "YRT treaty '{}': reserve_or_av_by_period has {} entries, missing period {}",
                        treaty.treaty_id,
                        context.reserve_or_av_by_period.len(),
                        period.period_number
                    ))
                })?
        };
        let attained_age = if context.monthly {
            context.issue_age + (period.period_number - 1) / 12
        } else {
            context.issue_age + period.period_number - 1
        };
        let death_claims: f64 = period
            .items
            .iter()
            .filter(|i| matches!(i.category, CashFlowCategory::DeathClaim))
            .map(|i| i.amount)
            .sum();

        let input = PolicyMonthReinsuranceInput {
            projection_date: period.projection_date,
            attained_age,
            bom_inforce: 1.0,
            death_benefit_unit,
            reserve_or_av_unit,
            first_year_premium: 0.0,
            renewal_premium: 0.0,
            death_claims,
            surrender_benefits: 0.0,
            maturity_benefit: 0.0,
            monthly: context.monthly,
        };
        let flows = apply_policy_month(&wrapped, &input)?;
        if flows.yrt_premium.abs() > 1e-10 {
            ceded.items.push(CashFlowItem::with_direction(
                CashFlowCategory::Custom("yrt_premium".into()),
                flows.yrt_premium,
                CashFlowDirection::Outgo,
            ));
        }
        if flows.ceded_death_claim.abs() > 1e-10 {
            ceded.items.push(CashFlowItem::with_direction(
                CashFlowCategory::Custom("ceded_death_claim".into()),
                flows.ceded_death_claim,
                CashFlowDirection::Income,
            ));
        }

        result.push(ceded);
    }

    Ok(result)
}
