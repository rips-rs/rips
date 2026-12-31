//! Assumption component configuration types.
//!
//! Each component is a standalone, reusable piece of an assumption set.
//! Components are deserialized from TOML files in `data/assumption-components/`.

use serde::Deserialize;

use crate::assumption_bundle::{CreditedRateConfig, ExpensesConfig, LapseBase, MortalityConfig};

/// A named, reusable assumption definition.
///
/// A component **is** a bundle section with a name — nothing more. The body is
/// the bundle's own section type, flattened, so a component file is that
/// section's TOML with `name` added:
///
/// ```toml
/// name  = "standard_mortality_2024"
/// table = "2024_cso"
/// [[adjustments]]
/// name  = "Company Experience"
/// type  = "overall_factor"
/// value = 0.92
/// ```
///
/// # Why a generic rather than five structs
///
/// Each component used to be a hand-written struct parallel to the bundle
/// section it mirrored, and they drifted: a lapse component could not express
/// an adjustment, a credited-rate component could not express a cap or a
/// smoothing lag. A bundle that referenced one would silently have said less
/// than the inline form it replaced.
///
/// Flattening the section type makes that structurally impossible — a
/// component accepts exactly what the section accepts, forever, because it is
/// the same type. The invariant is stated once here instead of five times in
/// review.
#[derive(Debug, Clone)]
pub struct Component<T> {
    /// Unique name, referenced from a bundle section's `component` key.
    pub name: String,
    pub body: T,
}

/// Custom `Deserialize` for `Component<T>` that strips `"name"` and forwards
/// every remaining key directly to `T::deserialize`.
///
/// Unlike `#[serde(flatten)]` (which buffers through `FlatMapDeserializer` and
/// silently ignores `#[serde(deny_unknown_fields)]` on `T`), forwarding the
/// underlying `MapAccess` preserves `T`'s `deny_unknown_fields` enforcement so
/// legacy component keys like `[[items]]` fail loudly at parse time.
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Component<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{self, MapAccess, Visitor};

        struct ComponentVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ComponentVisitor<T> {
            type Value = Component<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a component table with a `name` field")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                struct WithoutName<'a, A> {
                    map: &'a mut A,
                    name: &'a mut Option<String>,
                }

                impl<'de, A: MapAccess<'de>> MapAccess<'de> for WithoutName<'_, A> {
                    type Error = A::Error;

                    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
                    where
                        K: de::DeserializeSeed<'de>,
                    {
                        while let Some(key) = self.map.next_key::<String>()? {
                            if key == "name" {
                                if self.name.is_some() {
                                    return Err(de::Error::duplicate_field("name"));
                                }
                                *self.name = Some(self.map.next_value()?);
                                continue;
                            }
                            let key_de = de::value::StringDeserializer::<Self::Error>::new(key);
                            return seed.deserialize(key_de).map(Some);
                        }
                        Ok(None)
                    }

                    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
                    where
                        V: de::DeserializeSeed<'de>,
                    {
                        self.map.next_value_seed(seed)
                    }
                }

                let mut name: Option<String> = None;
                let body = T::deserialize(de::value::MapAccessDeserializer::new(WithoutName {
                    map: &mut map,
                    name: &mut name,
                }))?;
                // Drain any trailing `name` field if `T::deserialize` stopped early.
                while let Some(key) = map.next_key::<String>()? {
                    if key == "name" {
                        if name.is_some() {
                            return Err(de::Error::duplicate_field("name"));
                        }
                        name = Some(map.next_value()?);
                    } else {
                        let _: de::IgnoredAny = map.next_value()?;
                    }
                }
                let name = name.ok_or_else(|| de::Error::missing_field("name"))?;
                Ok(Component { name, body })
            }
        }

        deserializer.deserialize_map(ComponentVisitor(std::marker::PhantomData))
    }
}

/// Mortality component — a named [`MortalityConfig`], carrying its own
/// `adjustment_order`.
pub type MortalityComponentConfig = Component<MortalityConfig>;

/// Lapse component — a named [`LapseBase`].
///
/// The previous shape carried a scalar `multiplier` that neither shipped file
/// set and the inline form has no equivalent for; a multiplier is expressible
/// as a single `overall_factor` adjustment, which is what `LapseBase` already
/// uses.
pub type LapseComponentConfig = Component<LapseBase>;

/// Expense component — a named [`ExpensesConfig`].
///
/// The previous shape carried four scalars (`per_policy`, `per_unit`,
/// `percent_of_premium`, `inflation_rate`) that predated the row model. Rows
/// are the model; the one shipped file migrates with this change.
pub type ExpenseComponentConfig = Component<ExpensesConfig>;

/// Credited-rate component — a named [`CreditedRateConfig`].
///
/// The previous shape held `rate` and a `strategy: String` and could not
/// express `spread`, `cap`, `smoothing_lag_months`, `indexed` or
/// `inducements`. No component files exist for it yet; the type is here so the
/// section is referenceable on the same terms as the others.
pub type CreditedRateComponentConfig = Component<CreditedRateConfig>;

#[cfg(test)]
mod component_shape_tests {
    use super::super::registry::ComponentRegistry;
    use super::*;

    /// A component file is the bundle section's own TOML with a `name` added.
    /// This is the property that makes a reference safe: the component cannot
    /// express less than the inline form, because it *is* the inline form.
    #[test]
    fn a_component_is_its_section_plus_a_name() {
        let component: MortalityComponentConfig = toml::from_str(
            r#"
name  = "standard_mortality_2024"
table = "2024_cso"
[[adjustments]]
name  = "Company Experience"
type  = "overall_factor"
value = 0.92
"#,
        )
        .expect("component parses");

        let inline: MortalityConfig = toml::from_str(
            r#"
table = "2024_cso"
[[adjustments]]
name  = "Company Experience"
type  = "overall_factor"
value = 0.92
"#,
        )
        .expect("inline section parses");

        assert_eq!(component.name, "standard_mortality_2024");
        assert_eq!(component.body.table, inline.table);
        assert_eq!(component.body.adjustments.len(), inline.adjustments.len());
    }

    /// The fields the old hand-written structs could not express now round-trip,
    /// which is the drift this change exists to close.
    #[test]
    fn components_accept_what_the_old_structs_could_not() {
        // Lapse: adjustments, which LapseComponentConfig had no field for.
        let lapse: LapseComponentConfig = toml::from_str(
            r#"
name  = "ul_lapse_2024"
table = "lapse_simple"
[[adjustments]]
name  = "Experience"
type  = "overall_factor"
value = 0.9
"#,
        )
        .expect("lapse component with adjustments parses");
        assert_eq!(lapse.body.adjustments.len(), 1);

        // Mortality: its own adjustment order, rather than the hardcoded
        // MultiplicativeFirst.
        let mortality: MortalityComponentConfig = toml::from_str(
            r#"
name             = "ordered"
table            = "2024_cso"
adjustment_order = "additive_first"
"#,
        )
        .expect("mortality component with an order parses");
        assert_eq!(
            mortality.body.adjustment_order,
            crate::valuation_assumptions::AdjustmentOrderConfig::AdditiveFirst
        );

        // And the default is the order that was hardcoded, so an inline
        // section that says nothing is unchanged.
        let plain: MortalityConfig = toml::from_str(r#"table = "2024_cso""#).unwrap();
        assert_eq!(
            plain.adjustment_order,
            crate::valuation_assumptions::AdjustmentOrderConfig::MultiplicativeFirst
        );
    }

    /// Five clean-room component files load under the current schema.
    #[test]
    fn the_shipped_component_files_load() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        for (rel, body) in [
            (
                "mortality/standard_2024.toml",
                r#"
name = "standard_mortality_2024"
table = "synth_mort"

[[adjustments]]
name = "Company Experience"
type = "overall_factor"
value = 0.92

[[adjustments]]
name = "Regulatory Margin"
type = "overall_factor"
value = 1.05

[[adjustments]]
name = "Selection Flat Extra"
type = "policy_year_offsets"
offsets = [[1, 0.002], [2, 0.001], [3, 0.0005]]
"#,
            ),
            (
                "mortality/conservative_2024.toml",
                r#"
name = "conservative_mortality_2024"
table = "synth_mort"

[[adjustments]]
name = "Regulatory Margin"
type = "overall_factor"
value = 1.10
"#,
            ),
            (
                "lapse/ul_family_2024.toml",
                r#"
name = "ul_lapse_2024"
table = "lapse_simple"
"#,
            ),
            (
                "lapse/ul_family_base.toml",
                r#"
name = "ul_lapse_base"
table = "lapse_simple"
"#,
            ),
            (
                "expenses/standard.toml",
                r#"
name = "standard_expenses"

[[categories]]
name       = "maintenance"
deferrable = false

[categories.columns.per_policy]
inflate = true
anchor  = "calendar"

[categories.columns.per_thousand]
inflate = true
anchor  = "calendar"

[[categories.durations]]
from             = 1
per_policy       = 120.0
per_thousand     = 0.25
pct_paid_premium = 0.02
"#,
            ),
        ] {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let registry = ComponentRegistry::from_directory(dir).expect("components load");
        assert_eq!(registry.mortality.len(), 2, "mortality components");
        assert_eq!(registry.lapse.len(), 2, "lapse components");
        assert_eq!(registry.expenses.len(), 1, "expense components");

        // The migrated expense component is a single maintenance category:
        // 120/policy and 0.25/unit annually, 2% of premium per payment.
        let expenses = registry
            .expenses
            .get("standard_expenses")
            .expect("standard_expenses");
        assert_eq!(expenses.body.categories.len(), 1);
        assert!(expenses.body.categories.iter().all(|c| !c.deferrable));

        // The mortality component carries three adjustments: a 0.92 company
        // experience factor, a 1.05 regulatory margin, and a duration-varying
        // additive "Selection Flat Extra". The mix of multiplicative and
        // additive is exactly why a component has to carry its own
        // `adjustment_order` — the two orders give different rates.
        let mort = registry
            .mortality
            .get("standard_mortality_2024")
            .expect("standard_mortality_2024");
        assert_eq!(mort.body.adjustments.len(), 3);
        assert_eq!(
            mort.body.adjustment_order,
            crate::valuation_assumptions::AdjustmentOrderConfig::MultiplicativeFirst,
            "the file states no order, so it takes the default the bundle path hardcoded"
        );
    }
}
