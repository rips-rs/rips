//! The `[products.<CODE>]` declaration of a fixed deferred annuity
//! (`spec/fixed-annuity` D-2, REQ-301): `kind = "fixed_annuity"` plus its
//! `params`, read the way the variable annuity's template is read. Its
//! refusals (REQ-209) run here, at load, because the driver's month-1
//! validation never fires for an in-force contract.

use std::sync::Arc;

use chrono::NaiveDate;

use crate::error::{ActuarialError, ActuarialResult};
use crate::product::mappings::ProductSection;
use crate::product::{
    AssumptionSet, CashFlowCategory, PolicyInputs, ProductDefinition, ProductKinds,
    ProductProjection,
};

use super::deferred::{Crediting, DeferredAnnuitySpec, MgsvTerms};

/// The `kind` name this product answers to in `config/product_mappings.toml`.
pub const KIND: &str = "fixed_annuity";

/// The keys a variable annuity declares and a fixed annuity must not: a
/// contract charge, a rider or a separate account (REQ-209).
const REFUSED: [&str; 10] = [
    "me_rate",
    "admin_rate",
    "gmdb",
    "glwb",
    "gmab",
    "gmmb",
    "gmib",
    "investment_option",
    "allocation",
    "rebalancing",
];

/// A fixed annuity as its mapping section declares it: everything on the spec
/// but the issue age, which is the affinity cell's. Rates are annual.
#[derive(Debug, Clone, PartialEq)]
pub struct FixedAnnuityTemplate {
    pub product_code: String,
    /// The rate locked at issue for the guarantee period, new business.
    pub declared_rate: f64,
    /// The guaranteed minimum interest rate.
    pub gmir: f64,
    pub guarantee_years: u32,
    /// The MGSV's nonforfeiture rate (REQ-204).
    pub nonforfeiture_rate: f64,
    pub surrender_charge: Vec<f64>,
    pub free_withdrawal_pct: f64,
}

impl FixedAnnuityTemplate {
    /// The template a mapping section declares, or `None` when its `kind` is
    /// not a fixed annuity. A bad parameter is an error naming the product
    /// and the parameter.
    pub fn from_section(code: &str, section: &ProductSection) -> ActuarialResult<Option<Self>> {
        if section.kind != KIND {
            return Ok(None);
        }
        let bad = |what: String| ActuarialError::MissingData(format!("product '{code}': {what}"));
        let number = |v: &toml::Value, name: &str| -> ActuarialResult<f64> {
            v.as_float()
                .or_else(|| v.as_integer().map(|i| i as f64))
                .ok_or_else(|| bad(format!("parameter '{name}' must be a number")))
        };
        let required = |name: &str| -> ActuarialResult<f64> {
            let v = section
                .params
                .get(name)
                .ok_or_else(|| bad(format!("parameter '{name}' is required")))?;
            number(v, name)
        };
        if let Some(key) = REFUSED.iter().find(|k| section.params.contains_key(**k)) {
            return Err(bad(format!(
                "parameter '{key}' is a variable annuity's; a fixed annuity declares no \
                 contract charge, rider or separate account"
            )));
        }

        let guarantee_years = {
            let n = required("guarantee_years")?;
            if n.fract() != 0.0 || !(0.0..=100.0).contains(&n) {
                return Err(bad(format!(
                    "guarantee_years {n} is not a whole number of years"
                )));
            }
            n as u32
        };
        let free_withdrawal_pct = match section.params.get("free_withdrawal_pct") {
            Some(v) => number(v, "free_withdrawal_pct")?,
            None => 0.10,
        };
        let surrender_charge = match section.params.get("surrender_charge") {
            Some(v) => v
                .as_array()
                .ok_or_else(|| bad("parameter 'surrender_charge' must be an array".into()))?
                .iter()
                .map(|i| number(i, "surrender_charge"))
                .collect::<ActuarialResult<Vec<f64>>>()?,
            None => Vec::new(),
        };
        let template = Self {
            product_code: code.to_string(),
            declared_rate: required("declared_rate")?,
            gmir: required("gmir")?,
            guarantee_years,
            nonforfeiture_rate: required("nonforfeiture_rate")?,
            surrender_charge,
            free_withdrawal_pct,
        };
        // REQ-209's refusals, at load rather than at the first step.
        template
            .spec_for(0)
            .validate()
            .map_err(|e| bad(e.to_string()))?;
        Ok(Some(template))
    }

    /// The spec for one affinity cell.
    pub fn spec_for(&self, issue_age: u32) -> DeferredAnnuitySpec {
        DeferredAnnuitySpec {
            product_code: self.product_code.clone(),
            issue_age,
            me_rate: 0.0,
            admin_rate: 0.0,
            surrender_charge: self.surrender_charge.clone(),
            free_withdrawal_pct: self.free_withdrawal_pct,
            gmdb: None,
            glwb: None,
            gmab: None,
            gmmb: None,
            gmib: None,
            crediting: Crediting::Declared {
                declared_rate: self.declared_rate,
                gmir: self.gmir,
                guarantee_years: self.guarantee_years,
            },
            floor: Some(MgsvTerms {
                nonforfeiture_rate: self.nonforfeiture_rate,
            }),
        }
    }
}

/// The `ProductDefinition` the product library builds for a fixed annuity
/// section, so a mapping file that declares one still loads on the
/// `ProjectionEngine` path, as the VA's does. It projects on the block path
/// only.
pub struct FixedAnnuityDefinition {
    product_code: String,
}

impl ProductDefinition for FixedAnnuityDefinition {
    fn product_code(&self) -> &str {
        &self.product_code
    }

    fn product_name(&self) -> &str {
        "Fixed Annuity"
    }

    fn description(&self) -> &str {
        "Fixed deferred annuity (declared rate, MGSV floor) on the deferred-annuity family; \
         projected by the block march"
    }

    fn create_projection(
        &self,
        _policy: &PolicyInputs,
        _assumptions: &dyn AssumptionSet,
        _start_date: NaiveDate,
    ) -> ActuarialResult<Box<dyn ProductProjection>> {
        Err(ActuarialError::Validation(format!(
            "product '{}': a fixed annuity projects on the block path (rips-engine run), not \
             the policy projection engine",
            self.product_code
        )))
    }

    fn cash_flow_categories(&self) -> Vec<CashFlowCategory> {
        vec![
            CashFlowCategory::PremiumReceived,
            CashFlowCategory::DeathClaim,
            CashFlowCategory::SurrenderBenefit,
        ]
    }
}

/// Register the `fixed_annuity` kind (REQ-301).
pub fn register_kind(kinds: &mut ProductKinds) {
    kinds.register(KIND, |code, section| {
        // The template's refusals apply at load (REQ-209).
        FixedAnnuityTemplate::from_section(code, section)?;
        Ok(Arc::new(FixedAnnuityDefinition {
            product_code: code.to_string(),
        }) as Arc<dyn ProductDefinition>)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// lifelib `MYGA_US_S` point 1 as JIPF declares it, less its MVA and
    /// renewal extras.
    const SECTION: &str = r#"
kind = "fixed_annuity"
inforce_types = ["FixedAnnuity"]

[params]
declared_rate = 0.0445
gmir = 0.0025
guarantee_years = 5
nonforfeiture_rate = 0.028
surrender_charge = [0.09, 0.08, 0.07, 0.06, 0.05]
free_withdrawal_pct = 0.10
"#;

    fn section(toml: &str) -> ProductSection {
        toml::from_str(toml).unwrap()
    }

    fn refusal(toml: &str) -> String {
        FixedAnnuityTemplate::from_section("FA_TEST", &section(toml))
            .expect_err("refused")
            .to_string()
    }

    #[test]
    fn a_fixed_annuity_section_becomes_its_spec() {
        let t = FixedAnnuityTemplate::from_section("MYGA_US_S", &section(SECTION))
            .unwrap()
            .expect("a fixed annuity");
        let spec = t.spec_for(60);
        assert_eq!(
            spec.crediting,
            Crediting::Declared {
                declared_rate: 0.0445,
                gmir: 0.0025,
                guarantee_years: 5,
            }
        );
        assert_eq!(
            spec.floor,
            Some(MgsvTerms {
                nonforfeiture_rate: 0.028
            })
        );
        assert_eq!(spec.surrender_charge, vec![0.09, 0.08, 0.07, 0.06, 0.05]);
        assert_eq!(spec.free_withdrawal_pct, 0.10);
        assert_eq!((spec.me_rate, spec.admin_rate), (0.0, 0.0));
        assert!(spec.gmdb.is_none() && spec.glwb.is_none());
        assert_eq!(spec.issue_age, 60);
    }

    #[test]
    fn another_kind_is_not_a_fixed_annuity() {
        let va = SECTION.replace("fixed_annuity", "variable_annuity");
        assert!(
            FixedAnnuityTemplate::from_section("VA", &section(&va))
                .unwrap()
                .is_none()
        );
    }

    /// REQ-209, one refusal per term, each naming the product and the term.
    #[test]
    fn the_refusals_name_the_product_and_the_term() {
        let with = |from: &str, to: &str| SECTION.replace(from, to);
        for (toml, term) in [
            (
                with("declared_rate = 0.0445", "declared_rate = -0.01"),
                "declared_rate",
            ),
            (with("gmir = 0.0025", "gmir = -0.001"), "gmir"),
            (
                with("guarantee_years = 5", "guarantee_years = 0"),
                "guarantee_years",
            ),
            (
                with("guarantee_years = 5", "guarantee_years = 2.5"),
                "guarantee_years",
            ),
            (
                with("nonforfeiture_rate = 0.028", "nonforfeiture_rate = -0.01"),
                "nonforfeiture_rate",
            ),
            (with("0.09, 0.08", "1.2, 0.08"), "surrender charge"),
            (
                with("free_withdrawal_pct = 0.10", "free_withdrawal_pct = 1.5"),
                "free_withdrawal_pct",
            ),
            (with("gmir = 0.0025\n", ""), "gmir"),
            (format!("{SECTION}me_rate = 0.012\n"), "me_rate"),
            (format!("{SECTION}[params.gmdb]\nelected = true\n"), "gmdb"),
            (format!("{SECTION}[params.gmab]\nelected = true\n"), "gmab"),
            (format!("{SECTION}[params.gmmb]\nelected = true\n"), "gmmb"),
            (format!("{SECTION}[params.gmib]\nelected = true\n"), "gmib"),
            (
                format!(
                    "{SECTION}[[params.investment_option]]\nclass = \"Equity\"\nreturn = 0.08\n"
                ),
                "investment_option",
            ),
        ] {
            let err = refusal(&toml);
            assert!(
                err.contains("FA_TEST") && err.contains(term),
                "expected a refusal naming FA_TEST and '{term}', got: {err}"
            );
        }
    }
}
