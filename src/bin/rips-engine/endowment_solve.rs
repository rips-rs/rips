//! Endowment-premium pre-solve for the production run path
//! (spec/workbook-solve-for T-110).
//!
//! The `PremiumStrategy::SolveToMaturity` bisection solver historically fired
//! only inside the standalone `project_ul*` entry points; the ALM path
//! computes each policy-month's premium directly from
//! `entry.overrides.annual_premium` and never consumed the strategy. This
//! module wires the setup-time solve into the run path: after the
//! projection-assumptions overlay, every zero-premium NEW-BUSINESS policy
//! under a SolveToMaturity product gets its `annual_premium` override set to
//! the solved endowment premium (planned-premium-wins: a nonzero stated
//! premium is used as-is and the solver does not fire).
//!
//! The solve horizon is the TRUE maturity (trial assumptions run with
//! `max_months = None`, so `product.maturity_age` governs — 121 default),
//! independent of the run's `projection_months`: the endowment premium is a
//! property of the policy, not of the reporting horizon.

use std::collections::HashMap;
use std::sync::Arc;

use flexible_engine::solve_to_maturity::{SolvePolicy, solve_to_maturity_premium};
use flexible_engine::{
    FlexibleAssumptions, FlexibleProductEngine, PremiumStrategy, UniversalLifeProduct,
};
use insurance_core::alm::{BlockProduct, BlockState};

/// One policy's solve outcome, carried to the trace/manifest emission step
/// (the TraceCollector is constructed later in the run setup than the solve).
#[derive(Debug, Clone)]
pub struct SolvedEndowmentPremium {
    pub policy_id: String,
    pub product_key: String,
    pub solved_premium: f64,
    pub iterations: u32,
    pub lower_bound: f64,
    pub upper_bound: f64,
    pub final_residual: f64,
    /// `false` = endowment impossible within the §7702 cap; the policy
    /// marches at the cap premium (mirrors the standalone fallback) and the
    /// caller should surface a warning.
    pub achieved_endowment: bool,
}

/// Run the endowment pre-solve across all blocks. Mutates
/// `entry.overrides.annual_premium` for each solved policy and returns the
/// solve outcomes for emission. Identical trial inputs are memoized by
/// (product_key, face, mode) — an affinity group's policies share one solve
/// only when their policy-level face and premium mode agree.
pub fn run_endowment_presolves(
    blocks: &mut [BlockState],
    products: &HashMap<String, Arc<BlockProduct>>,
    assumptions_by_product: &HashMap<String, FlexibleAssumptions<'_>>,
) -> Vec<SolvedEndowmentPremium> {
    // Memo key: (product_key, face in cents, premium mode, Minimum Monthly
    // Premium in cents). The trial projection depends only on the
    // (group-specific) product, the per-product assumptions, and the
    // policy's face, mode and Minimum Monthly Premium.
    type MemoKey = (String, u64, u32, Option<u64>);

    let mut targets: Vec<(usize, usize, MemoKey)> = Vec::new();
    let mut unique_work: Vec<(
        MemoKey,
        &UniversalLifeProduct,
        SolvePolicy,
        &FlexibleAssumptions<'_>,
    )> = Vec::new();
    let mut seen_keys: HashMap<MemoKey, usize> = HashMap::new();

    for (b_idx, block) in blocks.iter().enumerate() {
        for (p_idx, entry) in block.policies.iter().enumerate() {
            let Some(assumptions) = assumptions_by_product.get(&entry.product_key) else {
                continue;
            };
            if !matches!(
                assumptions.premium_strategy,
                PremiumStrategy::SolveToMaturity
            ) {
                continue;
            }
            // Planned-premium-wins: a stated premium suppresses the solve.
            if entry.overrides.annual_premium > 0.0 {
                continue;
            }
            // At-issue solve only: the trial projection starts from the
            // unmarched issue state, so applying its result to an aged
            // inforce policy would be a category error. Mid-life re-solves
            // are a separate concept (AtEvent), out of scope here.
            if entry.state.policy_month != 1 {
                tracing::warn!(
                    target: "endowment_solve",
                    policy_id = entry.policy_id,
                    "SolveToMaturity requested for an aged inforce policy; \
                     at-issue solver does not apply — premium left at 0"
                );
                continue;
            }

            // A fixed product has a stated premium and nothing to solve; it
            // never gets here (`annual_premium > 0` above).
            let Some(product) = products
                .get(&entry.product_key)
                .and_then(|p| p.as_universal_life())
            else {
                continue;
            };
            // Policy-level data overrides the product wholesale: the solve
            // runs at this policy's face AND mode, the ones the march remits
            // at, never the group product's.
            let policy = SolvePolicy {
                face_amount: entry.overrides.face_amount,
                premium_mode: entry.overrides.premium_mode.unwrap_or(product.premium_mode),
                minimum_monthly_premium: entry.overrides.minimum_monthly_premium,
            };
            let key: MemoKey = (
                entry.product_key.clone(),
                (policy.face_amount * 100.0).round() as u64,
                policy.premium_mode,
                policy
                    .minimum_monthly_premium
                    .map(|m| (m * 100.0).round() as u64),
            );
            if !seen_keys.contains_key(&key) {
                let idx = unique_work.len();
                seen_keys.insert(key.clone(), idx);
                unique_work.push((key.clone(), product, policy, assumptions));
            }
            targets.push((b_idx, p_idx, key));
        }
    }

    if unique_work.is_empty() {
        return Vec::new();
    }

    // Solve unique (product_key, face, mode, mmp) keys in parallel when there
    // are multiple distinct keys; single-key runs skip thread spawn overhead.
    let n_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(unique_work.len());
    let solved_results: Vec<Option<SolvedEndowmentPremium>> = if n_threads > 1 {
        let chunk_size = unique_work.len().div_ceil(n_threads);
        std::thread::scope(|s| {
            let handles: Vec<_> = unique_work
                .chunks(chunk_size)
                .map(|chunk| {
                    s.spawn(move || {
                        let engine = FlexibleProductEngine::new();
                        chunk
                            .iter()
                            .map(|(_, product, policy, assumptions)| {
                                solve_one(&engine, product, *policy, assumptions)
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            let mut out = Vec::with_capacity(unique_work.len());
            for h in handles {
                out.extend(h.join().expect("endowment solve worker panicked"));
            }
            out
        })
    } else {
        let engine = FlexibleProductEngine::new();
        unique_work
            .iter()
            .map(|(_, product, policy, assumptions)| {
                solve_one(&engine, product, *policy, assumptions)
            })
            .collect()
    };

    let mut out = Vec::with_capacity(targets.len());
    for (b_idx, p_idx, key) in targets {
        let idx = seen_keys[&key];
        if let Some(mut s) = solved_results[idx].clone() {
            let entry = &mut blocks[b_idx].policies[p_idx];
            entry.overrides.annual_premium = s.solved_premium;
            s.policy_id.clone_from(&entry.policy_id);
            s.product_key.clone_from(&entry.product_key);
            out.push(s);
        }
    }
    out
}

/// Run one bisection solve for a (product, policy) pair. Returns `None` on a
/// trial-projection error (the caller leaves the premium at 0 and the run
/// proceeds — mirroring the standalone fallback-to-Level behavior).
fn solve_one(
    engine: &FlexibleProductEngine,
    product: &UniversalLifeProduct,
    policy: SolvePolicy,
    assumptions: &FlexibleAssumptions<'_>,
) -> Option<SolvedEndowmentPremium> {
    // True-maturity horizon: clear the run-horizon cap the ALM setup put on
    // the per-product assumptions (with_max_months), so
    // min(config.max_projection_months = 1200, maturity) = maturity governs.
    let mut trial_assumptions = assumptions.clone();
    trial_assumptions.max_months = None;

    // NLG floor: 0.0, mirroring the standalone `project_ul` pre-solve site
    // (the NLG-aware floor requires the NlgMinimum solver; composing the two
    // is out of scope until an NLG product needs the run-path solve).
    match solve_to_maturity_premium(engine, product, policy, &trial_assumptions, 0.0) {
        Ok(result) => Some(SolvedEndowmentPremium {
            policy_id: String::new(), // stamped per-policy by the caller
            product_key: String::new(),
            solved_premium: result.solved_premium,
            iterations: result.iterations,
            lower_bound: result.lower_bound,
            upper_bound: result.upper_bound,
            final_residual: result.final_residual,
            achieved_endowment: result.achieved_endowment,
        }),
        Err(e) => {
            tracing::warn!(
                target: "endowment_solve",
                "SolveToMaturity trial projection error; premium left at 0: {e}"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    //! Policy-level data overrides the product wholesale (actuary,
    //! 2026-09-28): the endowment solve runs at the policy's face AND mode.
    //! Each test builds the group product from a DIFFERENT face and mode
    //! than the policy's, so a `product.*` fallback anywhere in the solve
    //! changes the answer. Real `ul_standard` via `build_with_registry`:
    //! corridor factors are load-bearing for a to-maturity solve.
    use super::*;
    use actuarial_math::common::RateTableRegistry;
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };
    use flexible_engine::engine::PolicyOverrides;
    use flexible_engine::product_config::{PolicyInputs, ProductConfigFile};
    use flexible_engine::state::PolicyState;
    use insurance_core::alm::{AssetPortfolio, PolicyStateEntry};

    const FACE: f64 = 150_000.0;

    fn mortality() -> MortalityAssumptionSet {
        let table = MortalityTable::new(vec![0.001; 66 * 100], 20, 85, 100, 0);
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &table,
            &[],
        ))
    }

    /// `ul_standard` built for a policy of this face and mode; `None` keeps
    /// the TOML `default_premium_mode` (12), as a group product does.
    fn ul_standard(face_amount: f64, premium_mode: Option<u32>) -> UniversalLifeProduct {
        const UL_STANDARD_TOML: &str = r#"
corridor_factors_table = "corridor_factors"

[product]
product_id = "UL_Synthetic_Standard"
product_code = "UL_BASIC"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.03

[constraints]
issue_age = [35, 36]
face_amount = [25_000.0, 5_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 12

[[charges]]
name = "policy_fee"
amount = 60.0
frequency = "Annual"
basis = "Flat"

[[charges]]
name = "premium_load"
amount = 0.05
frequency = "PerPremium"
basis = "PercentOfPremium"

[[charges]]
name = "unit_load"
amount = 0.25
frequency = "Monthly"
basis = "PerThousand"

[surrender_schedule]
is_percentage = true
charges = [0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01]

[[rate_table_mappings]]
role = "coi"
table = "coi"

[[rate_table_mappings]]
role = "unit_load"
table = "unit_load"

[[valuation_bases]]
name = "best_estimate"
method = "best_estimate_pv_continue_current"
assumption_set = "starter_ul_best_estimate"

[[valuation_bases]]
name = "guaranteed_gpv"
method = "gpv_guaranteed_continue_premiums_floored"
assumption_set = "starter_ul_guaranteed_gpv"
"#;
        let lib = flexible_engine::valuation_method::ValuationMethodLibrary::from_directory(
            std::path::Path::new("starter/data/valuation-methods"),
        )
        .expect("starter valuation-methods library loads");
        let mut cfg: ProductConfigFile =
            toml::from_str(UL_STANDARD_TOML).expect("synthetic UL TOML parses");
        cfg.hydrate_with_library(&lib)
            .expect("synthetic UL hydrates against starter library");
        let registry = RateTableRegistry::from_directory("starter/data/tables")
            .expect("starter rate tables load");
        cfg.build_with_registry(
            PolicyInputs {
                issue_age: 35,
                face_amount,
                target_premium: 0.0,
                db_option: None,
                premium_mode,
                characteristics: HashMap::from([
                    ("Gender".into(), "M".into()),
                    ("Risk_Class".into(), "NS".into()),
                ]),
            },
            &registry,
        )
        .expect("synthetic UL builds")
    }

    fn solve(product: &UniversalLifeProduct, policy: SolvePolicy) -> f64 {
        let mortality = mortality();
        let assumptions = FlexibleAssumptions::new(&mortality, 0.04);
        solve_to_maturity_premium(
            &FlexibleProductEngine::new(),
            product,
            policy,
            &assumptions,
            0.0,
        )
        .expect("solve runs")
        .solved_premium
    }

    #[test]
    fn a_grouped_policy_solves_as_if_valued_alone() {
        // Group product from another member: $400K face, monthly default.
        let (grouped, alone) = (ul_standard(400_000.0, None), ul_standard(FACE, Some(1)));
        assert_eq!(grouped.premium_mode, 12);
        let mortality = mortality();
        let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
            .with_premium_strategy(PremiumStrategy::SolveToMaturity);
        let engine = FlexibleProductEngine::new();

        let via_overrides = engine
            .project_ul_with_overrides(
                &grouped,
                &PolicyOverrides {
                    face_amount: FACE,
                    annual_premium: 0.0,
                    premium_mode: Some(1),
                    minimum_monthly_premium: None,
                },
                &assumptions,
                0.0,
            )
            .unwrap()
            .solved_premium
            .expect("solve fired");
        let valued_alone = engine
            .project_ul(&alone, &assumptions, 0.0)
            .unwrap()
            .solved_premium
            .expect("solve fired");
        assert_eq!(via_overrides, valued_alone);
        assert_ne!(
            valued_alone,
            solve(&grouped, SolvePolicy::of_product(&grouped)),
            "the group product's own solve must differ, or this test proves nothing"
        );
    }

    #[test]
    fn the_solve_reads_the_policy_premium_mode() {
        let product = ul_standard(FACE, None);
        let annual = solve(
            &product,
            SolvePolicy {
                face_amount: FACE,
                premium_mode: 1,
                minimum_monthly_premium: None,
            },
        );
        let monthly = solve(
            &product,
            SolvePolicy {
                face_amount: FACE,
                premium_mode: 12,
                minimum_monthly_premium: None,
            },
        );
        assert_ne!(annual, monthly, "annual {annual} vs monthly {monthly}");
    }

    #[test]
    fn same_face_members_with_different_modes_get_their_own_solve() {
        let (grouped, alone) = (ul_standard(400_000.0, None), ul_standard(FACE, Some(1)));
        let mortality = mortality();
        let assumptions = FlexibleAssumptions::new(&mortality, 0.04)
            .with_premium_strategy(PremiumStrategy::SolveToMaturity);
        let entry = |id: &str, premium_mode: Option<u32>| PolicyStateEntry {
            policy_id: id.to_string(),
            state: PolicyState::new_ul(0.0, FACE, 35),
            product_key: "k".to_string(),
            product_id: "ul_standard".to_string(),
            overrides: PolicyOverrides {
                face_amount: FACE,
                annual_premium: 0.0,
                premium_mode,
                minimum_monthly_premium: None,
            },
            issue_date: chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            vul_returns: None,
            contract: insurance_core::alm::ContractState::None,
        };
        let mut blocks = vec![BlockState {
            block_id: "b".to_string(),
            asset_portfolio: AssetPortfolio::new(0.0),
            policies: vec![
                entry("annual", Some(1)),
                entry("monthly", Some(12)),
                entry("default", None),
            ],
            credited_rates: Default::default(),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: Default::default(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        }];
        let products = HashMap::from([("k".to_string(), Arc::new(BlockProduct::from(grouped)))]);
        let by_product = HashMap::from([("k".to_string(), assumptions)]);

        let solved = run_endowment_presolves(&mut blocks, &products, &by_product);
        assert_eq!(solved.len(), 3);
        let premium = |i: usize| blocks[0].policies[i].overrides.annual_premium;
        assert_ne!(
            premium(0),
            premium(1),
            "annual and monthly share a face, not a solve"
        );
        assert_eq!(
            premium(1),
            premium(2),
            "a blank mode is the product default, monthly"
        );
        assert_eq!(
            premium(0),
            solve(&alone, SolvePolicy::of_product(&alone)),
            "the presolve matches the policy valued alone"
        );
    }
}
