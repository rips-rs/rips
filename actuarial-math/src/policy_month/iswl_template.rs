//! An ISWL product minus the policy: what a `[products.<CODE>]` section of
//! `kind = "iswl"` declares (`spec/iswl` D-7, REQ-303), beside
//! [`FixedProductTemplate`](crate::fixed::FixedProductTemplate).
//!
//! Three steps, each done once at the scale it belongs to:
//! - [`IswlTemplate::from_section`] reads the section when the mappings load;
//! - [`IswlTemplate::cell`] resolves the rate tables for one affinity cell
//!   (issue age, gender, risk class), rating and converting the COI once
//!   (D-5);
//! - [`IswlTemplate::spec_for`] adds the policy: face, election, issue year.

use crate::common::RateTableRegistry;
use crate::error::{ActuarialError, ActuarialResult};
use crate::mortality::UnderwritingAdjustments;
use crate::product::mappings::ProductSection;
use crate::product::{
    AssumptionSet, CashFlowCategory, PolicyInputs, ProductDefinition, ProductKinds,
    ProductProjection,
};
use chrono::NaiveDate;
use std::sync::Arc;

use super::fund::{CoiMode, FundTerms, Loads};
use super::iswl::{CoiRateBasis, CoiRating, IswlSpec, monthly_coi_rates};
use super::params::Params;
use super::schedule::LIMITING_AGE;

/// The mapping kind.
pub const KIND: &str = "iswl";

/// How the loads are stated (scope, the two load designs).
#[derive(Debug, Clone, PartialEq)]
pub enum LoadDesign {
    /// The load is the premium less the net premium (REQ-206). The net
    /// premium per unit is annual, by issue age, in the named rate table.
    /// The COI is unrated: a substandard policy's extra is in its premium.
    NetPremium { net_premium_per_unit_table: String },
    /// A per-unit charge, a percent of premium and a flat fee, any of them
    /// zero (REQ-207). The COI is rated.
    UlLike {
        per_unit_annual: f64,
        percent_of_premium: f64,
        flat_fee_annual: f64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct IswlTemplate {
    pub premium_years: u32,
    /// The GCV per unit of face by policy year. Required.
    pub cash_value_factors: Vec<f64>,
    /// The guaranteed minimum credited rate, annual effective.
    pub guaranteed_rate: f64,
    /// The COI rate table: issue age × policy year, per 1,000, selected by
    /// gender and risk class as UL's COI tables are.
    pub coi_rates: String,
    pub coi_rate_basis: CoiRateBasis,
    pub coi_mode: CoiMode,
    pub load_design: LoadDesign,
    /// The loan terms, when the product offers loans (`spec/policy-loans`
    /// REQ-502): `loan_rate` with `loaned_fund_spread`.
    pub loan: Option<super::loan::LoanTerms>,
}

/// One affinity cell's resolved rates: the same for every policy in it.
#[derive(Debug, Clone, PartialEq)]
pub struct IswlCell {
    /// Monthly COI per 1,000 by policy year, rated and converted (D-5).
    pub coi_rates_monthly_per_1000: Vec<f64>,
    /// The annual net premium per unit of 1,000 face for the cell's issue
    /// age. Zero under the UL-like design, which has none.
    pub net_premium_per_unit: f64,
}

impl IswlTemplate {
    /// The template a mapping section declares, or `None` when its kind is
    /// not ISWL. A missing or invalid parameter is an error naming the
    /// product and the parameter (REQ-303).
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
        let guaranteed_rate = p.rate("guaranteed_rate")?;
        let coi_rate_basis = match p.string("coi_rate_basis")? {
            "monthly" => CoiRateBasis::Monthly,
            "annual" => CoiRateBasis::Annual,
            _ => return Err(p.invalid("coi_rate_basis", "must be \"monthly\" or \"annual\"")),
        };
        let coi_mode = match p.string("coi_mode")? {
            "monthly" => CoiMode::Monthly,
            "modal" => CoiMode::Modal,
            _ => return Err(p.invalid("coi_mode", "must be \"monthly\" or \"modal\"")),
        };
        let load_design = match p.string("load_design")? {
            "net_premium" => LoadDesign::NetPremium {
                net_premium_per_unit_table: p.string("net_premium_per_unit")?.to_string(),
            },
            "ul_like" => LoadDesign::UlLike {
                per_unit_annual: p.optional_amount("per_unit")?,
                percent_of_premium: p.optional_rate("percent_of_premium")?,
                flat_fee_annual: p.optional_amount("flat_fee")?,
            },
            _ => {
                return Err(p.invalid("load_design", "must be \"net_premium\" or \"ul_like\""));
            }
        };
        let loan = super::loan::terms_from_section(KIND, code, section, Some(guaranteed_rate))?;
        Ok(Some(Self {
            premium_years,
            cash_value_factors,
            guaranteed_rate,
            coi_rates: p.string("coi_rates")?.to_string(),
            coi_rate_basis,
            coi_mode,
            load_design,
            loan,
        }))
    }

    /// The COI rating the load design calls for (O-5, R-4).
    pub fn coi_rating(&self) -> CoiRating {
        match self.load_design {
            LoadDesign::NetPremium { .. } => CoiRating::Unrated,
            LoadDesign::UlLike { .. } => CoiRating::Rated,
        }
    }

    /// Resolve one cell's rates from the registry. `labels` are the cell's
    /// `Gender` / `Risk_Class`. A policy year the COI table lacks, from 1 to
    /// the limiting age, is an error naming the issue age and the year
    /// (REQ-210); so is an issue age the net premium table lacks.
    pub fn cell(
        &self,
        code: &str,
        issue_age: u32,
        labels: &[(&str, &str)],
        registry: &RateTableRegistry,
        underwriting: Option<&UnderwritingAdjustments>,
    ) -> ActuarialResult<IswlCell> {
        let coi = registry.resolve(&self.coi_rates, labels)?;
        let stated: Vec<f64> = (1..=LIMITING_AGE.saturating_sub(issue_age))
            .map_while(|year| coi.get(&[issue_age, year]))
            .collect();
        let coi_rates_monthly_per_1000 = monthly_coi_rates(
            code,
            issue_age,
            &stated,
            self.coi_rate_basis,
            self.coi_rating(),
            underwriting,
        )?;
        let net_premium_per_unit = match &self.load_design {
            LoadDesign::NetPremium {
                net_premium_per_unit_table,
            } => registry
                .resolve(net_premium_per_unit_table, labels)?
                .get(&[issue_age])
                .ok_or_else(|| {
                    ActuarialError::Validation(format!(
                        "{code}: no net premium per unit for issue age {issue_age} in \
                         '{net_premium_per_unit_table}'"
                    ))
                })?,
            LoadDesign::UlLike { .. } => 0.0,
        };
        Ok(IswlCell {
            coi_rates_monthly_per_1000,
            net_premium_per_unit,
        })
    }

    /// Monthly equivalent of `self.guaranteed_rate` (annual effective).
    #[inline]
    pub fn guaranteed_rate_monthly(&self) -> f64 {
        crate::interest::monthly_equivalent(self.guaranteed_rate)
    }

    /// The contract for one policy. Units are of 1,000 face.
    pub fn spec_for(
        &self,
        cell: &IswlCell,
        product_id: &str,
        issue_age: u32,
        issue_year: Option<u32>,
        face_amount: f64,
        offset_elected: bool,
    ) -> IswlSpec {
        let units = face_amount / 1000.0;
        let loads = self.loads_for(cell, units);
        IswlSpec {
            product_id: product_id.to_string(),
            issue_age,
            issue_year,
            face_amount,
            premium_years: self.premium_years,
            cash_value_factors: self.cash_value_factors.clone(),
            fund: FundTerms {
                face_amount,
                units,
                guaranteed_rate_monthly: self.guaranteed_rate_monthly(),
                coi_rates_monthly_per_1000: cell.coi_rates_monthly_per_1000.clone(),
                coi_mode: self.coi_mode,
                loads,
                offset_elected,
            },
        }
    }

    /// Zero-allocation borrowed spec for one policy on the ALM hot path.
    /// Takes a precomputed `guaranteed_rate_monthly` so callers avoid calling
    /// `powf(1.0 / 12.0)` on every policy-month.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn spec_ref_for<'a>(
        &'a self,
        cell: &'a IswlCell,
        product_id: &'a str,
        issue_age: u32,
        issue_year: Option<u32>,
        face_amount: f64,
        offset_elected: bool,
        guaranteed_rate_monthly: f64,
    ) -> super::iswl::IswlSpecRef<'a> {
        let units = face_amount / 1000.0;
        let loads = self.loads_for(cell, units);
        super::iswl::IswlSpecRef {
            product_id,
            issue_age,
            issue_year,
            face_amount,
            premium_years: self.premium_years,
            cash_value_factors: &self.cash_value_factors,
            fund: super::fund::FundTermsRef {
                face_amount,
                units,
                guaranteed_rate_monthly,
                coi_rates_monthly_per_1000: &cell.coi_rates_monthly_per_1000,
                coi_mode: self.coi_mode,
                loads,
                offset_elected,
            },
        }
    }

    #[inline]
    fn loads_for(&self, cell: &IswlCell, units: f64) -> Loads {
        match self.load_design {
            LoadDesign::NetPremium { .. } => Loads::NetPremium {
                net_premium_annual: cell.net_premium_per_unit * units,
            },
            LoadDesign::UlLike {
                per_unit_annual,
                percent_of_premium,
                flat_fee_annual,
            } => Loads::UlLike {
                percent_of_premium,
                per_unit_annual,
                flat_fee_annual,
            },
        }
    }
}

/// The definition a `kind = "iswl"` section loads as. ISWL projects on the
/// block path; this exists so a mapping file that declares one still loads in
/// the product library, as the variable annuity's does (spec/iswl T-302).
pub struct IswlDefinition {
    product_code: String,
}

impl ProductDefinition for IswlDefinition {
    fn product_code(&self) -> &str {
        &self.product_code
    }

    fn product_name(&self) -> &str {
        "Interest-Sensitive Whole Life"
    }

    fn description(&self) -> &str {
        "Interest-sensitive whole life on the policy-month driver; projected by the block march"
    }

    fn create_projection(
        &self,
        _policy: &PolicyInputs,
        _assumptions: &dyn AssumptionSet,
        _start_date: NaiveDate,
    ) -> ActuarialResult<Box<dyn ProductProjection>> {
        Err(ActuarialError::Validation(format!(
            "product '{}': ISWL projects on the block path (rips-engine run), not the policy \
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

/// Register the `iswl` kind.
pub fn register_kind(kinds: &mut ProductKinds) {
    kinds.register(KIND, |code, section| {
        // The template's refusals apply at load, as for any kind.
        IswlTemplate::from_section(code, section)?;
        Ok(Arc::new(IswlDefinition {
            product_code: code.to_string(),
        }) as Arc<dyn ProductDefinition>)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::rate_table::RateTableBuilder;

    fn section(params: &str) -> ProductSection {
        let mut s: ProductSection = toml::from_str("kind = \"iswl\"").unwrap();
        s.params = toml::from_str(params).unwrap();
        s
    }

    const NET: &str = r#"
        premium_years = 100
        cash_value_factors = [0.0, 0.02, 0.04]
        guaranteed_rate = 0.03
        coi_rates = "iswl_coi"
        coi_rate_basis = "annual"
        coi_mode = "modal"
        load_design = "net_premium"
        net_premium_per_unit = "iswl_npu"
    "#;

    #[test]
    fn a_net_premium_section_reads_every_term() {
        let t = IswlTemplate::from_section("ISWL_NP", &section(NET))
            .unwrap()
            .unwrap();
        assert_eq!(t.premium_years, 100);
        assert_eq!(t.cash_value_factors, vec![0.0, 0.02, 0.04]);
        assert_eq!(t.guaranteed_rate, 0.03);
        assert_eq!(t.coi_rates, "iswl_coi");
        assert_eq!(t.coi_rate_basis, CoiRateBasis::Annual);
        assert_eq!(t.coi_mode, CoiMode::Modal);
        assert_eq!(
            t.load_design,
            LoadDesign::NetPremium {
                net_premium_per_unit_table: "iswl_npu".into()
            }
        );
        assert_eq!(t.coi_rating(), CoiRating::Unrated);
    }

    #[test]
    fn a_ul_like_section_defaults_absent_loads_to_zero() {
        let params = NET.replace("\"net_premium\"", "\"ul_like\"").replace(
            "net_premium_per_unit = \"iswl_npu\"",
            "percent_of_premium = 0.05",
        );
        let t = IswlTemplate::from_section("ISWL_UL", &section(&params))
            .unwrap()
            .unwrap();
        assert_eq!(
            t.load_design,
            LoadDesign::UlLike {
                per_unit_annual: 0.0,
                percent_of_premium: 0.05,
                flat_fee_annual: 0.0
            }
        );
        assert_eq!(t.coi_rating(), CoiRating::Rated);
    }

    #[test]
    fn another_kind_is_not_iswl() {
        let mut s = section(NET);
        s.kind = "whole_life".into();
        assert_eq!(IswlTemplate::from_section("WL", &s).unwrap(), None);
    }

    #[test]
    fn each_missing_parameter_is_named() {
        for name in [
            "premium_years",
            "cash_value_factors",
            "guaranteed_rate",
            "coi_rates",
            "coi_rate_basis",
            "coi_mode",
            "load_design",
            "net_premium_per_unit",
        ] {
            let params: String = NET
                .lines()
                .filter(|l| !l.trim_start().starts_with(&format!("{name} =")))
                .collect::<Vec<_>>()
                .join("\n");
            let err = IswlTemplate::from_section("ISWL_NP", &section(&params))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("ISWL_NP") && err.contains(&format!("'{name}'")),
                "{name}: {err}"
            );
        }
    }

    #[test]
    fn each_invalid_parameter_is_named() {
        for (from, to, name) in [
            ("premium_years = 100", "premium_years = 0", "premium_years"),
            (
                "cash_value_factors = [0.0, 0.02, 0.04]",
                "cash_value_factors = [0.0, \"x\"]",
                "cash_value_factors",
            ),
            (
                "cash_value_factors = [0.0, 0.02, 0.04]",
                "cash_value_factors = []",
                "cash_value_factors",
            ),
            (
                "guaranteed_rate = 0.03",
                "guaranteed_rate = 3.0",
                "guaranteed_rate",
            ),
            (
                "guaranteed_rate = 0.03",
                "guaranteed_rate = -0.01",
                "guaranteed_rate",
            ),
            (
                "coi_rate_basis = \"annual\"",
                "coi_rate_basis = \"weekly\"",
                "coi_rate_basis",
            ),
            ("coi_mode = \"modal\"", "coi_mode = \"daily\"", "coi_mode"),
            (
                "load_design = \"net_premium\"",
                "load_design = \"other\"",
                "load_design",
            ),
            ("coi_rates = \"iswl_coi\"", "coi_rates = 7", "coi_rates"),
        ] {
            let err = IswlTemplate::from_section("ISWL_NP", &section(&NET.replace(from, to)))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("ISWL_NP") && err.contains(&format!("'{name}'")),
                "{name}: {err}"
            );
        }
        let ul = NET.replace("\"net_premium\"", "\"ul_like\"").replace(
            "net_premium_per_unit = \"iswl_npu\"",
            "percent_of_premium = 5",
        );
        let err = IswlTemplate::from_section("ISWL_UL", &section(&ul))
            .unwrap_err()
            .to_string();
        assert!(err.contains("'percent_of_premium'"), "{err}");
    }

    fn registry(coi_years: u32) -> RateTableRegistry {
        let mut r = RateTableRegistry::new();
        r.add_table(
            RateTableBuilder::new("iswl_coi")
                .add_dimension("Issue_Age", 40, 40)
                .add_dimension("Policy_Year", 1, coi_years)
                .build((1..=coi_years).map(|year| 1.0 + year as f64).collect())
                .unwrap(),
        );
        r.add_table(
            RateTableBuilder::new("iswl_npu")
                .add_dimension("Issue_Age", 40, 40)
                .build(vec![12.5])
                .unwrap(),
        );
        r
    }

    #[test]
    fn a_cell_resolves_its_rates_once_and_a_policy_adds_its_face() {
        let t = IswlTemplate::from_section("ISWL_NP", &section(NET))
            .unwrap()
            .unwrap();
        let cell = t.cell("ISWL_NP", 40, &[], &registry(80), None).unwrap();
        assert_eq!(cell.coi_rates_monthly_per_1000.len(), 80);
        // Annual 2.0 per 1,000 in year 1, converted.
        let want = (1.0 - (1.0 - 0.002_f64).powf(1.0 / 12.0)) * 1000.0;
        assert_eq!(cell.coi_rates_monthly_per_1000[0], want);
        assert_eq!(cell.net_premium_per_unit, 12.5);

        let spec = t.spec_for(&cell, "ISWL_NP", 40, Some(2020), 50_000.0, true);
        assert_eq!(spec.fund.units, 50.0);
        assert_eq!(
            spec.fund.loads,
            Loads::NetPremium {
                net_premium_annual: 625.0
            }
        );
        assert_eq!(
            spec.fund.guaranteed_rate_monthly,
            1.03_f64.powf(1.0 / 12.0) - 1.0
        );
        assert!(spec.fund.offset_elected);
        assert_eq!(spec.premium_years, 100);
    }

    #[test]
    fn a_cell_missing_a_coi_year_names_the_age_and_year() {
        let t = IswlTemplate::from_section("ISWL_NP", &section(NET))
            .unwrap()
            .unwrap();
        let err = t
            .cell("ISWL_NP", 40, &[], &registry(60), None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("issue age 40") && err.contains("policy year 61"),
            "{err}"
        );
    }
}
