use super::*;
use crate::assumption_bundle::ExpensesConfig;

#[test]
fn parse_mortality_component_toml() {
    let toml = r#"
name = "standard_mortality_2024"
table = "2024_cso"

[[adjustments]]
name = "Company Experience"
type = "overall_factor"
value = 0.92

[[adjustments]]
name = "Regulatory Margin"
type = "overall_factor"
value = 1.05
"#;

    let config: MortalityComponentConfig = toml::from_str(toml).unwrap();
    assert_eq!(config.name, "standard_mortality_2024");
    assert_eq!(config.body.table, "2024_cso");
    assert_eq!(config.body.adjustments.len(), 2);
}

#[test]
fn parse_lapse_component_toml() {
    // A lapse component is a named `LapseBase`, so a scalar shock is written
    // the way the inline form writes it — as an `overall_factor` adjustment.
    // The old component's bespoke `multiplier` field had no inline equivalent
    // and no shipped file ever set it.
    let toml = r#"
name = "ul_lapse_2024"
table = "lapse"
[[adjustments]]
name  = "Experience"
type  = "overall_factor"
value = 0.85
"#;

    let config: LapseComponentConfig = toml::from_str(toml).unwrap();
    assert_eq!(config.name, "ul_lapse_2024");
    assert_eq!(config.body.table, "lapse");
    assert_eq!(config.body.adjustments.len(), 1);
}

#[test]
fn parse_lapse_component_without_adjustments() {
    let toml = r#"
name = "ul_lapse_base"
table = "lapse_base"
"#;

    let config: LapseComponentConfig = toml::from_str(toml).unwrap();
    assert_eq!(config.name, "ul_lapse_base");
    assert!(config.body.adjustments.is_empty());
}

#[test]
fn parse_expense_component_toml() {
    let toml = r#"
name = "standard_expenses"

[[categories]]
name       = "maintenance"
deferrable = false

[categories.columns.per_policy]
inflate = true
anchor  = "calendar"

[[categories.durations]]
from       = 1
per_policy = 120.0
"#;

    let config: ExpenseComponentConfig = toml::from_str(toml).unwrap();
    assert_eq!(config.name, "standard_expenses");
    assert_eq!(config.body.categories.len(), 1);
    assert!((config.body.categories[0].durations[0].per_policy - 120.0).abs() < 1e-10);
    assert!(!config.body.categories[0].deferrable);
}

#[test]
fn resolved_expenses_from_config() {
    use crate::expense_category::{DurationRow, ExpenseCategory};

    let config = ExpenseComponentConfig {
        name: "test".into(),
        body: ExpensesConfig {
            component: None,
            categories: vec![ExpenseCategory {
                name: "maintenance".into(),
                deferrable: false,
                durations: vec![DurationRow {
                    from: 1,
                    per_policy: 100.0,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        },
    };

    let resolved = ResolvedExpenses::from(&config);
    assert_eq!(resolved.name, "test");
    assert_eq!(resolved.categories.len(), 1);
    assert!((resolved.categories[0].durations[0].per_policy - 100.0).abs() < 1e-10);
    assert!(!resolved.categories[0].deferrable);
}

#[test]
fn an_expense_component_is_categories_and_nothing_else() {
    use crate::expense_category::{DurationRow, ExpenseCategory};

    let config = ExpenseComponentConfig {
        name: "categories".into(),
        body: crate::assumption_bundle::ExpensesConfig {
            component: None,
            categories: vec![ExpenseCategory {
                name: "acquisition".into(),
                deferrable: true,
                durations: vec![DurationRow {
                    from: 1,
                    at_issue: 250.0,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        },
    };
    assert_eq!(config.body.categories.len(), 1);
    assert!(config.body.categories[0].deferrable);
}
