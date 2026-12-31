//! A par WL product minus the policy: what a `[products.<CODE>]` section of
//! `kind = "par_wl"` declares (`spec/par-wl` D-13, REQ-503).
//!
//! [`ParWlTemplate::from_section`] reads the section when the mappings load;
//! the block builds a [`ParWlCell`](super::par_wl::ParWlCell) per affinity
//! cell from the four bases, and [`ParWlTemplate::spec_for`] adds the policy.

use chrono::NaiveDate;
use std::sync::Arc;

use crate::error::{ActuarialError, ActuarialResult};
use crate::mortality::UnderwritingAdjustments;
use crate::product::mappings::ProductSection;
use crate::product::{
    AssumptionSet, CashFlowCategory, PolicyInputs, ProductDefinition, ProductKinds,
    ProductProjection,
};

use super::par_wl::{Election, ParWlCell, ParWlSpec};
use super::params::Params;

/// The mapping kind.
pub const KIND: &str = "par_wl";

/// The valuation bases a par WL product must name (D-8, D-13):
/// - `statutory`: the base reserve, CRVM floored at the GCV;
/// - `dividend`: the expected basis, and the spreads in its `[dividend]`;
/// - `guaranteed`: the PUA and OYT prices (O-8);
/// - `valuation`: the PUA and OYT reserves (O-8).
pub const REQUIRED_BASES: [&str; 4] = ["statutory", "dividend", "guaranteed", "valuation"];

#[derive(Debug, Clone, PartialEq)]
pub struct ParWlTemplate {
    pub premium_years: u32,
    /// The GCV per unit of face by policy year. Required.
    pub cash_value_factors: Vec<f64>,
    /// The deposits' minimum rate, annual (O-4).
    pub minimum_accumulation_rate: f64,
    /// The loan terms, when the product offers loans (`spec/policy-loans`
    /// REQ-502).
    pub loan: Option<super::loan::LoanTerms>,
}

impl ParWlTemplate {
    /// The template a mapping section declares, or `None` when its kind is
    /// not par WL. A missing or invalid parameter, or a missing basis, is an
    /// error naming the product and what is missing (REQ-503).
    pub fn from_section(code: &str, section: &ProductSection) -> ActuarialResult<Option<Self>> {
        if section.kind != KIND {
            return Ok(None);
        }
        let p = Params {
            kind: KIND,
            code,
            section,
        };
        let premium_years = section.u32_param(code, "premium_years")?;
        if premium_years == 0 {
            return Err(p.invalid("premium_years", "must be at least 1"));
        }
        let cash_value_factors = p.numbers("cash_value_factors")?;
        if cash_value_factors.is_empty() {
            return Err(p.invalid("cash_value_factors", "must not be empty"));
        }
        let minimum_accumulation_rate = p.rate("minimum_accumulation_rate")?;
        for basis in REQUIRED_BASES {
            if !section.valuation_bases.iter().any(|b| b.name == basis) {
                return Err(ActuarialError::MissingData(format!(
                    "product '{code}' (kind '{KIND}') is missing valuation basis '{basis}'"
                )));
            }
        }
        Ok(Some(Self {
            premium_years,
            cash_value_factors,
            minimum_accumulation_rate,
            loan: super::loan::terms_from_section(KIND, code, section, None)?,
        }))
    }

    /// One policy's contract: the template, the cell, and the policy's own
    /// face, election and underwriting.
    #[allow(clippy::too_many_arguments)]
    pub fn spec_for(
        &self,
        cell: &Arc<ParWlCell>,
        product_id: &str,
        issue_age: u32,
        issue_year: Option<u32>,
        face_amount: f64,
        election: Election,
        underwriting: Option<Arc<UnderwritingAdjustments>>,
    ) -> ParWlSpec {
        ParWlSpec {
            product_id: product_id.to_string(),
            issue_age,
            issue_year,
            face_amount,
            premium_years: self.premium_years,
            cash_value_factors: self.cash_value_factors.clone(),
            election,
            minimum_accumulation_rate: self.minimum_accumulation_rate,
            underwriting,
            cell: Arc::clone(cell),
        }
    }

    /// Zero-allocation borrowed spec for one policy on the ALM hot path.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn spec_ref_for<'a>(
        &'a self,
        cell: &'a ParWlCell,
        product_id: &'a str,
        issue_age: u32,
        issue_year: Option<u32>,
        face_amount: f64,
        election: Election,
        underwriting: Option<&'a UnderwritingAdjustments>,
    ) -> super::par_wl::ParWlSpecRef<'a> {
        super::par_wl::ParWlSpecRef {
            product_id,
            issue_age,
            issue_year,
            face_amount,
            premium_years: self.premium_years,
            cash_value_factors: &self.cash_value_factors,
            election,
            minimum_accumulation_rate: self.minimum_accumulation_rate,
            underwriting,
            cell,
        }
    }
}

/// The definition a `kind = "par_wl"` section loads as. Par WL projects on
/// the block path; this exists so a mapping file that declares one still
/// loads in the product library, as ISWL's does.
pub struct ParWlDefinition {
    product_code: String,
}

impl ProductDefinition for ParWlDefinition {
    fn product_code(&self) -> &str {
        &self.product_code
    }

    fn product_name(&self) -> &str {
        "Participating Whole Life"
    }

    fn description(&self) -> &str {
        "Participating whole life on the policy-month driver; projected by the block march"
    }

    fn create_projection(
        &self,
        _policy: &PolicyInputs,
        _assumptions: &dyn AssumptionSet,
        _start_date: NaiveDate,
    ) -> ActuarialResult<Box<dyn ProductProjection>> {
        Err(ActuarialError::Validation(format!(
            "product '{}': par WL projects on the block path (rips-engine run), not the policy \
             projection engine",
            self.product_code
        )))
    }

    fn cash_flow_categories(&self) -> Vec<CashFlowCategory> {
        vec![
            CashFlowCategory::PremiumReceived,
            CashFlowCategory::DeathClaim,
            CashFlowCategory::SurrenderBenefit,
            CashFlowCategory::ReserveChange,
        ]
    }
}

/// Register the `par_wl` kind.
pub fn register_kind(kinds: &mut ProductKinds) {
    kinds.register(KIND, |code, section| {
        ParWlTemplate::from_section(code, section)?;
        Ok(Arc::new(ParWlDefinition {
            product_code: code.to_string(),
        }) as Arc<dyn ProductDefinition>)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECTION: &str = r#"
        kind = "par_wl"
        [params]
        premium_years = 100
        cash_value_factors = [0.0, 0.02, 0.04]
        minimum_accumulation_rate = 0.03
        [[valuation_bases]]
        name = "statutory"
        assumption_set = "stat"
        [[valuation_bases]]
        name = "dividend"
        assumption_set = "div"
        [[valuation_bases]]
        name = "guaranteed"
        assumption_set = "nf"
        [[valuation_bases]]
        name = "valuation"
        assumption_set = "stat"
    "#;

    fn section(text: &str) -> ProductSection {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn a_section_reads_every_term() {
        let t = ParWlTemplate::from_section("PAR_WL", &section(SECTION))
            .unwrap()
            .unwrap();
        assert_eq!(t.premium_years, 100);
        assert_eq!(t.cash_value_factors, vec![0.0, 0.02, 0.04]);
        assert_eq!(t.minimum_accumulation_rate, 0.03);
    }

    #[test]
    fn another_kind_is_not_par_wl() {
        let mut s = section(SECTION);
        s.kind = "whole_life".into();
        assert_eq!(ParWlTemplate::from_section("WL", &s).unwrap(), None);
    }

    #[test]
    fn each_missing_parameter_is_named() {
        for name in [
            "premium_years",
            "cash_value_factors",
            "minimum_accumulation_rate",
        ] {
            let text: String = SECTION
                .lines()
                .filter(|l| !l.trim_start().starts_with(&format!("{name} =")))
                .collect::<Vec<_>>()
                .join("\n");
            let err = ParWlTemplate::from_section("PAR_WL", &section(&text))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("PAR_WL") && err.contains(&format!("'{name}'")),
                "{name}: {err}"
            );
        }
    }

    #[test]
    fn each_missing_basis_is_named() {
        for basis in REQUIRED_BASES {
            let mut s = section(SECTION);
            s.valuation_bases.retain(|b| b.name != basis);
            let err = ParWlTemplate::from_section("PAR_WL", &s)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("PAR_WL") && err.contains(&format!("'{basis}'")),
                "{basis}: {err}"
            );
        }
    }

    #[test]
    fn invalid_parameters_are_named() {
        for (from, to, name) in [
            ("premium_years = 100", "premium_years = 0", "premium_years"),
            (
                "cash_value_factors = [0.0, 0.02, 0.04]",
                "cash_value_factors = []",
                "cash_value_factors",
            ),
            (
                "minimum_accumulation_rate = 0.03",
                "minimum_accumulation_rate = 3.0",
                "minimum_accumulation_rate",
            ),
        ] {
            let err = ParWlTemplate::from_section("PAR_WL", &section(&SECTION.replace(from, to)))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("PAR_WL") && err.contains(&format!("'{name}'")),
                "{name}: {err}"
            );
        }
    }
}
