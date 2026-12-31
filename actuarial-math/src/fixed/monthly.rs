//! Fixed products as the block holds them.
//!
//! A [`FixedProductSpec`] is one term or whole-life policy's contract terms,
//! and a [`FixedProductTemplate`] is what a `[products.<CODE>]` section of a
//! fixed kind declares before a policy makes it a spec. The monthly march is
//! the policy-month driver's: `crate::policy_month::schedule` puts these specs
//! on it (ADR-005), and [`project_fixed_annual`] rolls 12-month policy years
//! into an annual [`Projection`](super::Projection) for attribution, product
//! adapters, and reserve tests.

use crate::error::{ActuarialError, ActuarialResult};
use crate::policy_month::conventions::INFORCE_FLOOR;
use crate::policy_month::loan::{self, LoanTerms};
use crate::policy_month::schedule::LIMITING_AGE;
use crate::policy_month::{PolicyMonthState, PremiumTerms, step_month};
use crate::product::mappings::ProductSection;
use crate::product::{term_life, whole_life};
use crate::validation::{
    validate_age, validate_non_negative, validate_positive, validate_projection_years,
};

use super::{
    CashFlowPeriod, DiscountFactorCache, Projection, ProjectionAssumptions, TermLifeProduct,
    WholeLifeProduct,
};

/// One fixed product, as the block sees it.
#[derive(Debug, Clone)]
pub enum FixedProductSpec {
    Term(TermLifeProduct),
    WholeLife(WholeLifeProduct),
}

/// Borrowed, zero-allocation view of a [`FixedProductSpec`] for hot-path
/// policy-month stepping without cloning `product_id` or `cash_value_factors`.
#[derive(Debug, Clone, Copy)]
pub enum FixedProductRef<'a> {
    Term {
        product_id: &'a str,
        issue_age: u32,
        term: u32,
        face_amount: f64,
        annual_premium: f64,
        premium_term: Option<u32>,
        is_decreasing: bool,
        issue_year: Option<u32>,
    },
    WholeLife {
        product_id: &'a str,
        issue_age: u32,
        face_amount: f64,
        annual_premium: f64,
        premium_years: u32,
        cash_value_factors: Option<&'a [f64]>,
        issue_year: Option<u32>,
    },
}

impl<'a> FixedProductRef<'a> {
    pub fn issue_age(&self) -> u32 {
        match *self {
            Self::Term { issue_age, .. } | Self::WholeLife { issue_age, .. } => issue_age,
        }
    }

    pub fn product_id(&self) -> &'a str {
        match *self {
            Self::Term { product_id, .. } | Self::WholeLife { product_id, .. } => product_id,
        }
    }

    pub(crate) fn validate(&self) -> ActuarialResult<()> {
        match *self {
            Self::Term {
                issue_age,
                term,
                face_amount,
                annual_premium,
                ..
            } => {
                validate_age(issue_age)?;
                validate_positive(term as f64, "term")?;
                validate_positive(face_amount, "face_amount")?;
                validate_non_negative(annual_premium, "annual_premium")?;
            }
            Self::WholeLife {
                issue_age,
                face_amount,
                annual_premium,
                ..
            } => {
                validate_age(issue_age)?;
                validate_positive(face_amount, "face_amount")?;
                validate_non_negative(annual_premium, "annual_premium")?;
            }
        }
        Ok(())
    }
}

impl FixedProductSpec {
    pub fn as_ref(&self) -> FixedProductRef<'_> {
        match self {
            Self::Term(p) => FixedProductRef::Term {
                product_id: &p.product_id,
                issue_age: p.issue_age,
                term: p.term,
                face_amount: p.face_amount,
                annual_premium: p.annual_premium,
                premium_term: p.premium_term,
                is_decreasing: p.is_decreasing,
                issue_year: p.issue_year,
            },
            Self::WholeLife(p) => FixedProductRef::WholeLife {
                product_id: &p.product_id,
                issue_age: p.issue_age,
                face_amount: p.face_amount,
                annual_premium: p.annual_premium,
                premium_years: p.premium_years,
                cash_value_factors: p.cash_value_factors.as_deref(),
                issue_year: p.issue_year,
            },
        }
    }

    pub fn issue_age(&self) -> u32 {
        self.as_ref().issue_age()
    }

    /// The policy's issue year, when the block knows it.
    pub fn issue_year(&self) -> Option<u32> {
        match self {
            Self::Term(p) => p.issue_year,
            Self::WholeLife(p) => p.issue_year,
        }
    }

    pub fn product_id(&self) -> &str {
        self.as_ref().product_id()
    }

    pub(crate) fn validate(&self) -> ActuarialResult<()> {
        self.as_ref().validate()
    }
}

/// A fixed product minus the policy: what a `[products.<CODE>]` section of a
/// fixed kind declares, before an issue age, a face and a premium make it a
/// [`FixedProductSpec`].
///
/// This is the block's way in. The kind registry builds a `ProductDefinition`
/// whose `create_projection` runs the whole annual projection up front — fine
/// for the demo path, unusable for a month-at-a-time march — so the block
/// reads the section's parameters directly (spec D-6).
#[derive(Debug, Clone, PartialEq)]
pub enum FixedProductTemplate {
    Term {
        term_years: u32,
        premium_term: Option<u32>,
        is_decreasing: bool,
    },
    WholeLife {
        premium_years: u32,
        cash_value_factors: Option<Vec<f64>>,
        /// The loan terms, when the product offers loans
        /// (`spec/policy-loans` REQ-502).
        loan: Option<LoanTerms>,
    },
}

impl FixedProductTemplate {
    /// The template a mapping section declares, or `None` when its `kind` is
    /// not a fixed product (UL, or absent). A fixed kind missing its
    /// parameter is an error naming the product and the parameter.
    pub fn from_section(code: &str, section: &ProductSection) -> ActuarialResult<Option<Self>> {
        match section.kind.as_str() {
            // A term product has no cash value to lend against.
            term_life::KIND if section.params.contains_key(loan::LOAN_RATE) => {
                Err(ActuarialError::MissingData(format!(
                    "product '{code}': parameter '{}' is not offered by a term product",
                    loan::LOAN_RATE
                )))
            }
            term_life::KIND => Ok(Some(Self::Term {
                term_years: section.u32_param(code, "term_years")?,
                premium_term: None,
                is_decreasing: false,
            })),
            whole_life::KIND => Ok(Some(Self::WholeLife {
                premium_years: section.u32_param(code, "premium_years")?,
                cash_value_factors: cash_value_factors(code, section)?,
                loan: loan::terms_from_section(whole_life::KIND, code, section, None)?,
            })),
            _ => Ok(None),
        }
    }

    /// The product for one policy.
    pub fn spec_for(
        &self,
        product_id: &str,
        issue_age: u32,
        face_amount: f64,
        annual_premium: f64,
        issue_year: Option<u32>,
    ) -> FixedProductSpec {
        match self {
            Self::Term {
                term_years,
                premium_term,
                is_decreasing,
            } => FixedProductSpec::Term(TermLifeProduct {
                product_id: product_id.to_string(),
                issue_age,
                term: *term_years,
                face_amount,
                annual_premium,
                premium_term: *premium_term,
                is_decreasing: *is_decreasing,
                issue_year,
            }),
            Self::WholeLife {
                premium_years,
                cash_value_factors,
                ..
            } => FixedProductSpec::WholeLife(WholeLifeProduct {
                product_id: product_id.to_string(),
                issue_age,
                face_amount,
                annual_premium,
                premium_years: *premium_years,
                cash_value_factors: cash_value_factors.clone(),
                issue_year,
            }),
        }
    }

    /// Zero-allocation borrowed spec for one policy on the ALM hot path.
    pub fn spec_ref_for<'a>(
        &'a self,
        product_id: &'a str,
        issue_age: u32,
        face_amount: f64,
        annual_premium: f64,
        issue_year: Option<u32>,
    ) -> FixedProductRef<'a> {
        match self {
            Self::Term {
                term_years,
                premium_term,
                is_decreasing,
            } => FixedProductRef::Term {
                product_id,
                issue_age,
                term: *term_years,
                face_amount,
                annual_premium,
                premium_term: *premium_term,
                is_decreasing: *is_decreasing,
                issue_year,
            },
            Self::WholeLife {
                premium_years,
                cash_value_factors,
                ..
            } => FixedProductRef::WholeLife {
                product_id,
                issue_age,
                face_amount,
                annual_premium,
                premium_years: *premium_years,
                cash_value_factors: cash_value_factors.as_deref(),
                issue_year,
            },
        }
    }
}

/// `params.cash_value_factors`: cash value per unit of face by policy year,
/// optional. Any non-number in the array is an error naming the product —
/// a schedule that half parses is worse than none.
fn cash_value_factors(code: &str, section: &ProductSection) -> ActuarialResult<Option<Vec<f64>>> {
    let Some(v) = section.params.get("cash_value_factors") else {
        return Ok(None);
    };
    let bad = || {
        ActuarialError::MissingData(format!(
            "product '{code}': parameter 'cash_value_factors' must be an array of numbers"
        ))
    };
    let items = v.as_array().ok_or_else(bad)?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let f = item
            .as_float()
            .or_else(|| item.as_integer().map(|i| i as f64))
            .ok_or_else(bad)?;
        out.push(f);
    }
    Ok(Some(out))
}

/// Default cap on projected policy years when `assumptions.max_years` is `None`.
const DEFAULT_MAX_PROJECTION_YEARS: u32 = 100;

/// Project a fixed product (term or whole life) on the monthly policy-month
/// driver (`crate::policy_month::step_month`) and roll each 12-month policy
/// year into an annual [`CashFlowPeriod`] with annual discounting (premium at
/// BOP `v^(t-1)`, benefits at EOP `v^t`).
pub fn project_fixed_annual(
    spec: &FixedProductSpec,
    assumptions: &ProjectionAssumptions,
) -> ActuarialResult<Projection> {
    spec.validate()?;

    let (max_years, annual_premium) = match spec {
        FixedProductSpec::Term(p) => {
            validate_projection_years(p.term)?;
            let cap = assumptions
                .max_years
                .unwrap_or(DEFAULT_MAX_PROJECTION_YEARS)
                .min(p.term);
            (cap, p.annual_premium)
        }
        FixedProductSpec::WholeLife(p) => {
            let cap = assumptions
                .max_years
                .unwrap_or(DEFAULT_MAX_PROJECTION_YEARS)
                .min(LIMITING_AGE.saturating_sub(p.issue_age));
            (cap, p.annual_premium)
        }
    };

    let discount_cache = DiscountFactorCache::new_annual(assumptions.discount_rate, max_years)?;

    let mut state = PolicyMonthState::<()>::at_issue(spec.issue_age());
    state.clock.issue_year = spec.issue_year();

    let mut projection = Projection::new(spec.product_id());
    let mut pv_premiums = 0.0;
    let mut pv_benefits = 0.0;

    for year in 1..=max_years {
        if state.inforce < INFORCE_FLOOR {
            break;
        }
        let bop_inforce = state.inforce;
        let mut premium = 0.0;
        let mut death_benefit = 0.0;
        let mut surrender_benefit = 0.0;
        let mut maturity_benefit = 0.0;
        let mut eop_inforce = bop_inforce;
        let mut stepped = false;

        for _ in 0..12 {
            let Some(step) = step_month(
                spec,
                &mut state,
                assumptions,
                PremiumTerms {
                    annual: annual_premium,
                    mode: 1,
                },
                &(),
            )?
            else {
                break;
            };
            stepped = true;
            premium += step.premium;
            death_benefit += step.death_claims;
            surrender_benefit += step.surrender_benefits;
            maturity_benefit += step.maturity_benefit;
            eop_inforce = step.eom_inforce;
        }

        if !stepped {
            break;
        }

        let v_bop = discount_cache.get_annual(year - 1).unwrap_or(1.0);
        let v_eop = discount_cache.get_annual(year).unwrap_or(1.0);
        let pv_prem = premium * v_bop;
        let pv_ben = (death_benefit + surrender_benefit + maturity_benefit) * v_eop;
        pv_premiums += pv_prem;
        pv_benefits += pv_ben;

        projection.add_period(CashFlowPeriod {
            period: year,
            bop_inforce,
            premium,
            death_benefit,
            surrender_benefit,
            maturity_benefit,
            eop_inforce,
            present_value: pv_prem - pv_ben,
        });
    }

    projection.pv_premiums = pv_premiums;
    projection.pv_benefits = pv_benefits;
    projection.npv = pv_premiums - pv_benefits;
    Ok(projection)
}

/// Project a term life product on the monthly driver, rolled up to annual periods.
pub fn project_term_life(
    product: &TermLifeProduct,
    assumptions: &ProjectionAssumptions,
) -> ActuarialResult<Projection> {
    project_fixed_annual(&FixedProductSpec::Term(product.clone()), assumptions)
}

/// Project a whole life product on the monthly driver, rolled up to annual periods.
pub fn project_whole_life(
    product: &WholeLifeProduct,
    assumptions: &ProjectionAssumptions,
) -> ActuarialResult<Projection> {
    project_fixed_annual(&FixedProductSpec::WholeLife(product.clone()), assumptions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_template_comes_from_a_fixed_kind_section_and_not_from_a_ul_one() {
        let mut term = ProductSection {
            kind: term_life::KIND.to_string(),
            ..Default::default()
        };
        term.params
            .insert("term_years".into(), toml::Value::Integer(20));
        let t = FixedProductTemplate::from_section("TERM_20", &term)
            .unwrap()
            .expect("a fixed kind");
        assert_eq!(
            t,
            FixedProductTemplate::Term {
                term_years: 20,
                premium_term: None,
                is_decreasing: false
            }
        );
        match t.spec_for("TERM_20", 40, 100_000.0, 600.0, None) {
            FixedProductSpec::Term(p) => {
                assert_eq!((p.issue_age, p.term, p.face_amount), (40, 20, 100_000.0));
            }
            other => panic!("expected term, got {other:?}"),
        }

        let missing = ProductSection {
            kind: whole_life::KIND.to_string(),
            ..Default::default()
        };
        let err = FixedProductTemplate::from_section("WL_LIFE", &missing).unwrap_err();
        assert!(err.to_string().contains("premium_years"), "{err}");

        let ul = ProductSection {
            kind: "universal_life".to_string(),
            ..Default::default()
        };
        assert!(
            FixedProductTemplate::from_section("UL_BASIC", &ul)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_whole_life_section_may_carry_a_cash_value_schedule() {
        let mut wl = ProductSection {
            kind: whole_life::KIND.to_string(),
            ..Default::default()
        };
        wl.params
            .insert("premium_years".into(), toml::Value::Integer(20));
        wl.params.insert(
            "cash_value_factors".into(),
            toml::Value::Array(vec![
                toml::Value::Float(0.0),
                toml::Value::Integer(0),
                toml::Value::Float(0.03),
            ]),
        );
        let t = FixedProductTemplate::from_section("WL", &wl)
            .unwrap()
            .unwrap();
        assert_eq!(
            t,
            FixedProductTemplate::WholeLife {
                premium_years: 20,
                cash_value_factors: Some(vec![0.0, 0.0, 0.03]),
                loan: None,
            }
        );
        wl.params.insert(
            "cash_value_factors".into(),
            toml::Value::Array(vec![toml::Value::String("x".into())]),
        );
        assert!(FixedProductTemplate::from_section("WL", &wl).is_err());
    }
}
