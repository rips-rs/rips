//! recipe-path-gpvad PR-2 — the block-level GPVAD reserve on the in-process
//! recipe path, as pure arithmetic over per-policy per-scenario cash-flow
//! vectors (the PR-1 emission).
//!
//! The orchestrator's block pass collects one vector per (policy, scenario)
//! from the recipe-aware inner loop, builds the per-scenario paths once per
//! (product key, basis, firing) and calls [`block_gpvad_reserve`]; everything
//! here is engine-free so the identities are unit-testable against the
//! `gpvad` functions directly. The statistic is the aggregate spec's
//! (`actuarial_math::gpvad`, VM-20 §5.B–D): starting assets rolled forward
//! at the scenario's net asset earned rate against the **block's** aggregate
//! net cash flow, the signed deficiency present-valued at the §7.H.4
//! Treasury × 1.05 path at the model start and every year end, the maximum
//! plus starting assets per scenario, one CTE over scenarios.

use actuarial_math::gpu::vm20_sr_discount_table_from_refs;
use actuarial_math::gpvad::{
    AggregateCashFlows, AggregateReserveProvenance, AllocationBasis, CashFlowTiming,
    DiscountPathSource, RegulatoryBasis, ScenarioReserveInputs, StartingAssetBasis, StartingAssets,
    aggregate_cte, gpvad_scenario_reserve,
};
use actuarial_math::scenario::GeneratedScenario;
use flexible_engine::naer::{NaerConfig, compute_naer};
use serde::{Deserialize, Serialize};

/// Run-config surface (`inner_loop.gpvad`) for the block-level statistic.
/// **Default (PR-3, D-10): on for the recipe fan-out source** — a
/// `CashFlowMethod` recipe fanning out over a `scenario_set` with `cte`
/// aggregation (the VM-20 SR shape) reserves on the block GPVAD whether or
/// not the section is present; `enabled = false` opts a run out. The
/// outer-firing source (`inner_loop.stochastic`) stays **opt-in**
/// (`outer_firing = true`): a stochastic PV basis is a best-estimate
/// exercise, not a prescribed SR, and the VUL stochastic golden keeps its
/// values.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct GpvadReserveConfig {
    /// `false` keeps every basis on its pre-feature rule.
    pub enabled: bool,
    /// Also reserve cash-flow bases under `inner_loop.stochastic` firings on
    /// the block GPVAD (design D-3's case). Default `false`.
    pub outer_firing: bool,
    /// Where `A0` comes from (design §2.4): `explicit` (the block asset
    /// portfolio's statement value — default), `npr` (Σ of the policies'
    /// NPR floor values), `deterministic_reserve` (Σ of the policies'
    /// reserves on `deterministic_reserve_basis`).
    pub starting_asset_basis: StartingAssetBasis,
    /// How the block reserve is split back (design §2.5); default
    /// `tail_contribution`, `account_value` selectable.
    pub allocation_basis: AllocationBasis,
    /// The sibling basis (same product) whose per-policy reserve is the
    /// VM-20 §4 deterministic reserve, when `starting_asset_basis` is
    /// `deterministic_reserve`.
    pub deterministic_reserve_basis: Option<String>,
}

impl Default for GpvadReserveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            outer_firing: false,
            starting_asset_basis: StartingAssetBasis::Explicit,
            allocation_basis: AllocationBasis::TailContribution,
            deterministic_reserve_basis: None,
        }
    }
}

impl GpvadReserveConfig {
    /// Local invariants.
    pub fn validate(&self) -> Result<(), String> {
        if self.starting_asset_basis == StartingAssetBasis::DeterministicReserve
            && self.deterministic_reserve_basis.is_none()
        {
            return Err(
                "starting_asset_basis = deterministic_reserve needs deterministic_reserve_basis \
                 (the sibling basis whose reserve is the VM-20 §4 DR)"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Manifest-style summary.
    pub fn manifest_summary(&self) -> String {
        format!(
            "enabled={}; outer_firing={}; starting_asset_basis={}; allocation_basis={}; \
             deterministic_reserve_basis={}",
            self.enabled,
            self.outer_firing,
            self.starting_asset_basis.as_str(),
            self.allocation_basis.as_str(),
            self.deterministic_reserve_basis.as_deref().unwrap_or("-")
        )
    }
}

/// Provenance label: the earned path came from the recipe's `naer_config`.
pub const EARNED_SOURCE_NAER: &str = "recipe_naer_config";
/// Provenance label: the earned path is the block asset model's rate at the
/// firing, held flat (design D-3).
pub const EARNED_SOURCE_BLOCK: &str = "block_asset_model";

/// The per-scenario paths for one (block, basis, firing): monthly earned
/// rates for the roll-forward and the annual prescribed discount table.
#[derive(Debug, Clone, PartialEq)]
pub struct BlockScenarioPaths {
    /// Projection months covered (the block horizon).
    pub horizon: usize,
    /// `[scenario][month]` monthly-effective net asset earned rate.
    pub earned_monthly: Vec<Vec<f64>>,
    /// `[scenario][year]` annual prescribed discount rate.
    pub discount_annual: Vec<Vec<f64>>,
    pub discount_source: DiscountPathSource,
    pub earned_source: &'static str,
}

impl BlockScenarioPaths {
    /// VM-20 paths (design §2.3): earned = `compute_naer` per projection month
    /// when the recipe carries a `naer_config`, else `block_earned_annual`
    /// held flat (D-3); discount = the §7.H.4 one-year Treasury × 1.05 table
    /// from each scenario's yield curve.
    pub fn vm20(
        scenarios: &[&GeneratedScenario],
        horizon: usize,
        naer: Option<&NaerConfig>,
        block_earned_annual: f64,
    ) -> Self {
        let s_count = scenarios.len();
        let earned_monthly: Vec<Vec<f64>> = match naer {
            Some(cfg) => scenarios
                .iter()
                .map(|scenario| {
                    (0..horizon)
                        .map(|m| {
                            let annual = compute_naer(cfg, scenario, m as u32);
                            actuarial_math::common::det_math::compound_monthly_rate(annual)
                        })
                        .collect()
                })
                .collect(),
            None => {
                let flat_monthly =
                    actuarial_math::common::det_math::compound_monthly_rate(block_earned_annual);
                vec![vec![flat_monthly; horizon]; s_count]
            }
        };
        let table = vm20_sr_discount_table_from_refs(scenarios, horizon as u32);
        let years = table.len() / s_count.max(1);
        let discount_annual = (0..s_count)
            .map(|s| (0..years).map(|y| table[y * s_count + s]).collect())
            .collect();
        Self {
            horizon,
            earned_monthly,
            discount_annual,
            discount_source: DiscountPathSource::Vm20Treasury105,
            earned_source: if naer.is_some() {
                EARNED_SOURCE_NAER
            } else {
                EARNED_SOURCE_BLOCK
            },
        }
    }

    /// Discount factor from the projection start to the **start** of month
    /// `m` on the annual table, compounding whole years and the fraction of
    /// the current year (the `BeginningOfMonth` convention, design D-2).
    pub fn prescribed_discount_factor(&self, scenario: usize, month: usize) -> f64 {
        let table = &self.discount_annual[scenario];
        let rate_at = |y: usize| -> f64 {
            if table.is_empty() {
                0.0
            } else {
                table[y.min(table.len() - 1)]
            }
        };
        let whole_years = month / 12;
        let mut df = 1.0;
        for y in 0..whole_years {
            df /= 1.0 + rate_at(y);
        }
        let frac = (month % 12) as f64 / 12.0;
        df / actuarial_math::common::det_math::pow(1.0 + rate_at(whole_years), frac)
    }

    /// Precompute `prescribed_discount_factor(scenario, m)` for `m in 0..horizon`
    /// in `O(horizon)` using the exact same division sequence per whole year and
    /// fractional-year `powf` as [`Self::prescribed_discount_factor`].
    pub fn prescribed_discount_factor_row(&self, scenario: usize, horizon: usize) -> Vec<f64> {
        let table = &self.discount_annual[scenario];
        let rate_at = |y: usize| -> f64 {
            if table.is_empty() {
                0.0
            } else {
                table[y.min(table.len() - 1)]
            }
        };
        let mut out = Vec::with_capacity(horizon);
        let mut year_df = 1.0;
        let mut current_year = 0usize;
        let mut one_plus_r = 1.0 + rate_at(0);
        for m in 0..horizon {
            let whole_years = m / 12;
            if whole_years != current_year {
                year_df /= one_plus_r;
                current_year = whole_years;
                one_plus_r = 1.0 + rate_at(current_year);
            }
            let frac = (m % 12) as f64 / 12.0;
            out.push(year_df / actuarial_math::common::det_math::pow(one_plus_r, frac));
        }
        out
    }
}

/// Borrowed-slice input shape for [`block_gpvad_reserve_slices`], avoiding
/// deep-cloning per-policy `[scenario][month]` cash-flow cubes in `gpvad_basis`.
pub struct BlockGpvadSliceInputs<'a> {
    /// Per-policy optional slice of `[scenario]` net cash flow vectors
    /// (`None` policy entry = policy excluded/absent; `None` scenario entry =
    /// that scenario projection failed).
    pub vectors: &'a [Option<&'a [Option<Vec<f64>>]>],
    pub inforce: &'a [f64],
    pub account_values: &'a [f64],
    pub paths: &'a BlockScenarioPaths,
    pub starting_assets: StartingAssets,
    pub cte_level: f64,
    pub allocation_basis: AllocationBasis,
    pub timing: CashFlowTiming,
}

/// What [`block_gpvad_reserve`] needs.
pub struct BlockGpvadInputs<'a> {
    /// `[policy][scenario]` — the policy's net cash flow under that scenario
    /// (`None` where that projection failed), from the valuation month,
    /// per-policy inforce **not** yet applied.
    pub vectors: &'a [Vec<Option<Vec<f64>>>],
    /// Inforce weight per policy.
    pub inforce: &'a [f64],
    /// Account value per policy (the `AccountValue` basis and the fallback).
    pub account_values: &'a [f64],
    pub paths: &'a BlockScenarioPaths,
    pub starting_assets: StartingAssets,
    pub cte_level: f64,
    pub allocation_basis: AllocationBasis,
    pub timing: CashFlowTiming,
}

/// The block reserve and how it arose.
#[derive(Debug, Clone, PartialEq)]
pub struct BlockGpvadOutcome {
    /// `Resv[s]` per scenario, in scenario order.
    pub scenario_reserves: Vec<f64>,
    /// The CTE — the block reserve.
    pub reserve: f64,
    /// The biting scenarios (ascending by reserve).
    pub tail_indices: Vec<usize>,
    /// The reserve allocated per policy (input order); sums to `reserve`.
    pub allocated: Vec<f64>,
    /// The basis that actually allocated (the fallback may have been taken).
    pub allocation_used: AllocationBasis,
    /// Number of policies that contributed at least one scenario.
    pub contributing_policies: usize,
    pub provenance: AggregateReserveProvenance,
}

/// The block-level GPVAD reserve (REQ-201): fold the policies' vectors,
/// inforce-weighted and zero-padded to the block horizon, into the aggregate
/// matrix; per scenario the VM-20 scenario reserve on the block's paths; the
/// CTE; the allocation. `None` when no policy contributed.
pub fn block_gpvad_reserve(inputs: &BlockGpvadInputs<'_>) -> Option<BlockGpvadOutcome> {
    let borrowed: Vec<Option<&[Option<Vec<f64>>]>> =
        inputs.vectors.iter().map(|v| Some(v.as_slice())).collect();
    block_gpvad_reserve_slices(&BlockGpvadSliceInputs {
        vectors: &borrowed,
        inforce: inputs.inforce,
        account_values: inputs.account_values,
        paths: inputs.paths,
        starting_assets: inputs.starting_assets,
        cte_level: inputs.cte_level,
        allocation_basis: inputs.allocation_basis,
        timing: inputs.timing,
    })
}

/// Zero-copy borrowed-slice counterpart of [`block_gpvad_reserve`].
pub fn block_gpvad_reserve_slices(inputs: &BlockGpvadSliceInputs<'_>) -> Option<BlockGpvadOutcome> {
    let paths = inputs.paths;
    let s_count = paths.earned_monthly.len();
    let horizon = paths.horizon;
    if s_count == 0 || horizon == 0 {
        return None;
    }
    let mut agg = AggregateCashFlows::new(horizon, s_count);
    let mut contributing = 0usize;
    for (p, per_scenario) in inputs.vectors.iter().enumerate() {
        let Some(per_scenario) = per_scenario else {
            continue;
        };
        let w = inputs.inforce[p];
        let mut any = false;
        for (s, vector) in per_scenario.iter().enumerate().take(s_count) {
            let Some(vector) = vector else { continue };
            any = true;
            for (m, v) in vector.iter().enumerate().take(horizon) {
                agg.add(m, s, w * v);
            }
        }
        if any {
            contributing += 1;
        }
    }
    if contributing == 0 {
        return None;
    }

    let mut series = Vec::with_capacity(horizon);
    let scenario_reserves: Vec<f64> = (0..s_count)
        .map(|s| {
            agg.scenario_series(s, &mut series);
            gpvad_scenario_reserve(
                &series,
                &ScenarioReserveInputs {
                    basis: RegulatoryBasis::Vm20,
                    timing: inputs.timing,
                    starting_assets: inputs.starting_assets.amount,
                    allocated_pimr: 0.0,
                    cash_surrender_value: 0.0,
                    earned_rate_monthly: &paths.earned_monthly[s],
                    discount_rate_annual: &paths.discount_annual[s],
                },
            )
            .reserve
        })
        .collect();
    let cte = aggregate_cte(&scenario_reserves, inputs.cte_level);

    // Allocation (design §2.5).
    let av_weights: Vec<f64> = inputs
        .account_values
        .iter()
        .zip(inputs.inforce)
        .map(|(av, w)| av.max(0.0) * w)
        .collect();
    let (allocation_used, weights) = match inputs.allocation_basis {
        AllocationBasis::AccountValue => (AllocationBasis::AccountValue, av_weights),
        AllocationBasis::TailContribution => {
            let tail = tail_contribution_weights_slices(inputs, &cte.tail_indices);
            if tail.iter().sum::<f64>() > 0.0 {
                (AllocationBasis::TailContribution, tail)
            } else {
                (AllocationBasis::AccountValue, av_weights)
            }
        }
    };
    let allocated = allocation_used
        .allocate(cte.cte, &weights)
        .expect("both bases weight");

    let provenance = AggregateReserveProvenance {
        regulatory_basis: RegulatoryBasis::Vm20.as_str().to_string(),
        starting_asset_basis: inputs.starting_assets.basis.as_str().to_string(),
        starting_assets: inputs.starting_assets.amount,
        discount_path_source: paths.discount_source.as_str().to_string(),
        cash_flow_timing: inputs.timing.as_str().to_string(),
        cte_level: inputs.cte_level,
        num_scenarios: s_count as u32,
        allocation_basis: allocation_used.as_str().to_string(),
        num_tiles: 1,
        accumulation_mode: actuarial_math::gpvad::AccumulationMode::ExactCpuF64,
        post_cte_adjustment: 0.0,
        earned_rate_source: Some(paths.earned_source.to_string()),
        model_tier: actuarial_math::gpvad::ReserveModelTier::FullEngine,
    };
    Some(BlockGpvadOutcome {
        scenario_reserves,
        reserve: cte.cte,
        tail_indices: cte.tail_indices,
        allocated,
        allocation_used,
        contributing_policies: contributing,
        provenance,
    })
}

/// `TailContribution` weights: each policy's mean over the biting scenarios
/// of the present value of its net **outflows** (inforce-weighted) at the
/// prescribed discount path, floored at zero. A policy absent from a biting
/// scenario contributes nothing to it.
pub fn tail_contribution_weights(inputs: &BlockGpvadInputs<'_>, tail: &[usize]) -> Vec<f64> {
    let borrowed: Vec<Option<&[Option<Vec<f64>>]>> =
        inputs.vectors.iter().map(|v| Some(v.as_slice())).collect();
    tail_contribution_weights_slices(
        &BlockGpvadSliceInputs {
            vectors: &borrowed,
            inforce: inputs.inforce,
            account_values: inputs.account_values,
            paths: inputs.paths,
            starting_assets: inputs.starting_assets,
            cte_level: inputs.cte_level,
            allocation_basis: inputs.allocation_basis,
            timing: inputs.timing,
        },
        tail,
    )
}

fn tail_contribution_weights_slices(
    inputs: &BlockGpvadSliceInputs<'_>,
    tail: &[usize],
) -> Vec<f64> {
    if tail.is_empty() {
        return vec![0.0; inputs.vectors.len()];
    }
    // Precompute the policy-invariant prescribed discount factors once per
    // biting scenario (`O(|tail| × max_len)` instead of `O(P × |tail| × H × Y)`).
    let max_len = inputs
        .vectors
        .iter()
        .flatten()
        .flat_map(|per_scenario| {
            tail.iter()
                .filter_map(|&s| per_scenario.get(s).and_then(|v| v.as_ref()).map(Vec::len))
        })
        .max()
        .unwrap_or(0);
    let df_table: Vec<Vec<f64>> = tail
        .iter()
        .map(|&s| inputs.paths.prescribed_discount_factor_row(s, max_len))
        .collect();
    let tail_len = tail.len() as f64;

    inputs
        .vectors
        .iter()
        .enumerate()
        .map(|(p, per_scenario)| {
            let Some(per_scenario) = per_scenario else {
                return 0.0;
            };
            let w = inputs.inforce[p];
            let total: f64 = tail
                .iter()
                .enumerate()
                .map(|(ti, &s)| {
                    per_scenario
                        .get(s)
                        .and_then(|v| v.as_ref())
                        .map(|v| {
                            let dfs = &df_table[ti];
                            -v.iter()
                                .zip(dfs.iter())
                                .map(|(&x, &df)| w * x * df)
                                .sum::<f64>()
                        })
                        .unwrap_or(0.0)
                })
                .sum();
            (total / tail_len).max(0.0)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use actuarial_math::scenario::generator::GeneratedMonth;

    fn scenario(short: f64, one_year: f64, months: usize) -> GeneratedScenario {
        GeneratedScenario {
            scenario_index: 0,
            months: (0..months)
                .map(|m| GeneratedMonth {
                    month: m as u32,
                    risk_free_rate: short,
                    credit_spread: 0.01,
                    yield_curve: vec![(3, short), (12, one_year), (120, one_year + 0.01)],
                    equity_return: None,
                    asset_class_returns: None,
                    factor_values: [0.0; 3],
                    derived: Vec::new(),
                })
                .collect(),
        }
    }

    fn naer(gross: f64) -> NaerConfig {
        NaerConfig {
            gross_yield: gross,
            default_charge: 0.001,
            expense_charge: 0.0015,
            reinvestment_strategy: flexible_engine::naer::ReinvestmentStrategy::Constant,
        }
    }

    /// REQ-202: the discount table is Treasury × 1.05 from the curve, the
    /// earned path the NAER, and they differ; without a NAER the block rate
    /// is held flat and labelled.
    #[test]
    fn vm20_paths_split_earned_and_discount_by_prescription() {
        let a = scenario(0.03, 0.04, 36);
        let b = scenario(0.05, 0.06, 36);
        let paths = BlockScenarioPaths::vm20(&[&a, &b], 36, Some(&naer(0.045)), 0.07);
        assert_eq!(paths.discount_source, DiscountPathSource::Vm20Treasury105);
        assert_eq!(paths.earned_source, EARNED_SOURCE_NAER);
        assert_eq!(paths.discount_annual[0], vec![0.04 * 1.05; 3]);
        assert_eq!(paths.discount_annual[1], vec![0.06 * 1.05; 3]);
        let naer_monthly = (1.0 + 0.045 - 0.001 - 0.0015f64).powf(1.0 / 12.0) - 1.0;
        assert!(
            paths.earned_monthly[0]
                .iter()
                .all(|r| (r - naer_monthly).abs() < 1e-15)
        );
        assert_ne!(paths.earned_monthly[0], paths.discount_annual[0]);
        let flat = BlockScenarioPaths::vm20(&[&a], 36, None, 0.07);
        assert_eq!(flat.earned_source, EARNED_SOURCE_BLOCK);
        let m = (1.07f64).powf(1.0 / 12.0) - 1.0;
        assert!(flat.earned_monthly[0].iter().all(|r| (r - m).abs() < 1e-15));
        // Discount factor: whole years then the fraction.
        let df = paths.prescribed_discount_factor(0, 18);
        let expected = 1.0 / (1.0 + 0.042) / (1.042f64).powf(0.5);
        assert!((df - expected).abs() < 1e-12);
        assert_eq!(paths.prescribed_discount_factor(0, 0), 1.0);
    }

    fn fixture_vectors() -> Vec<Vec<Option<Vec<f64>>>> {
        // Two policies × two scenarios × 24 months. Policy 0: small,
        // net inflow. Policy 1: large outflows, worse in scenario 1.
        let p0 = |_s: usize| (0..24).map(|m| 100.0 - 2.0 * m as f64).collect::<Vec<_>>();
        let p1 = |s: usize| {
            (0..24)
                .map(|m| -(500.0 + 40.0 * m as f64) * if s == 1 { 1.5 } else { 1.0 })
                .collect::<Vec<_>>()
        };
        vec![
            vec![Some(p0(0)), Some(p0(1))],
            vec![Some(p1(0)), Some(p1(1))],
        ]
    }

    /// REQ-201: the block reserve equals the `gpvad` functions applied to the
    /// hand-folded aggregate, and the allocation sums back to it.
    #[test]
    fn block_reserve_is_the_gpvad_cte_of_the_hand_folded_aggregate() {
        let a = scenario(0.03, 0.04, 24);
        let b = scenario(0.05, 0.06, 24);
        let paths = BlockScenarioPaths::vm20(&[&a, &b], 24, Some(&naer(0.045)), 0.0);
        let vectors = fixture_vectors();
        let inforce = [1.0, 0.8];
        let inputs = BlockGpvadInputs {
            vectors: &vectors,
            inforce: &inforce,
            account_values: &[10_000.0, 50_000.0],
            paths: &paths,
            starting_assets: StartingAssets::explicit(3_000.0),
            cte_level: 0.5,
            allocation_basis: AllocationBasis::TailContribution,
            timing: CashFlowTiming::BeginningOfMonth,
        };
        let out = block_gpvad_reserve(&inputs).expect("contributes");
        // Hand fold.
        for s in 0..2 {
            let series: Vec<f64> = (0..24)
                .map(|m| {
                    vectors[0][s].as_ref().unwrap()[m] * inforce[0]
                        + vectors[1][s].as_ref().unwrap()[m] * inforce[1]
                })
                .collect();
            let expected = gpvad_scenario_reserve(
                &series,
                &ScenarioReserveInputs {
                    basis: RegulatoryBasis::Vm20,
                    timing: CashFlowTiming::BeginningOfMonth,
                    starting_assets: 3_000.0,
                    allocated_pimr: 0.0,
                    cash_surrender_value: 0.0,
                    earned_rate_monthly: &paths.earned_monthly[s],
                    discount_rate_annual: &paths.discount_annual[s],
                },
            )
            .reserve;
            assert!((out.scenario_reserves[s] - expected).abs() < 1e-9, "s={s}");
        }
        let expected_cte = aggregate_cte(&out.scenario_reserves, 0.5).cte;
        assert_eq!(out.reserve.to_bits(), expected_cte.to_bits());
        let sum: f64 = out.allocated.iter().sum();
        assert!((sum - out.reserve).abs() <= 1e-9 * out.reserve.abs().max(1.0));
        assert_eq!(out.contributing_policies, 2);
        assert_eq!(out.provenance.starting_asset_basis, "explicit");
        assert_eq!(out.provenance.starting_assets, 3_000.0);
        assert_eq!(out.provenance.discount_path_source, "vm20_treasury_x1.05");
        assert_eq!(
            out.provenance.earned_rate_source.as_deref(),
            Some(EARNED_SOURCE_NAER)
        );
        assert_eq!(out.provenance.num_scenarios, 2);
        assert_eq!(out.provenance.cash_flow_timing, "beginning_of_month");
    }

    /// REQ-204: the policy with the smaller account value but the larger tail
    /// deficiency carries the larger share under `TailContribution` and the
    /// smaller under `AccountValue`; the fallback is taken and recorded when
    /// no policy has a positive tail weight.
    #[test]
    fn tail_contribution_charges_the_policy_that_drives_the_tail() {
        let a = scenario(0.03, 0.04, 24);
        let b = scenario(0.05, 0.06, 24);
        let paths = BlockScenarioPaths::vm20(&[&a, &b], 24, Some(&naer(0.045)), 0.0);
        let vectors = fixture_vectors();
        let inforce = [1.0, 1.0];
        // Policy 1 (index 1) has the SMALLER account value here but drives the tail.
        let account_values = [50_000.0, 10_000.0];
        let run = |basis: AllocationBasis| {
            block_gpvad_reserve(&BlockGpvadInputs {
                vectors: &vectors,
                inforce: &inforce,
                account_values: &account_values,
                paths: &paths,
                starting_assets: StartingAssets::explicit(0.0),
                cte_level: 0.5,
                allocation_basis: basis,
                timing: CashFlowTiming::BeginningOfMonth,
            })
            .unwrap()
        };
        let tail = run(AllocationBasis::TailContribution);
        assert_eq!(tail.allocation_used, AllocationBasis::TailContribution);
        assert_eq!(tail.provenance.allocation_basis, "tail_contribution");
        assert!(tail.reserve > 0.0);
        assert_eq!(tail.allocated[0], 0.0, "a net-inflow policy takes no share");
        assert!((tail.allocated[1] - tail.reserve).abs() < 1e-9);
        let av = run(AllocationBasis::AccountValue);
        assert_eq!(av.allocation_used, AllocationBasis::AccountValue);
        assert!(
            av.allocated[0] > av.allocated[1],
            "AV pro rata favours the funded policy"
        );
        assert!((av.allocated.iter().sum::<f64>() - av.reserve).abs() < 1e-9);
        // Fallback: every policy a net inflow ⇒ Σ tail weights = 0 ⇒ AV.
        let inflows: Vec<Vec<Option<Vec<f64>>>> = vec![vec![Some(vec![10.0; 24]); 2]; 2];
        let fb = block_gpvad_reserve(&BlockGpvadInputs {
            vectors: &inflows,
            inforce: &inforce,
            account_values: &account_values,
            paths: &paths,
            starting_assets: StartingAssets::explicit(100.0),
            cte_level: 0.5,
            allocation_basis: AllocationBasis::TailContribution,
            timing: CashFlowTiming::BeginningOfMonth,
        })
        .unwrap();
        assert_eq!(fb.allocation_used, AllocationBasis::AccountValue);
        assert_eq!(fb.provenance.allocation_basis, "account_value");
    }

    /// Missing scenarios contribute nothing; a policy with no scenario at
    /// all does not count; an empty block is `None`.
    #[test]
    fn partial_and_empty_contributions() {
        let a = scenario(0.03, 0.04, 12);
        let paths = BlockScenarioPaths::vm20(&[&a], 12, None, 0.04);
        let vectors = vec![vec![None], vec![Some(vec![-10.0; 12])]];
        let out = block_gpvad_reserve(&BlockGpvadInputs {
            vectors: &vectors,
            inforce: &[1.0, 1.0],
            account_values: &[1.0, 1.0],
            paths: &paths,
            starting_assets: StartingAssets::npr(50.0),
            cte_level: 0.0,
            allocation_basis: AllocationBasis::TailContribution,
            timing: CashFlowTiming::EndOfMonth,
        })
        .unwrap();
        assert_eq!(out.contributing_policies, 1);
        assert_eq!(out.allocated[0], 0.0);
        assert_eq!(out.provenance.starting_asset_basis, "npr");
        assert_eq!(out.provenance.cash_flow_timing, "end_of_month");
        let none: Vec<Vec<Option<Vec<f64>>>> = vec![vec![None]];
        assert!(
            block_gpvad_reserve(&BlockGpvadInputs {
                vectors: &none,
                inforce: &[1.0],
                account_values: &[1.0],
                paths: &paths,
                starting_assets: StartingAssets::default(),
                cte_level: 0.7,
                allocation_basis: AllocationBasis::AccountValue,
                timing: CashFlowTiming::BeginningOfMonth,
            })
            .is_none()
        );
    }

    #[test]
    fn config_validates_and_round_trips() {
        let cfg = GpvadReserveConfig::default();
        assert!(
            cfg.enabled && !cfg.outer_firing,
            "fan-out on, outer firing opt-in (D-10)"
        );
        assert!(cfg.validate().is_ok());
        let json = serde_json::to_string(&cfg).unwrap();
        let back: GpvadReserveConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, cfg);
        let dr: GpvadReserveConfig =
            serde_json::from_str(r#"{"starting_asset_basis":"deterministic_reserve"}"#).unwrap();
        assert!(
            dr.validate()
                .unwrap_err()
                .contains("deterministic_reserve_basis")
        );
        assert!(serde_json::from_str::<GpvadReserveConfig>(r#"{"bogus":1}"#).is_err());
        assert!(cfg.manifest_summary().contains("tail_contribution"));
    }

    #[test]
    fn prescribed_discount_factor_row_matches_pointwise_for_600_months() {
        let paths = BlockScenarioPaths {
            horizon: 600,
            earned_monthly: vec![vec![0.004; 600]; 2],
            discount_annual: vec![
                (0..30).map(|y| 0.025 + 0.001 * (y as f64)).collect(),
                vec![0.04; 10],
            ],
            discount_source: DiscountPathSource::Vm20Treasury105,
            earned_source: EARNED_SOURCE_BLOCK,
        };
        for s in 0..2 {
            let row = paths.prescribed_discount_factor_row(s, 600);
            assert_eq!(row.len(), 600);
            for (m, &val) in row.iter().enumerate() {
                let expected = paths.prescribed_discount_factor(s, m);
                assert_eq!(
                    val.to_bits(),
                    expected.to_bits(),
                    "scenario {s} month {m}: row={val} expected={expected}"
                );
            }
        }
    }
}
