//! Par WL's bases at setup (`spec/par-wl` D-8, D-12): the four named bases a
//! `kind = "par_wl"` section declares, resolved once per affinity cell into
//! what its reserve schedule and dividend cell are built from.

use std::collections::HashMap;
use std::sync::Arc;

use actuarial_math::common::RateTableRegistry;
use actuarial_math::fixed::{WholeLifeValues, crvm_whole_life_reserves, whole_life_values};
use actuarial_math::mortality::MortalityAssumptionSet;
use actuarial_math::policy_month::par_wl::ParWlCell;
use anyhow::{Result, anyhow};
use chrono::NaiveDate;
use flexible_engine::assumption_bundle::{AssumptionBundle, DividendConfig};
use flexible_engine::assumptions::AssumptionResolver;
use flexible_engine::assumptions::resolved::ResolvedExpenses;
use flexible_engine::product_config::ValuationBasisConfig;
use flexible_engine::valuation_assumptions::ValuationAssumptionRegistry;
use insurance_core::alm::ParWlReserveSchedule;

use crate::affinity::ParWlProductDecl;

/// One basis resolved for one cell: its mortality and flat interest.
pub(crate) struct ResolvedBasis {
    pub mortality: Arc<MortalityAssumptionSet>,
    pub interest: f64,
    /// The basis improves mortality generationally, so its recursions are
    /// built per cohort.
    pub improves: bool,
}

/// A par WL cell's bases, before the cohort's recursions.
pub(crate) struct ParWlBases {
    pub statutory: ResolvedBasis,
    pub guaranteed: ResolvedBasis,
    pub valuation: ResolvedBasis,
    /// The expected basis: `q` and `i` (D-8).
    pub dividend: ResolvedBasis,
    /// The dividend bundle's id, for errors and the scale book.
    pub dividend_bundle: String,
    /// The dividend bundle's `[dividend]` spreads (D-8, Q-4).
    pub spreads: DividendConfig,
    /// The dividend bundle's expenses: the expected expense (D-9).
    pub expected_expenses: Arc<ResolvedExpenses>,
}

impl ParWlBases {
    /// Whether any recursion's basis improves mortality, so the cell needs one
    /// schedule per issue year. The dividend's `q` is looked up per year with
    /// the calendar year, so it needs none.
    pub fn improves(&self) -> bool {
        self.statutory.improves || self.guaranteed.improves || self.valuation.improves
    }
}

fn resolve_one<'r>(
    pid: &str,
    name: &str,
    bases: &[ValuationBasisConfig],
    assumption_registry: &'r ValuationAssumptionRegistry,
    date: NaiveDate,
) -> Result<(&'r AssumptionBundle, String)> {
    let cfg = bases
        .iter()
        .find(|b| b.name == name)
        .ok_or_else(|| anyhow!("par WL product '{pid}' declares no '{name}' basis"))?;
    let set = cfg.assumption_set_name().to_string();
    let bundle = assumption_registry
        .resolve_bundle(&set, date)
        .ok_or_else(|| {
            anyhow!(
                "par WL product '{pid}': '{name}' assumption set '{set}' does not resolve at {date}"
            )
        })?;
    Ok((bundle, set))
}

/// Resolve a par WL cell's four bases. Every refusal names the product and
/// the basis: a missing basis, a set that does not resolve, a mortality
/// that does not build, or a dividend bundle without `[dividend]`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_par_wl_bases(
    pid: &str,
    decl: &ParWlProductDecl,
    _key: &str,
    characteristics: &HashMap<String, String>,
    assumption_registry: &ValuationAssumptionRegistry,
    resolver: &mut AssumptionResolver,
    registry: &RateTableRegistry,
    date: NaiveDate,
) -> Result<ParWlBases> {
    let mut basis = |name: &str| -> Result<(ResolvedBasis, &AssumptionBundle, String)> {
        let (b, set) = resolve_one(pid, name, &decl.valuation_bases, assumption_registry, date)?;
        let mortality = resolver
            .resolve_mortality_set(b, characteristics, registry)
            .map_err(|e| anyhow!("par WL product '{pid}': '{name}' mortality: {e}"))?;
        Ok((
            ResolvedBasis {
                mortality,
                interest: b.discount_rate(),
                improves: b.mortality.improvement.is_some(),
            },
            b,
            set,
        ))
    };
    let (statutory, _, _) = basis("statutory")?;
    let (guaranteed, _, _) = basis("guaranteed")?;
    let (valuation, _, _) = basis("valuation")?;
    let (dividend, dividend_bundle_ref, dividend_bundle) = basis("dividend")?;
    let spreads = dividend_bundle_ref.dividend.ok_or_else(|| {
        anyhow!(
            "par WL product '{pid}': dividend bundle '{dividend_bundle}' states no \
                 [dividend] section (interest_spread, accumulation_spread)"
        )
    })?;
    // The expected expense: the dividend bundle's `[expenses]`, resolved as
    // the projection's are. Without them the expense component would be the
    // actual alone, a loss every year that is not one.
    let expected_expenses = resolver
        .resolve(
            &dividend_bundle,
            "dividend",
            date,
            characteristics,
            registry,
        )
        .map_err(|e| anyhow!("par WL product '{pid}': dividend bundle '{dividend_bundle}': {e}"))?
        .expenses
        .ok_or_else(|| {
            anyhow!(
                "par WL product '{pid}': dividend bundle '{dividend_bundle}' states no \
                 [expenses]; the expense component needs the expected expense"
            )
        })?;
    check_inflation(pid, &dividend_bundle, &expected_expenses)?;
    Ok(ParWlBases {
        statutory,
        guaranteed,
        valuation,
        dividend,
        dividend_bundle,
        spreads,
        expected_expenses: Arc::new(expected_expenses),
    })
}

/// Refuse at load an expense set whose inflation the month cannot resolve
/// (`InflationMode::Scenario` has no consumer yet): the first month would
/// otherwise fail.
pub(crate) fn check_inflation(pid: &str, bundle: &str, e: &ResolvedExpenses) -> Result<()> {
    flexible_engine::expenses::inflation_factor(&e.inflation, 1)
        .map(|_| ())
        .map_err(|err| anyhow!("par WL product '{pid}': '{bundle}' expense inflation: {err}"))
}

/// The reserve schedule and dividend cell for one cohort of a cell
/// (`spec/par-wl` D-3, D-4, D-12).
pub(crate) fn par_wl_schedule(
    bases: &ParWlBases,
    issue_age: u32,
    cohort: Option<u32>,
    premium_years: u32,
    cash_value_factors: &[f64],
    basis_name: &str,
) -> Result<ParWlReserveSchedule> {
    let crvm = crvm_whole_life_reserves(
        issue_age,
        cohort,
        premium_years,
        &bases.statutory.mortality,
        bases.statutory.interest,
    )
    .map_err(|e| anyhow!("statutory CRVM: {e}"))?;
    let values = |b: &ResolvedBasis, what: &str| -> Result<WholeLifeValues> {
        whole_life_values(issue_age, cohort, &b.mortality, b.interest)
            .map_err(|e| anyhow!("{what} basis: {e}"))
    };
    let cell = ParWlCell {
        base_reserve: ParWlCell::base_reserve_by_year(&crvm.terminal, cash_value_factors),
        dividend_bundle: bases.dividend_bundle.clone(),
        expected_interest: bases.dividend.interest,
        expected_mortality: Arc::clone(&bases.dividend.mortality),
        guaranteed: values(&bases.guaranteed, "guaranteed")?,
        valuation: values(&bases.valuation, "valuation")?,
    };
    Ok(ParWlReserveSchedule {
        basis: basis_name.to_string(),
        crvm_terminal: crvm.terminal,
        cash_value_factors: cash_value_factors.to_vec(),
        cell: Arc::new(cell),
        expected_expenses: Arc::clone(&bases.expected_expenses),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use flexible_engine::assumption_bundle::DividendConfig;
    use flexible_engine::product_config::ValuationBasisConfig;
    use flexible_engine::valuation_assumptions::{
        OuterLoopSource, ValuationAssumptionRegistry, resolve_outer_loop_set,
    };
    use insurance_core::alm::{
        AssetPortfolio, BlockState, ContractState, DividendScaleOpening, PolicyStateEntry,
    };

    fn basis(name: &str) -> ValuationBasisConfig {
        ValuationBasisConfig {
            name: name.into(),
            method: None,
            edition: None,
            assumption_set: Some(format!("{name}_set")),
            tax_multiplier: None,
            derived_from: None,
            company_expense: None,
            hydrated: false,
            recipe: None,
        }
    }

    /// T-202: the three bases only par WL reads do not change which basis
    /// the projection runs on: the outer loop picks by name.
    #[test]
    fn the_extra_bases_do_not_move_the_outer_loop() {
        let registry = ValuationAssumptionRegistry::new();
        let date = chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        let four: Vec<_> = ["statutory", "dividend", "guaranteed", "valuation"]
            .iter()
            .map(|n| basis(n))
            .collect();
        let choice = resolve_outer_loop_set(None, &four, &registry, date).unwrap();
        assert_eq!(
            (choice.basis_name.as_str(), choice.assumption_set.as_str()),
            ("statutory", "statutory_set")
        );
        assert_eq!(choice.source, OuterLoopSource::ProductStatutoryFallback);
        let mut five = four.clone();
        five.push(basis("best_estimate"));
        let choice = resolve_outer_loop_set(None, &five, &registry, date).unwrap();
        assert_eq!(choice.basis_name, "best_estimate");
    }

    fn block(product: &str) -> BlockState {
        let mut state = flexible_engine::PolicyState::with_details(0.0, 100_000.0, 45);
        state.inforce = 1.0;
        BlockState {
            block_id: "B".into(),
            asset_portfolio: AssetPortfolio::new(0.0),
            policies: vec![PolicyStateEntry {
                policy_id: "P1".into(),
                state,
                product_key: format!("{product}_key"),
                product_id: product.into(),
                overrides: flexible_engine::PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: 2_000.0,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                vul_returns: None,
                contract: ContractState::None,
            }],
            credited_rates: BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        }
    }

    /// T-206: a par WL product's block is seeded from its opening entry and
    /// its bundle's spreads; a par WL product with no entry is refused by
    /// name; any other product gets no book.
    #[test]
    fn the_opening_book_is_seeded_or_refused() {
        let spreads = HashMap::from([(
            "PAR".to_string(),
            DividendConfig {
                interest_spread: 0.005,
                accumulation_spread: 0.01,
            },
        )]);
        let opening = HashMap::from([(
            "PAR".to_string(),
            DividendScaleOpening {
                interest_rate: 0.05,
                deposit_rate: 0.04,
                ytd_income: 0.02,
                ..Default::default()
            },
        )]);
        let mut blocks = vec![block("PAR"), block("WL")];
        crate::alm_setup::seed_dividend_scales(&mut blocks, &spreads, &opening).unwrap();
        let book = &blocks[0].dividend_scales["PAR"];
        assert_eq!(book.latest.interest_rate, 0.05);
        assert_eq!((book.deposit_rate_annual, book.ytd.income), (0.04, 0.02));
        assert_eq!(
            (book.interest_spread, book.accumulation_spread),
            (0.005, 0.01)
        );
        assert!(blocks[1].dividend_scales.is_empty());

        let mut blocks = vec![block("PAR")];
        let err = crate::alm_setup::seed_dividend_scales(&mut blocks, &spreads, &HashMap::new())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("'PAR'") && err.contains("par_wl_opening"),
            "{err}"
        );
    }
}
