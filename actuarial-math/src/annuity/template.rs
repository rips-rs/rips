//! The `[products.<CODE>]` declaration of a variable annuity
//! (`spec/variable-annuity` FR-1, D-4): `kind = "variable_annuity"` plus its
//! `params`, read the way a fixed product's template is read.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::NaiveDate;

use crate::error::{ActuarialError, ActuarialResult};
use crate::product::mappings::ProductSection;
use crate::product::{
    AssumptionSet, CashFlowCategory, PolicyInputs, ProductDefinition, ProductKinds,
    ProductProjection,
};
use crate::scenario::AssetClass;

use super::deferred::{
    BenefitBaseGrowth, Crediting, DeferredAnnuitySpec, FeeBasis, FeeFrequency, GlwbSpec, GmabSpec,
    GmdbSpec, GmibSettlement, GmibSpec, GmmbSpec, RebalancingCadence, SeparateAccountOption,
};

/// The `kind` name this product answers to in `config/product_mappings.toml`.
pub const KIND: &str = "variable_annuity";

/// A variable annuity as its mapping section declares it: everything on the
/// spec but the issue age, which is the affinity cell's, plus the
/// new-business allocation.
#[derive(Debug, Clone, PartialEq)]
pub struct VaProductTemplate {
    pub product_code: String,
    pub me_rate: f64,
    pub admin_rate: f64,
    pub surrender_charge: Vec<f64>,
    pub free_withdrawal_pct: f64,
    pub gmdb: Option<GmdbSpec>,
    /// The GLWB/GMWB rider as declared; `None` is not elected.
    pub glwb: Option<GlwbSpec>,
    /// The GMAB rider as declared; `None` is not elected (`spec/va-rider-extensions` FR-5).
    pub gmab: Option<GmabSpec>,
    /// The GMMB rider as declared; `None` is not elected (`spec/va-rider-extensions` FR-6).
    pub gmmb: Option<GmmbSpec>,
    /// The GMIB rider as declared; `None` is not elected (`spec/va-rider-extensions` FR-7).
    pub gmib: Option<GmibSpec>,
    pub options: Vec<SeparateAccountOption>,
    /// The allocation a new-business policy takes (FR-8).
    pub default_allocation: HashMap<AssetClass, f64>,
    /// **`spec/separate-account-rebalancing` D-1** — how often the split is
    /// reset to `default_allocation`. A section that states nothing declares
    /// `Monthly`, which is what every product did before the key existed.
    pub rebalancing: RebalancingCadence,
}

impl VaProductTemplate {
    /// The template a mapping section declares, or `None` when its `kind` is
    /// not a variable annuity. A VA section with a bad parameter is an error
    /// naming the product and the parameter.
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
        let optional_bool = |table: &toml::map::Map<String, toml::Value>,
                             key: &str,
                             full_name: &str,
                             default: bool|
         -> ActuarialResult<bool> {
            match table.get(key) {
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| bad(format!("parameter '{full_name}' must be a boolean"))),
                None => Ok(default),
            }
        };
        let required = |name: &str| -> ActuarialResult<&toml::Value> {
            section
                .params
                .get(name)
                .ok_or_else(|| bad(format!("parameter '{name}' is required")))
        };

        let me_rate = number(required("me_rate")?, "me_rate")?;
        let admin_rate = match section.params.get("admin_rate") {
            Some(v) => number(v, "admin_rate")?,
            None => 0.0,
        };
        let free_withdrawal_pct = match section.params.get("free_withdrawal_pct") {
            Some(v) => number(v, "free_withdrawal_pct")?,
            None => 0.10,
        };
        let surrender_charge = match section.params.get("surrender_charge") {
            Some(v) => {
                let items = v
                    .as_array()
                    .ok_or_else(|| bad("parameter 'surrender_charge' must be an array".into()))?;
                items
                    .iter()
                    .map(|i| number(i, "surrender_charge"))
                    .collect::<ActuarialResult<Vec<f64>>>()?
            }
            None => Vec::new(),
        };
        let parse_fee_frequency = |t: &toml::map::Map<String, toml::Value>,
                                   prefix: &str,
                                   default: FeeFrequency|
         -> ActuarialResult<FeeFrequency> {
            match t.get("fee_frequency") {
                Some(f) => {
                    let name = f
                        .as_str()
                        .ok_or_else(|| bad(format!("{prefix}.fee_frequency must be a string")))?;
                    FeeFrequency::parse(name).ok_or_else(|| {
                        bad(format!(
                            "{prefix}.fee_frequency '{name}' is not monthly, quarterly or annual"
                        ))
                    })
                }
                None => Ok(default),
            }
        };
        let parse_fee_basis =
            |t: &toml::map::Map<String, toml::Value>, prefix: &str| -> ActuarialResult<FeeBasis> {
                match t.get("fee_basis") {
                    Some(f) => {
                        let name = f
                            .as_str()
                            .ok_or_else(|| bad(format!("{prefix}.fee_basis must be a string")))?;
                        FeeBasis::parse(name).ok_or_else(|| {
                            bad(format!(
                                "{prefix}.fee_basis '{name}' is not benefit_base or account_value"
                            ))
                        })
                    }
                    None => Ok(FeeBasis::default()),
                }
            };
        let parse_opt_age = |t: &toml::map::Map<String, toml::Value>,
                             key: &str,
                             prefix: &str|
         -> ActuarialResult<Option<u32>> {
            match t.get(key) {
                Some(v) => {
                    let n = number(v, &format!("{prefix}.{key}"))?;
                    if !(0.0..=120.0).contains(&n) {
                        return Err(bad(format!("{prefix}.{key} {n} is not an age")));
                    }
                    Ok(Some(n as u32))
                }
                None => Ok(None),
            }
        };
        let parse_growth = |t: &toml::map::Map<String, toml::Value>,
                            prefix: &str|
         -> ActuarialResult<BenefitBaseGrowth> {
            let Some(v) = t.get("growth") else {
                return Ok(BenefitBaseGrowth::ReturnOfPremium);
            };
            if let Some(s) = v.as_str() {
                return match s.to_ascii_lowercase().as_str() {
                    "return_of_premium" | "rop" => Ok(BenefitBaseGrowth::ReturnOfPremium),
                    "step_up" => Ok(BenefitBaseGrowth::StepUp {
                        frequency: FeeFrequency::Annual,
                        stop_age: None,
                    }),
                    other => Err(bad(format!(
                        "{prefix}.growth '{other}' requires a table or one of return_of_premium, step_up"
                    ))),
                };
            }
            let gt = v
                .as_table()
                .ok_or_else(|| bad(format!("{prefix}.growth must be a string or table")))?;
            let kind = gt
                .get("kind")
                .and_then(|k| k.as_str())
                .ok_or_else(|| bad(format!("{prefix}.growth.kind is required")))?;
            let gp = format!("{prefix}.growth");
            let cap_multiple = match gt.get("cap_multiple") {
                Some(c) => Some(number(c, &format!("{gp}.cap_multiple"))?),
                None => None,
            };
            let stop_age = parse_opt_age(gt, "stop_age", &gp)?;
            let stop_on_withdrawal = optional_bool(
                gt,
                "stop_on_withdrawal",
                &format!("{gp}.stop_on_withdrawal"),
                false,
            )?;
            match kind.to_ascii_lowercase().as_str() {
                "return_of_premium" | "rop" => Ok(BenefitBaseGrowth::ReturnOfPremium),
                "roll_up" => {
                    let rate_val = gt
                        .get("rate")
                        .ok_or_else(|| bad(format!("{gp}.rate is required for roll_up")))?;
                    let rate = number(rate_val, &format!("{gp}.rate"))?;
                    Ok(BenefitBaseGrowth::RollUp {
                        rate,
                        cap_multiple,
                        stop_age,
                        stop_on_withdrawal,
                    })
                }
                "step_up" => {
                    let frequency = match gt.get("frequency") {
                        Some(f) => {
                            let name = f
                                .as_str()
                                .ok_or_else(|| bad(format!("{gp}.frequency must be a string")))?;
                            FeeFrequency::parse(name).ok_or_else(|| {
                                bad(format!(
                                    "{gp}.frequency '{name}' is not monthly, quarterly or annual"
                                ))
                            })?
                        }
                        None => FeeFrequency::Annual,
                    };
                    Ok(BenefitBaseGrowth::StepUp {
                        frequency,
                        stop_age,
                    })
                }
                "greater_of" => {
                    let rate_val = gt
                        .get("rollup_rate")
                        .or_else(|| gt.get("rate"))
                        .ok_or_else(|| {
                            bad(format!("{gp}.rollup_rate is required for greater_of"))
                        })?;
                    let rollup_rate = number(rate_val, &format!("{gp}.rollup_rate"))?;
                    Ok(BenefitBaseGrowth::GreaterOf {
                        rollup_rate,
                        cap_multiple,
                        stop_age,
                        stop_on_withdrawal,
                    })
                }
                other => Err(bad(format!(
                    "{gp}.kind '{other}' is not return_of_premium, roll_up, step_up or greater_of"
                ))),
            }
        };

        let gmdb = match section.params.get("gmdb") {
            Some(v) => {
                let t = v
                    .as_table()
                    .ok_or_else(|| bad("parameter 'gmdb' must be a table".into()))?;
                let elected = optional_bool(t, "elected", "gmdb.elected", false)?;
                if !elected {
                    None
                } else {
                    let fee_rate = match t.get("fee_rate") {
                        Some(f) => number(f, "gmdb.fee_rate")?,
                        None => 0.0,
                    };
                    let fee_frequency = parse_fee_frequency(t, "gmdb", FeeFrequency::Monthly)?;
                    let fee_basis = parse_fee_basis(t, "gmdb")?;
                    let growth = parse_growth(t, "gmdb")?;
                    Some(GmdbSpec {
                        fee_rate,
                        fee_frequency,
                        fee_basis,
                        growth,
                    })
                }
            }
            None => None,
        };
        // `[params.glwb]` — the guaranteed lifetime / finite-balance withdrawal
        // benefit (`spec/glwb-rider` FR-1, `spec/va-rider-extensions` FR-1..FR-3).
        let glwb = match section.params.get("glwb") {
            Some(v) => {
                let t = v
                    .as_table()
                    .ok_or_else(|| bad("parameter 'glwb' must be a table".into()))?;
                let elected = optional_bool(t, "elected", "glwb.elected", false)?;
                if !elected {
                    None
                } else {
                    let fee_rate = match t.get("fee_rate") {
                        Some(f) => number(f, "glwb.fee_rate")?,
                        None => 0.0,
                    };
                    let fee_frequency = parse_fee_frequency(t, "glwb", FeeFrequency::default())?;
                    let fee_basis = parse_fee_basis(t, "glwb")?;
                    let growth = parse_growth(t, "glwb")?;
                    let finite_balance =
                        optional_bool(t, "finite_balance", "glwb.finite_balance", false)?;
                    let age = |key: &str| -> ActuarialResult<u32> {
                        let v = t
                            .get(key)
                            .ok_or_else(|| bad(format!("glwb.{key} is required")))?;
                        let n = number(v, key)?;
                        if !(0.0..=120.0).contains(&n) {
                            return Err(bad(format!("glwb.{key} {n} is not an age")));
                        }
                        Ok(n as u32)
                    };
                    let for_life_min_age = if finite_balance && !t.contains_key("for_life_min_age")
                    {
                        120
                    } else {
                        age("for_life_min_age")?
                    };
                    let gawa_grid = {
                        let rows = t
                            .get("gawa")
                            .and_then(|g| g.as_array())
                            .ok_or_else(|| bad("glwb.gawa must be an array of tables".into()))?;
                        let mut out = Vec::with_capacity(rows.len());
                        for row in rows {
                            let r = row
                                .as_table()
                                .ok_or_else(|| bad("each glwb.gawa row is a table".into()))?;
                            let age_from = number(
                                r.get("age_from")
                                    .ok_or_else(|| bad("glwb.gawa.age_from is required".into()))?,
                                "glwb.gawa.age_from",
                            )? as u32;
                            let pct = number(
                                r.get("pct")
                                    .ok_or_else(|| bad("glwb.gawa.pct is required".into()))?,
                                "glwb.gawa.pct",
                            )?;
                            out.push((age_from, pct));
                        }
                        out
                    };
                    Some(GlwbSpec {
                        fee_rate,
                        fee_frequency,
                        fee_basis,
                        growth,
                        finite_balance,
                        withdrawal_start_age: age("withdrawal_start_age")?,
                        for_life_min_age,
                        gawa_grid,
                    })
                }
            }
            None => None,
        };

        let parse_term_years =
            |t: &toml::map::Map<String, toml::Value>, prefix: &str| -> ActuarialResult<u32> {
                match t.get("default_term_years") {
                    Some(v) => {
                        let n = number(v, &format!("{prefix}.default_term_years"))?;
                        if !(1.0..=100.0).contains(&n) {
                            return Err(bad(format!(
                                "{prefix}.default_term_years {n} outside [1, 100]"
                            )));
                        }
                        Ok(n as u32)
                    }
                    None => Ok(10),
                }
            };

        let gmab = match section.params.get("gmab") {
            Some(v) => {
                let t = v
                    .as_table()
                    .ok_or_else(|| bad("parameter 'gmab' must be a table".into()))?;
                let elected = optional_bool(t, "elected", "gmab.elected", false)?;
                if !elected {
                    None
                } else {
                    let fee_rate = match t.get("fee_rate") {
                        Some(f) => number(f, "gmab.fee_rate")?,
                        None => 0.0,
                    };
                    let fee_frequency = parse_fee_frequency(t, "gmab", FeeFrequency::Annual)?;
                    let fee_basis = parse_fee_basis(t, "gmab")?;
                    let growth = parse_growth(t, "gmab")?;
                    let default_term_years = parse_term_years(t, "gmab")?;
                    let auto_renew = optional_bool(t, "auto_renew", "gmab.auto_renew", false)?;
                    Some(GmabSpec {
                        fee_rate,
                        fee_frequency,
                        fee_basis,
                        growth,
                        default_term_years,
                        auto_renew,
                    })
                }
            }
            None => None,
        };

        let gmmb = match section.params.get("gmmb") {
            Some(v) => {
                let t = v
                    .as_table()
                    .ok_or_else(|| bad("parameter 'gmmb' must be a table".into()))?;
                let elected = optional_bool(t, "elected", "gmmb.elected", false)?;
                if !elected {
                    None
                } else {
                    let fee_rate = match t.get("fee_rate") {
                        Some(f) => number(f, "gmmb.fee_rate")?,
                        None => 0.0,
                    };
                    let fee_frequency = parse_fee_frequency(t, "gmmb", FeeFrequency::Annual)?;
                    let fee_basis = parse_fee_basis(t, "gmmb")?;
                    let growth = parse_growth(t, "gmmb")?;
                    let default_term_years = parse_term_years(t, "gmmb")?;
                    Some(GmmbSpec {
                        fee_rate,
                        fee_frequency,
                        fee_basis,
                        growth,
                        default_term_years,
                    })
                }
            }
            None => None,
        };

        let gmib = match section.params.get("gmib") {
            Some(v) => {
                let t = v
                    .as_table()
                    .ok_or_else(|| bad("parameter 'gmib' must be a table".into()))?;
                let elected = optional_bool(t, "elected", "gmib.elected", false)?;
                if !elected {
                    None
                } else {
                    let fee_rate = match t.get("fee_rate") {
                        Some(f) => number(f, "gmib.fee_rate")?,
                        None => 0.0,
                    };
                    let fee_frequency = parse_fee_frequency(t, "gmib", FeeFrequency::Annual)?;
                    let fee_basis = parse_fee_basis(t, "gmib")?;
                    let growth = parse_growth(t, "gmib")?;
                    let default_term_years = parse_term_years(t, "gmib")?;
                    let guaranteed_rate = match t.get("guaranteed_rate") {
                        Some(r) => number(r, "gmib.guaranteed_rate")?,
                        None => 0.05,
                    };
                    let valuation_discount_rate = match t.get("valuation_discount_rate") {
                        Some(r) => Some(number(r, "gmib.valuation_discount_rate")?),
                        None => None,
                    };
                    let settlement = match t.get("settlement") {
                        Some(s) => {
                            let name = s
                                .as_str()
                                .ok_or_else(|| bad("gmib.settlement must be a string".into()))?;
                            GmibSettlement::parse(name).ok_or_else(|| {
                                bad(format!(
                                    "gmib.settlement '{name}' is not lump_sum_pv or life_annuity_stream"
                                ))
                            })?
                        }
                        None => GmibSettlement::default(),
                    };
                    let election_rate = match t.get("election_rate") {
                        Some(r) => number(r, "gmib.election_rate")?,
                        None => 1.0,
                    };
                    Some(GmibSpec {
                        fee_rate,
                        fee_frequency,
                        fee_basis,
                        growth,
                        default_term_years,
                        guaranteed_rate,
                        valuation_discount_rate,
                        settlement,
                        election_rate,
                    })
                }
            }
            None => None,
        };

        let options = {
            let items = required("investment_option")?.as_array().ok_or_else(|| {
                bad("parameter 'investment_option' must be an array of tables".into())
            })?;
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let t = item
                    .as_table()
                    .ok_or_else(|| bad("each 'investment_option' must be a table".into()))?;
                let class_name = t
                    .get("class")
                    .and_then(|c| c.as_str())
                    .ok_or_else(|| bad("investment_option.class is required".into()))?;
                let class = AssetClass::parse(class_name).ok_or_else(|| {
                    bad(format!(
                        "investment_option.class '{class_name}' is not an asset class"
                    ))
                })?;
                let expense = match t.get("expense") {
                    Some(e) => number(e, "investment_option.expense")?,
                    None => 0.0,
                };
                let gross = number(
                    t.get("return")
                        .ok_or_else(|| bad("investment_option.return is required".into()))?,
                    "investment_option.return",
                )?;
                out.push(SeparateAccountOption {
                    class,
                    expense_annual: expense,
                    gross_return_annual: gross,
                });
            }
            out
        };
        let default_allocation = {
            let t = required("allocation")?
                .as_table()
                .ok_or_else(|| bad("parameter 'allocation' must be a table".into()))?;
            let mut out = HashMap::with_capacity(t.len());
            for (k, v) in t {
                let class = AssetClass::parse(k)
                    .ok_or_else(|| bad(format!("allocation '{k}' is not an asset class")))?;
                out.insert(class, number(v, "allocation")?);
            }
            out
        };

        // `spec/separate-account-rebalancing` T-201. A section that states
        // nothing declares `Monthly`, which is what every product did before
        // the key existed — so the default is byte-identical, not a choice.
        // A value that is not one of the four is REFUSED, naming the product
        // and what it said: `rebalancing = "anual"` silently reading as
        // `Monthly` would give the author the exact opposite of what they
        // asked for, every month, with no signal.
        let rebalancing = match section.params.get("rebalancing") {
            Some(v) => {
                let raw = v
                    .as_str()
                    .ok_or_else(|| bad("parameter 'rebalancing' must be a string".to_string()))?;
                RebalancingCadence::parse(raw).ok_or_else(|| {
                    bad(format!(
                        "rebalancing = '{raw}' is not a cadence; expected one of \
                         monthly, quarterly, annual, never"
                    ))
                })?
            }
            None => RebalancingCadence::default(),
        };

        let template = Self {
            product_code: code.to_string(),
            me_rate,
            admin_rate,
            surrender_charge,
            free_withdrawal_pct,
            gmdb,
            glwb,
            gmab,
            gmmb,
            gmib,
            options,
            default_allocation,
            rebalancing,
        };
        // FR-1's refusals, at load rather than at the first step.
        let probe = template.spec_for(0);
        probe.validate().map_err(|e| bad(e.to_string()))?;
        probe
            .validate_allocation(&template.default_allocation)
            .map_err(|e| bad(e.to_string()))?;
        Ok(Some(template))
    }

    /// The spec for one affinity cell.
    pub fn spec_for(&self, issue_age: u32) -> DeferredAnnuitySpec {
        DeferredAnnuitySpec {
            product_code: self.product_code.clone(),
            issue_age,
            me_rate: self.me_rate,
            admin_rate: self.admin_rate,
            surrender_charge: self.surrender_charge.clone(),
            free_withdrawal_pct: self.free_withdrawal_pct,
            gmdb: self.gmdb,
            glwb: self.glwb.clone(),
            gmab: self.gmab,
            gmmb: self.gmmb,
            gmib: self.gmib,
            crediting: Crediting::SeparateAccount {
                options: self.options.clone(),
                rebalancing: self.rebalancing,
            },
            floor: None,
        }
    }

    /// The menu's gross returns by class, for a `VulReturnAssumption`.
    pub fn gross_returns_by_class(&self) -> HashMap<AssetClass, f64> {
        self.options
            .iter()
            .map(|o| (o.class, o.gross_return_annual))
            .collect()
    }
}

/// The `ProductDefinition` the product library builds for a VA section, so
/// a mapping file that declares one still loads on the `ProjectionEngine`
/// path. A VA projects on the block path only; asking this definition for a
/// projection is an error that says so.
pub struct VaDefinition {
    product_code: String,
    product_name: String,
}

impl ProductDefinition for VaDefinition {
    fn product_code(&self) -> &str {
        &self.product_code
    }

    fn product_name(&self) -> &str {
        &self.product_name
    }

    fn description(&self) -> &str {
        "Variable annuity (accumulation) on the deferred monthly chassis; projected by the block march"
    }

    fn create_projection(
        &self,
        _policy: &PolicyInputs,
        _assumptions: &dyn AssumptionSet,
        _start_date: NaiveDate,
    ) -> ActuarialResult<Box<dyn ProductProjection>> {
        Err(ActuarialError::Validation(format!(
            "product '{}': a variable annuity projects on the block path (rips-engine run), not \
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

/// Register the `variable_annuity` kind.
pub fn register_kind(kinds: &mut ProductKinds) {
    kinds.register(KIND, |code, section| {
        // The template's refusals apply at load, as for any kind.
        VaProductTemplate::from_section(code, section)?;
        Ok(Arc::new(VaDefinition {
            product_code: code.to_string(),
            product_name: "Variable Annuity".to_string(),
        }) as Arc<dyn ProductDefinition>)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECTION: &str = r#"
kind = "variable_annuity"
inforce_types = ["VariableAnnuity"]

[params]
me_rate = 0.0120
admin_rate = 0.0015
surrender_charge = [0.07, 0.06, 0.05, 0.04, 0.03]
free_withdrawal_pct = 0.10

[params.gmdb]
elected = true
fee_rate = 0.0040

[[params.investment_option]]
class = "Equity"
expense = 0.0065
return = 0.08

[[params.investment_option]]
class = "FixedIncome"
expense = 0.0035
return = 0.045

[params.allocation]
Equity = 0.60
FixedIncome = 0.40
"#;

    fn section(toml: &str) -> ProductSection {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn a_va_section_becomes_a_template() {
        let t = VaProductTemplate::from_section("VA_GROWTH", &section(SECTION))
            .unwrap()
            .expect("a VA kind");
        assert_eq!(t.me_rate, 0.0120);
        assert_eq!(t.admin_rate, 0.0015);
        assert_eq!(t.surrender_charge.len(), 5);
        assert_eq!(t.gmdb, Some(GmdbSpec::rop(0.0040)));
        assert_eq!(t.options.len(), 2);
        assert_eq!(t.default_allocation[&AssetClass::Equity], 0.6);
        let spec = t.spec_for(65);
        assert_eq!(spec.issue_age, 65);
        assert_eq!(t.gross_returns_by_class()[&AssetClass::FixedIncome], 0.045);
    }

    /// `spec/glwb-rider` FR-1: the declaration parses, and the grid's
    /// percentage is the last band at or below the attained age.
    #[test]
    fn a_glwb_declaration_parses() {
        let section = section(&format!(
            "{SECTION}\n[params.glwb]\nelected = true\nfee_rate = 0.0125\n\
             fee_frequency = \"quarterly\"\nwithdrawal_start_age = 70\n\
             for_life_min_age = 60\n\
             [[params.glwb.gawa]]\nage_from = 60\npct = 0.0400\n\
             [[params.glwb.gawa]]\nage_from = 65\npct = 0.0555\n\
             [[params.glwb.gawa]]\nage_from = 70\npct = 0.0575\n"
        ));
        let t = VaProductTemplate::from_section("VA_RIDER", &section)
            .unwrap()
            .expect("a VA kind");
        let g = t.glwb.as_ref().expect("the rider is elected");
        assert_eq!(g.fee_rate, 0.0125);
        assert_eq!(g.fee_frequency, FeeFrequency::Quarterly);
        assert_eq!(g.withdrawal_start_age, 70);
        assert_eq!(g.for_life_min_age, 60);

        // The band at or below the age, held above the last band.
        assert_eq!(g.gawa_pct_at(60), 0.0400);
        assert_eq!(g.gawa_pct_at(64), 0.0400);
        assert_eq!(g.gawa_pct_at(65), 0.0555);
        assert_eq!(g.gawa_pct_at(70), 0.0575);
        assert_eq!(g.gawa_pct_at(95), 0.0575, "held above the last band");
        assert_eq!(g.gawa_pct_at(20), 0.0, "below the first band: nothing");

        // The fee period: quarterly is contract months 1, 4, 7, 10, 13 ...
        assert!(g.fee_frequency.falls_due(1));
        assert!(!g.fee_frequency.falls_due(2));
        assert!(g.fee_frequency.falls_due(4));
        assert!(g.fee_frequency.falls_due(13));
        assert_eq!(g.fee_frequency.per_year(), 4.0);
    }

    /// `elected = false`, or no section at all, is not elected — which is
    /// every product shipped today.
    #[test]
    fn a_glwb_that_is_not_elected_attaches_nothing() {
        let t = VaProductTemplate::from_section("VA_GROWTH", &section(SECTION))
            .unwrap()
            .unwrap();
        assert!(t.glwb.is_none(), "no [params.glwb] at all");

        let off = section(&format!(
            "{SECTION}\n[params.glwb]\nelected = false\nwithdrawal_start_age = 70\n\
             for_life_min_age = 60\n[[params.glwb.gawa]]\nage_from = 60\npct = 0.04\n"
        ));
        assert!(
            VaProductTemplate::from_section("VA_OFF", &off)
                .unwrap()
                .unwrap()
                .glwb
                .is_none()
        );
    }

    /// FR-1's refusals, each naming what is wrong.
    #[test]
    fn a_bad_glwb_declaration_is_refused() {
        let elected = |body: &str| {
            section(&format!(
                "{SECTION}\n[params.glwb]\nelected = true\nwithdrawal_start_age = 70\n\
                 for_life_min_age = 60\n{body}"
            ))
        };
        let err = |body: &str| {
            VaProductTemplate::from_section("VA_BAD", &elected(body))
                .unwrap_err()
                .to_string()
        };

        // A grid that is not ascending: two bands claiming the same age, and
        // the second silently wins.
        let msg = err("[[params.glwb.gawa]]\nage_from = 70\npct = 0.05\n\
             [[params.glwb.gawa]]\nage_from = 65\npct = 0.06\n");
        assert!(msg.contains("ascending"), "{msg}");

        // A grid that starts above the age the stream begins leaves the first
        // withdrawal with no percentage.
        let msg = err("[[params.glwb.gawa]]\nage_from = 75\npct = 0.06\n");
        assert!(msg.contains("75") && msg.contains("70"), "{msg}");

        // A percentage outside [0, 1].
        let msg = err("[[params.glwb.gawa]]\nage_from = 60\npct = 1.5\n");
        assert!(msg.contains("1.5"), "{msg}");

        // An unrecognised fee frequency, rather than a silent default.
        let msg = err("fee_frequency = \"fortnightly\"\n\
             [[params.glwb.gawa]]\nage_from = 60\npct = 0.04\n");
        assert!(msg.contains("fortnightly"), "{msg}");

        // An elected rider with no grid at all.
        let msg = VaProductTemplate::from_section(
            "VA_BAD",
            &section(&format!(
                "{SECTION}\n[params.glwb]\nelected = true\nwithdrawal_start_age = 70\n\
                 for_life_min_age = 60\n"
            )),
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("gawa"), "{msg}");
    }

    #[test]
    fn other_kinds_are_not_a_va() {
        let s = section("kind = \"term_life\"\n[params]\nterm_years = 20\n");
        assert!(
            VaProductTemplate::from_section("TERM_20", &s)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn gmdb_off_by_default_and_refusals_name_the_product() {
        let s = section(&SECTION.replace("elected = true", "elected = false"));
        let t = VaProductTemplate::from_section("VA", &s).unwrap().unwrap();
        assert!(t.gmdb.is_none());

        for (bad, needle) in [
            ("Equity = 0.60", "allocation sums"),
            ("class = \"Equity\"", "not an asset class"),
            ("me_rate = 0.0120", "'me_rate' is required"),
            ("free_withdrawal_pct = 0.10", "outside [0, 1]"),
        ] {
            let text = match bad {
                "Equity = 0.60" => SECTION.replace(bad, "Equity = 0.50"),
                "class = \"Equity\"" => SECTION.replace(bad, "class = \"Crypto\""),
                "me_rate = 0.0120" => SECTION.replace(bad, ""),
                _ => SECTION.replace(bad, "free_withdrawal_pct = 1.5"),
            };
            let err = VaProductTemplate::from_section("VA", &section(&text))
                .unwrap_err()
                .to_string();
            assert!(err.contains("VA") && err.contains(needle), "{bad}: {err}");
        }
    }

    /// A mapping file declaring a VA still builds the product library (the
    /// `ProjectionEngine` path), which is what keeps the root binary and the
    /// mapping-file tests loading; the definition itself projects nothing.
    #[test]
    fn the_kind_registers_and_the_library_loads() {
        use crate::product::{ProductLibrary, mappings::ProductMappingConfig};
        let mut kinds = ProductKinds::new();
        register_kind(&mut kinds);
        let mut cfg = ProductMappingConfig::empty();
        let mut sec = section(SECTION);
        for (k, v) in [
            ("PremiumReceived", "40411001"),
            ("DeathClaim", "40516020"),
            ("SurrenderBenefit", "40516530"),
            ("cash", "00110100"),
        ] {
            sec.accounts.insert(k.to_string(), v.to_string());
        }
        cfg.products.insert("VA_GROWTH".to_string(), sec);
        let library = ProductLibrary::from_config(&cfg, &kinds).expect("loads");
        assert_eq!(library.len(), 1);
        let def = VaDefinition {
            product_code: "VA_GROWTH".into(),
            product_name: "Variable Annuity".into(),
        };
        assert_eq!(def.cash_flow_categories().len(), 3);
        assert_eq!(def.product_code(), "VA_GROWTH");
    }

    /// `spec/va-rider-extensions` FR-1/FR-2/FR-3: growth, fee_basis,
    /// fee_frequency, and finite_balance parse cleanly and refuse bad values.
    #[test]
    fn rider_growth_fee_basis_and_finite_balance_parse_and_validate() {
        let body = format!(
            "{SECTION}\n\
             [params.glwb]\n\
             elected = true\n\
             finite_balance = true\n\
             fee_rate = 0.0075\n\
             fee_frequency = \"annual\"\n\
             fee_basis = \"account_value\"\n\
             growth = {{ kind = \"roll_up\", rate = 0.05, cap_multiple = 2.0, stop_age = 85 }}\n\
             withdrawal_start_age = 20\n\
             [[params.glwb.gawa]]\n\
             age_from = 0\n\
             pct = 0.05\n"
        );
        let t = VaProductTemplate::from_section("VAMC_WBRU", &section(&body))
            .unwrap()
            .expect("VA");
        let g = t.glwb.as_ref().expect("glwb");
        assert!(g.finite_balance);
        assert_eq!(g.fee_frequency, FeeFrequency::Annual);
        assert_eq!(g.fee_basis, FeeBasis::AccountValue);
        assert_eq!(g.for_life_min_age, 120);
        assert_eq!(
            g.growth,
            BenefitBaseGrowth::RollUp {
                rate: 0.05,
                cap_multiple: Some(2.0),
                stop_age: Some(85),
                stop_on_withdrawal: false,
            }
        );

        // Misspelt fee_basis is refused naming the product.
        let bad_basis = body.replace("account_value", "acct_val");
        let err = VaProductTemplate::from_section("VAMC_BAD", &section(&bad_basis))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("VAMC_BAD") && err.contains("fee_basis"),
            "{err}"
        );

        // Invalid growth kind is refused.
        let bad_growth = body.replace("roll_up", "compound_magic");
        let err = VaProductTemplate::from_section("VAMC_BAD", &section(&bad_growth))
            .unwrap_err()
            .to_string();
        assert!(err.contains("compound_magic"), "{err}");

        // Non-bool values for boolean keys must error instead of silently defaulting.
        let bad_bool = body.replace("finite_balance = true", "finite_balance = \"true\"");
        let err = VaProductTemplate::from_section("VAMC_BAD", &section(&bad_bool))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("glwb.finite_balance") && err.contains("boolean"),
            "{err}"
        );
    }
}
