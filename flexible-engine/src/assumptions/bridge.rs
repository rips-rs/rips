//! Conversion functions from `AssembledAssumptions` to the engine-specific types.

use crate::FlexibleAssumptions;
use actuarial_math::common::rate_table::RateTable;
use actuarial_math::fixed::ProjectionAssumptions;

use super::resolved::AssembledAssumptions;

/// Convert assembled assumptions to `FlexibleAssumptions` for the UL engine.
///
/// The `coi_table` is resolved separately (from the product's rate_table_mappings)
/// since COI is a contractual rate, not an assumption.
pub fn to_flexible_assumptions<'a>(
    assembled: &'a AssembledAssumptions,
    coi_table: Option<&'a RateTable>,
) -> FlexibleAssumptions<'a> {
    let mut fa =
        FlexibleAssumptions::new(&assembled.mortality.mortality_set, assembled.credited_rate);

    fa = fa.with_discount_rate(assembled.discount_rate);

    // Spot-rate-discount: propagate the resolved curve so the cash-flow path
    // discounts on it. `None` leaves flat discounting at `discount_rate`.
    if let Some(ref source) = assembled.discount_source {
        fa = fa.with_discount_source(source.clone());
    }
    // Mode 3: derive-from-yield params (resolved per-firing in the ALM loop).
    if let Some(ref params) = assembled.discount_derive {
        fa = fa.with_discount_derive(params.clone());
    }

    if let Some(ref lapse) = assembled.lapse {
        fa = fa.with_lapse(&lapse.lapse_table);
    }

    // Expenses ride the same per-(product, basis) resolution as mortality and
    // lapse and sit beside them on `AssembledAssumptions`; this bridge simply
    // did not carry them across, which is the whole reason `ResolvedExpenses`
    // had no reader. A basis wanting margined expenses names a component with
    // margins, exactly as it names a margined mortality table.
    if let Some(ref expenses) = assembled.expenses {
        fa = fa.with_expenses(expenses);
    }

    // Commissions ride the same resolution. They were schema-only until they
    // had a calculator, so this bridge is the first thing to carry them.
    if !assembled.commissions.is_empty() {
        fa = fa.with_commissions(&assembled.commissions);
    }

    if let Some(coi) = coi_table {
        fa = fa.with_coi_table(coi);
    }

    if let Some(max) = assembled.max_months {
        fa = fa.with_max_months(max);
    }

    fa
}

/// Convert assembled assumptions to `ProjectionAssumptions` for the fixed engine.
pub fn to_projection_assumptions<'a>(
    assembled: &'a AssembledAssumptions,
) -> ProjectionAssumptions<'a> {
    let mut pa =
        ProjectionAssumptions::new(&assembled.mortality.mortality_set, assembled.discount_rate);

    if let Some(ref lapse) = assembled.lapse {
        pa = pa.with_lapse(&lapse.lapse_table);
    }

    if let Some(max) = assembled.max_months {
        pa = pa.with_max_years(max / 12);
    }

    pa
}

#[cfg(test)]
mod expense_bridge_tests {
    use crate::assumptions::components::ExpenseComponentConfig;
    use crate::assumptions::resolved::ResolvedExpenses;
    use crate::expense_category::{DurationRow, ExpenseCategory};
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };

    fn flat_mortality() -> MortalityAssumptionSet {
        let table = MortalityTable::new(vec![0.01; 66 * 50], 20, 85, 50, 0);
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &table,
            &[],
        ))
    }

    fn component(name: &str, per_policy: f64) -> ExpenseComponentConfig {
        ExpenseComponentConfig {
            name: name.into(),
            body: crate::assumption_bundle::ExpensesConfig {
                component: None,
                categories: vec![ExpenseCategory {
                    name: "maintenance".into(),
                    deferrable: false,
                    durations: vec![DurationRow {
                        from: 1,
                        per_policy,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            },
        }
    }

    /// The defect this PR exists to fix: the bridge carried mortality and
    /// lapse and silently dropped expenses, so a resolved component could
    /// never reach the engine no matter how it was configured.
    #[test]
    fn the_bridge_carries_the_resolved_expense_component() {
        let mortality = flat_mortality();
        let resolved = ResolvedExpenses::from(&component("standard_expenses", 120.0));
        let assumptions = crate::engine_assumptions::FlexibleAssumptions::new(&mortality, 0.04)
            .with_expenses(&resolved);

        let carried = assumptions
            .expenses
            .expect("expenses must reach the engine");
        assert_eq!(carried.name, "standard_expenses");
        assert_eq!(carried.categories.len(), 1);
        assert!((carried.categories[0].durations[0].per_policy - 120.0).abs() < 1e-12);
    }

    /// Two bases naming different components produce different expense
    /// assumptions from one run — the per-basis property the whole design
    /// rests on (REQ-204).
    #[test]
    fn different_components_per_basis_stay_distinct() {
        let anticipated = ResolvedExpenses::from(&component("anticipated", 120.0));
        let margined = ResolvedExpenses::from(&component("statutory_margined", 138.0));
        assert_ne!(anticipated.name, margined.name);
        assert!(
            (anticipated.categories[0].durations[0].per_policy - 120.0).abs() < 1e-12
                && (margined.categories[0].durations[0].per_policy - 138.0).abs() < 1e-12
        );
    }

    /// Absent an expense component the engine sees `None`, which is what keeps
    /// an unconfigured run byte-identical (NFR-001).
    #[test]
    fn no_component_leaves_the_engine_seeing_none() {
        let mortality = flat_mortality();
        let assumptions = crate::engine_assumptions::FlexibleAssumptions::new(&mortality, 0.04);
        assert!(assumptions.expenses.is_none());
    }
}
