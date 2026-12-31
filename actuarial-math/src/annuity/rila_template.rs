//! The `[products.<CODE>]` declaration of a Registered Index-Linked Annuity
//! (`spec/rila`, issue #158): `kind = "rila"` plus its `params`, read the same
//! way `VaProductTemplate` and `FixedAnnuityTemplate` are read.

use std::sync::Arc;

use chrono::NaiveDate;

use crate::error::{ActuarialError, ActuarialResult};
use crate::product::mappings::ProductSection;
use crate::product::{
    AssumptionSet, CashFlowCategory, PolicyInputs, ProductDefinition, ProductKinds,
    ProductProjection,
};

use super::deferred::{Crediting, DeferredAnnuitySpec, MgsvTerms};
use super::rila::{Ag54Params, RilaCrediting, RilaStrategy};

/// The `kind` name this product answers to in `config/product_mappings.toml`.
pub const KIND: &str = "rila";

/// Keys belonging to variable/fixed annuities that a RILA must not declare.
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

/// A RILA as its mapping section declares it (`kind = "rila"`).
#[derive(Debug, Clone, PartialEq)]
pub struct RilaTemplate {
    pub product_code: String,
    pub crediting: RilaCrediting,
    /// Optional Model #805 MGSV nonforfeiture rate (only active when
    /// `ag54` is `None`; bypassed under AG 54).
    pub nonforfeiture_rate: Option<f64>,
    pub surrender_charge: Vec<f64>,
    pub free_withdrawal_pct: f64,
}

impl RilaTemplate {
    /// Parse a `kind = "rila"` product section, or return `Ok(None)` for other kinds.
    pub fn from_section(code: &str, section: &ProductSection) -> ActuarialResult<Option<Self>> {
        if section.kind != KIND {
            return Ok(None);
        }
        let bad = |what: String| ActuarialError::MissingData(format!("product '{code}': {what}"));
        let number = |v: &toml::Value, name: &str| -> ActuarialResult<f64> {
            v.as_float()
                .or_else(|| v.as_integer().map(|i| i as f64))
                .filter(|x| x.is_finite())
                .ok_or_else(|| bad(format!("parameter '{name}' must be a finite number")))
        };
        let optional_bool = |name: &str, default: bool| -> ActuarialResult<bool> {
            match section.params.get(name) {
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| bad(format!("parameter '{name}' must be a boolean"))),
                None => Ok(default),
            }
        };
        let optional_number = |name: &str| -> ActuarialResult<Option<f64>> {
            match section.params.get(name) {
                Some(v) => Ok(Some(number(v, name)?)),
                None => Ok(None),
            }
        };
        let required_number = |name: &str| -> ActuarialResult<f64> {
            optional_number(name)?.ok_or_else(|| bad(format!("parameter '{name}' is required")))
        };
        let number_array = |name: &str| -> ActuarialResult<Vec<f64>> {
            match section.params.get(name) {
                Some(v) => v
                    .as_array()
                    .ok_or_else(|| bad(format!("parameter '{name}' must be an array")))?
                    .iter()
                    .map(|i| number(i, name))
                    .collect(),
                None => Ok(Vec::new()),
            }
        };

        if let Some(key) = REFUSED.iter().find(|k| section.params.contains_key(**k)) {
            return Err(bad(format!(
                "parameter '{key}' is not supported on a RILA product"
            )));
        }

        let strategy_name = section
            .params
            .get("strategy")
            .and_then(|v| v.as_str())
            .ok_or_else(|| bad("parameter 'strategy' is required (string)".into()))?;
        let cap_opt = optional_number("index_cap")?.or(optional_number("cap")?);
        let strategy = match strategy_name.to_ascii_lowercase().as_str() {
            "buffer_cap" => RilaStrategy::BufferCap {
                cap: cap_opt,
                buffer: required_number("buffer")?,
            },
            "floor_cap" => RilaStrategy::FloorCap {
                cap: cap_opt,
                floor: required_number("floor")?,
            },
            "buffer_step" => {
                let step_rate = optional_number("step_rate")?.or(cap_opt).ok_or_else(|| {
                    bad("buffer_step requires 'step_rate' (or 'index_cap')".into())
                })?;
                RilaStrategy::BufferStep {
                    step_rate,
                    buffer: required_number("buffer")?,
                }
            }
            "buffer_edge" => {
                let edge_rate = optional_number("edge_rate")?.or(cap_opt).ok_or_else(|| {
                    bad("buffer_edge requires 'edge_rate' (or 'index_cap')".into())
                })?;
                RilaStrategy::BufferEdge {
                    edge_rate,
                    buffer: required_number("buffer")?,
                }
            }
            other => {
                return Err(bad(format!(
                    "strategy '{other}' is not buffer_cap, floor_cap, buffer_step or buffer_edge"
                )));
            }
        };

        let term_years = match optional_number("term_years")? {
            Some(n) => {
                if n.fract() != 0.0 || !(1.0..=30.0).contains(&n) {
                    return Err(bad(format!(
                        "term_years {n} must be a whole number in [1, 30]"
                    )));
                }
                n as u32
            }
            None => 1,
        };
        let rop_death = optional_bool("rop_death", true)?;
        let rop_max_age = match optional_number("rop_max_age")? {
            Some(n) => {
                if n.fract() != 0.0 || !(0.0..=120.0).contains(&n) {
                    return Err(bad(format!("rop_max_age {n} is not a valid age")));
                }
                n as u32
            }
            None => 80,
        };

        let ag54_interim = optional_bool("ag54_interim", false)?;
        let ag54 = if ag54_interim {
            let defaults = Ag54Params::default();
            let transfer_period_months = match optional_number("transfer_period_months")? {
                Some(n) => {
                    if n.fract() != 0.0 || !(0.0..=360.0).contains(&n) {
                        return Err(bad(format!(
                            "transfer_period_months {n} is not a valid month count"
                        )));
                    }
                    n as u32
                }
                None => defaults.transfer_period_months,
            };
            Some(Ag54Params {
                vol: optional_number("vol")?.unwrap_or(defaults.vol),
                div_yield: optional_number("div_yield")?.unwrap_or(defaults.div_yield),
                mvr: optional_number("mvr")?.unwrap_or(defaults.mvr),
                trading_cost_kappa: optional_number("trading_cost_kappa")?
                    .unwrap_or(defaults.trading_cost_kappa),
                transfer_period_months,
            })
        } else {
            None
        };

        let nonforfeiture_rate =
            optional_number("nonforfeiture_rate")?.or(optional_number("gmsv_rate")?);
        let surrender_charge = number_array("surrender_charge")?;
        let free_withdrawal_pct = optional_number("free_withdrawal_pct")?.unwrap_or(0.10);
        let index_returns = number_array("index_returns")?;
        let monthly_index_returns = number_array("monthly_index_returns")?;

        let template = Self {
            product_code: code.to_string(),
            crediting: RilaCrediting {
                strategy,
                term_years,
                rop_death,
                rop_max_age,
                ag54,
                index_returns,
                monthly_index_returns,
            },
            nonforfeiture_rate,
            surrender_charge,
            free_withdrawal_pct,
        };
        template
            .spec_for(0)
            .validate()
            .map_err(|e| bad(e.to_string()))?;
        Ok(Some(template))
    }

    /// Build a `DeferredAnnuitySpec` for one affinity cell.
    pub fn spec_for(&self, issue_age: u32) -> DeferredAnnuitySpec {
        // Under AG 54 (`ag54.is_some()`), Model #805 MGSV is bypassed (`spec/rila` REQ-105).
        let floor = if self.crediting.ag54.is_some() {
            None
        } else {
            self.nonforfeiture_rate.map(|r| MgsvTerms {
                nonforfeiture_rate: r,
            })
        };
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
            crediting: Crediting::IndexLinked(self.crediting.clone()),
            floor,
        }
    }
}

/// `ProductDefinition` stub so `ProductLibrary` loads `kind = "rila"` sections
/// (projected on the block path, as VA and FA are).
pub struct RilaDefinition {
    product_code: String,
}

impl ProductDefinition for RilaDefinition {
    fn product_code(&self) -> &str {
        &self.product_code
    }

    fn product_name(&self) -> &str {
        "Registered Index-Linked Annuity"
    }

    fn description(&self) -> &str {
        "Registered index-linked annuity (RILA / ILVA) on the deferred-annuity family; \
         projected by the block march"
    }

    fn create_projection(
        &self,
        _policy: &PolicyInputs,
        _assumptions: &dyn AssumptionSet,
        _start_date: NaiveDate,
    ) -> ActuarialResult<Box<dyn ProductProjection>> {
        Err(ActuarialError::Validation(format!(
            "product '{}': a RILA projects on the block path (rips-engine run), not \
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

/// Register the `"rila"` product kind (`spec/rila`, issue #158).
pub fn register_kind(kinds: &mut ProductKinds) {
    kinds.register(KIND, |code, section| {
        RilaTemplate::from_section(code, section)?;
        Ok(Arc::new(RilaDefinition {
            product_code: code.to_string(),
        }))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rila_rejects_non_bool_flags_and_rebalancing() {
        let toml_bad_bool = r#"
kind = "rila"
[params]
strategy = "buffer_cap"
buffer = 0.10
cap = 0.15
rop_death = "no"
"#;
        let sec: ProductSection = toml::from_str(toml_bad_bool).unwrap();
        let err = RilaTemplate::from_section("RILA_BAD", &sec)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("rop_death") && err.contains("boolean"),
            "{err}"
        );

        let toml_rebal = r#"
kind = "rila"
[params]
strategy = "buffer_cap"
buffer = 0.10
cap = 0.15
rebalancing = "annual"
"#;
        let sec: ProductSection = toml::from_str(toml_rebal).unwrap();
        let err = RilaTemplate::from_section("RILA_REBAL", &sec)
            .unwrap_err()
            .to_string();
        assert!(err.contains("rebalancing"), "{err}");
    }
}
