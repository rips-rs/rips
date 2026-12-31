//! Cross-family production property-based runner and TOML regression corpus loader (`#645`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use actuarial_math::common::PropertyVerificationReport;
use actuarial_math::common::numerical::NumericalPolicy;
use actuarial_math::common::property_invariants::{
    FamilyExecutionStats, InvalidInputCase, LifeContractPropertyInput, PROPERTY_GENERATOR_VERSION,
    PropertyCaseEvaluation, PropertyCaseObservation, PropertyFailureRecord, PropertyFamily,
    PropertyGeneratedInput, PropertyMonthObservation, PropertyRegressionCase, PropertyRuleId,
    ReinsurancePropertyInput, TreatyMonthObservation, TreatyVariantKind,
    ZeroCouponBondPropertyInput, ZeroCouponMonthObservation, build_property_verification_report,
    evaluate_property_case, generate_family_inputs, generate_invalid_inputs, property_rule_catalog,
    shrink_failing_input,
};
use actuarial_math::common::rate_table::RateTableBuilder;
use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
use actuarial_math::fixed::{
    FixedProductSpec, ProjectionAssumptions, TermLifeProduct, WholeLifeProduct,
};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::{ContractFamily, PolicyMonthState, PremiumTerms, step_month};
use actuarial_math::reinsurance::ReinsuranceConfig;
use actuarial_math::reinsurance::apply::{PolicyMonthReinsuranceInput, apply_policy_month};
use actuarial_math::reinsurance::treaty::{CoinsuranceTreaty, Treaty, TreatyAssignment, YrtTreaty};
use actuarial_math::validation::{validate_age, validate_positive};
use flexible_engine::{
    Charge, CoiRateConvention, FlexibleAssumptions, FlexibleProductEngine, UniversalLifeProduct,
};
use serde::{Deserialize, Serialize};

use crate::alm::types::{AssetPortfolio, MonthlyEconomicData};
use crate::alm::{AssetModel, BondHolding, BondPortfolioAssetModel, YieldCurve};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PropertyRegressionEntry {
    pub case_id: String,
    pub file: String,
    pub family: PropertyFamily,
    pub expected_rule: PropertyRuleId,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PropertyRegressionManifest {
    pub version: String,
    pub cases: Vec<PropertyRegressionEntry>,
}

/// Fault-injection modes for acceptance & regression testing (`#645` REQ-402).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PropertyFaultInjection {
    #[default]
    None,
    SecondDecrement,
    ExcessLoan,
    VacuousFamily(PropertyFamily),
}

/// Configuration for running the `#645` production property verification suite.
#[derive(Debug, Clone)]
pub struct PropertyRunConfig {
    pub seed: u64,
    pub cases_per_family: usize,
    pub regressions_dir: Option<PathBuf>,
    pub fault_injection: PropertyFaultInjection,
}

impl Default for PropertyRunConfig {
    fn default() -> Self {
        Self {
            seed: 20_261_215,
            cases_per_family: 6,
            regressions_dir: None,
            fault_injection: PropertyFaultInjection::None,
        }
    }
}

/// Load and validate `manifest.toml` + every `.toml` case under `dir`.
pub fn load_regression_corpus(
    dir: &Path,
) -> Result<(PropertyRegressionManifest, Vec<PropertyRegressionCase>), String> {
    let manifest_path = dir.join("manifest.toml");
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("failed reading {}: {e}", manifest_path.display()))?;
    let manifest: PropertyRegressionManifest = toml::from_str(&raw)
        .map_err(|e| format!("failed parsing {}: {e}", manifest_path.display()))?;
    if manifest.cases.is_empty() {
        return Err(format!(
            "regression manifest {} has zero cases",
            manifest_path.display()
        ));
    }
    let mut loaded = Vec::with_capacity(manifest.cases.len());
    for entry in &manifest.cases {
        let case_path = dir.join(&entry.file);
        let case_raw = fs::read_to_string(&case_path)
            .map_err(|e| format!("failed reading {}: {e}", case_path.display()))?;
        let case: PropertyRegressionCase = toml::from_str(&case_raw)
            .map_err(|e| format!("failed parsing {}: {e}", case_path.display()))?;
        if case.case_id != entry.case_id || case.family != entry.family {
            return Err(format!(
                "regression '{}' mismatch with manifest entry '{}'",
                case.case_id, entry.case_id
            ));
        }
        if case.input.family() != case.family {
            return Err(format!(
                "regression '{}' input family {:?} != {:?}",
                case.case_id,
                case.input.family(),
                case.family
            ));
        }
        loaded.push(case);
    }
    Ok((manifest, loaded))
}

/// Persist a promoted [`PropertyRegressionCase`] as `<case_id>.toml` in `dir`.
pub fn save_promoted_regression_case(
    dir: &Path,
    case: &PropertyRegressionCase,
) -> Result<PathBuf, String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("failed creating regression dir {}: {e}", dir.display()))?;
    let path = dir.join(format!("{}.toml", case.case_id));
    let body = toml::to_string_pretty(case)
        .map_err(|e| format!("failed serializing regression {}: {e}", case.case_id))?;
    fs::write(&path, body).map_err(|e| format!("failed writing {}: {e}", path.display()))?;
    Ok(path)
}

fn single_rate_mortality(issue_age: u32, q_x: f64, years: u32) -> MortalityAssumptionSet {
    let n = years.max(2);
    let table = MortalityTable::new(vec![q_x; n as usize], issue_age, issue_age, n, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn build_fixed_observation(
    inp: &LifeContractPropertyInput,
    fault: PropertyFaultInjection,
) -> Result<PropertyCaseObservation, String> {
    let is_term = inp.family == PropertyFamily::TermLife;
    let spec = if is_term {
        FixedProductSpec::Term(TermLifeProduct::new(
            "prop_term",
            inp.issue_age,
            inp.term_years.max(1),
            inp.face_amount,
            inp.annual_premium,
        ))
    } else {
        FixedProductSpec::WholeLife(WholeLifeProduct::new(
            "prop_wl",
            inp.issue_age,
            inp.face_amount,
            inp.annual_premium,
            inp.term_years.max(1),
        ))
    };
    spec.as_ref().validate().map_err(|e| e.to_string())?;
    let max_years = (inp.projection_months / 12) + 2;
    let mort = single_rate_mortality(inp.issue_age, inp.annual_q_x, max_years);
    let meta = LapseMetadata::new(
        "prop_lapse".into(),
        "MIT".into(),
        PROPERTY_GENERATOR_VERSION.into(),
        LapseBasis::HealthyLife,
    );
    let lapse = LapseTable::new_simple(
        vec![inp.annual_lapse_rate; max_years as usize],
        meta,
        1,
        max_years,
    )
    .map_err(|e| e.to_string())?;
    let assumptions = ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse);

    let mut state = PolicyMonthState::<()>::at_issue(inp.issue_age);
    state.inforce = inp.bom_inforce.clamp(0.0, 1.0);
    let prem_terms = PremiumTerms {
        annual: inp.annual_premium,
        mode: 1,
    };

    let mut months = Vec::with_capacity(inp.projection_months as usize);
    let mut terminated = false;
    let mut injected_second = false;
    let mut maturity_month = if is_term {
        Some(inp.term_years.max(1) * 12)
    } else {
        None
    };

    for m in 1..=inp.projection_months.max(1) {
        if !terminated {
            match step_month(&spec.as_ref(), &mut state, &assumptions, prem_terms, &())
                .map_err(|e| e.to_string())?
            {
                Some(step) => {
                    let deaths = step.bom_inforce * step.mortality_rate;
                    let lapses = (step.bom_inforce - deaths).max(0.0) * step.lapse_rate;
                    let matured = step.maturity_benefit > 0.0;
                    let (maturities, ending) = if matured {
                        maturity_month = Some(m);
                        terminated = true;
                        (step.eom_inforce, 0.0)
                    } else {
                        if step.eom_inforce == 0.0 {
                            terminated = true;
                        }
                        (0.0, step.eom_inforce)
                    };
                    let loan_app = !is_term && inp.requested_loan > 0.0;
                    let cap = if loan_app {
                        (step.surrender_value * step.eom_inforce * 0.90).max(inp.face_amount * 0.05)
                    } else {
                        0.0
                    };
                    let loan_bal = if !loan_app {
                        0.0
                    } else if fault == PropertyFaultInjection::ExcessLoan {
                        cap + inp.requested_loan
                    } else {
                        inp.requested_loan.min(cap)
                    };
                    months.push(PropertyMonthObservation {
                        month: m,
                        opening_exposure: step.bom_inforce,
                        new_entries: 0.0,
                        reinstatements: 0.0,
                        deaths,
                        lapses,
                        maturities,
                        other_exits: 0.0,
                        ending_exposure: ending,
                        prior_terminated: false,
                        zero_mortality_assumed: inp.annual_q_x == 0.0,
                        death_claims: step.death_claims,
                        loan_applicable: loan_app,
                        loan_balance: loan_bal,
                        max_loan_limit: cap,
                        loan_interest: if loan_app {
                            loan_bal * inp.loan_interest_rate / 12.0
                        } else {
                            0.0
                        },
                        loan_repayment: 0.0,
                        active_cash_flows_abs: step.premium.abs()
                            + step.death_claims.abs()
                            + step.surrender_benefits.abs()
                            + step.maturity_benefit.abs(),
                        post_maturity_settlement: 0.0,
                    });
                }
                None => {
                    terminated = true;
                    let inject =
                        fault == PropertyFaultInjection::SecondDecrement && !injected_second;
                    if inject {
                        injected_second = true;
                    }
                    months.push(PropertyMonthObservation {
                        month: m,
                        opening_exposure: 0.0,
                        new_entries: 0.0,
                        reinstatements: 0.0,
                        deaths: 0.0,
                        lapses: if inject { 0.125 } else { 0.0 },
                        maturities: 0.0,
                        other_exits: 0.0,
                        ending_exposure: 0.0,
                        prior_terminated: true,
                        zero_mortality_assumed: inp.annual_q_x == 0.0,
                        death_claims: 0.0,
                        loan_applicable: false,
                        loan_balance: 0.0,
                        max_loan_limit: 0.0,
                        loan_interest: 0.0,
                        loan_repayment: 0.0,
                        active_cash_flows_abs: 0.0,
                        post_maturity_settlement: 0.0,
                    });
                }
            }
        } else {
            let inject = fault == PropertyFaultInjection::SecondDecrement && !injected_second;
            if inject {
                injected_second = true;
            }
            months.push(PropertyMonthObservation {
                month: m,
                opening_exposure: 0.0,
                new_entries: 0.0,
                reinstatements: 0.0,
                deaths: 0.0,
                lapses: if inject { 0.125 } else { 0.0 },
                maturities: 0.0,
                other_exits: 0.0,
                ending_exposure: 0.0,
                prior_terminated: true,
                zero_mortality_assumed: inp.annual_q_x == 0.0,
                death_claims: 0.0,
                loan_applicable: false,
                loan_balance: 0.0,
                max_loan_limit: 0.0,
                loan_interest: 0.0,
                loan_repayment: 0.0,
                active_cash_flows_abs: 0.0,
                post_maturity_settlement: 0.0,
            });
        }
    }

    Ok(PropertyCaseObservation {
        family: inp.family,
        maturity_month,
        contract_months: months,
        ..Default::default()
    })
}

fn build_ul_observation(
    inp: &LifeContractPropertyInput,
    fault: PropertyFaultInjection,
) -> Result<PropertyCaseObservation, String> {
    let mut prod = UniversalLifeProduct::new(
        "prop_ul",
        inp.issue_age,
        inp.face_amount,
        inp.annual_premium,
    );
    prod.premium_mode = 12;
    prod.guaranteed_interest_rate = 0.0;
    prod.guaranteed_rate_monthly = 0.0;
    prod.coi_rate_convention = CoiRateConvention::SimpleDivide;
    prod.charges = vec![Charge::new("policy_fee", 5.0)];

    let max_months = inp.maturity_month.max(1);
    let max_years = (max_months / 12) + 2;
    let mort = single_rate_mortality(inp.issue_age, inp.annual_q_x, max_years);
    let coi_table = RateTableBuilder::new("prop_coi")
        .add_dimension("issue_age", inp.issue_age, inp.issue_age)
        .add_dimension("policy_year", 1, max_years)
        .build_with_fill(1.2)
        .map_err(|e| e.to_string())?;
    let mut assumptions = FlexibleAssumptions::new(&mort, inp.crediting_rate);
    assumptions.coi_table = Some(&coi_table);
    assumptions.max_months = Some(max_months);

    let proj = FlexibleProductEngine::new()
        .project_ul(&prod, &assumptions, inp.initial_av)
        .map_err(|e| e.to_string())?;

    let scale = inp.bom_inforce.clamp(0.0, 1.0);
    let mut months = Vec::new();
    let mut prior_terminated = false;
    let mut last_av = inp.initial_av;

    for (i, p) in proj.periods.iter().enumerate() {
        let open = (p.bom_inforce * scale).clamp(0.0, 1.0);
        let end = (p.eom_inforce * scale).clamp(0.0, open);
        let drop = (open - end).max(0.0);
        let deaths = (open * p.mortality_rate).min(drop);
        let lapses = (drop - deaths).max(0.0);
        last_av = p.eom_account_value;
        let cap = (p.surrender_value * 0.90).max(0.0);
        let loan_bal = if inp.requested_loan == 0.0 {
            0.0
        } else if fault == PropertyFaultInjection::ExcessLoan {
            cap + inp.requested_loan
        } else {
            inp.requested_loan.min(cap)
        };
        let m = (i + 1) as u32;
        months.push(PropertyMonthObservation {
            month: m,
            opening_exposure: open,
            new_entries: 0.0,
            reinstatements: 0.0,
            deaths,
            lapses,
            maturities: if m == max_months && end > 0.0 {
                end
            } else {
                0.0
            },
            other_exits: 0.0,
            ending_exposure: if m == max_months { 0.0 } else { end },
            prior_terminated,
            zero_mortality_assumed: inp.annual_q_x == 0.0,
            death_claims: p.death_claims * scale,
            loan_applicable: inp.requested_loan > 0.0,
            loan_balance: loan_bal,
            max_loan_limit: cap,
            loan_interest: loan_bal * inp.loan_interest_rate / 12.0,
            loan_repayment: 0.0,
            active_cash_flows_abs: p.premium.abs()
                + p.death_claims.abs()
                + p.surrender_benefits.abs(),
            post_maturity_settlement: 0.0,
        });
        if end == 0.0 || m == max_months {
            prior_terminated = true;
        }
    }

    let first_post_m = months.len() as u32 + 1;
    let total_m = inp.projection_months.max(first_post_m);
    for m in first_post_m..=total_m {
        let inject = fault == PropertyFaultInjection::SecondDecrement && m == first_post_m;
        let settlement = if m == first_post_m && inp.simulate_post_maturity_settlement {
            last_av.max(100.0)
        } else {
            0.0
        };
        months.push(PropertyMonthObservation {
            month: m,
            opening_exposure: 0.0,
            new_entries: 0.0,
            reinstatements: 0.0,
            deaths: 0.0,
            lapses: if inject { 0.125 } else { 0.0 },
            maturities: 0.0,
            other_exits: 0.0,
            ending_exposure: 0.0,
            prior_terminated: true,
            zero_mortality_assumed: inp.annual_q_x == 0.0,
            death_claims: 0.0,
            loan_applicable: false,
            loan_balance: 0.0,
            max_loan_limit: 0.0,
            loan_interest: 0.0,
            loan_repayment: 0.0,
            active_cash_flows_abs: 0.0,
            post_maturity_settlement: settlement,
        });
    }

    Ok(PropertyCaseObservation {
        family: PropertyFamily::UniversalLife,
        maturity_month: Some(max_months),
        contract_months: months,
        ..Default::default()
    })
}

fn build_treaty_observation(
    inp: &ReinsurancePropertyInput,
) -> Result<PropertyCaseObservation, String> {
    let treaty = match inp.treaty_kind {
        TreatyVariantKind::Coinsurance => Treaty::Coinsurance(CoinsuranceTreaty {
            treaty_id: "prop_coins".into(),
            ceded_percentage: inp.ceded_percentage,
            commission_rate: Some(inp.commission_rate),
            effective_date: inp.effective_date,
            expiry_date: inp.expiry_date,
        }),
        TreatyVariantKind::Yrt => Treaty::Yrt(YrtTreaty {
            treaty_id: "prop_yrt".into(),
            retention: inp.retention,
            yrt_rates: vec![inp.yrt_rate; 105],
            min_age: 0,
            expiry_date: inp.expiry_date,
            effective_date: inp.effective_date,
        }),
    };
    ReinsuranceConfig {
        treaties: vec![treaty.clone()],
        assignments: vec![TreatyAssignment {
            product_codes: vec!["PROP".into()],
            treaty_id: treaty.id().into(),
        }],
    }
    .validate()
    .map_err(|e| e.to_string())?;

    let death_claims = inp.death_benefit_unit * 0.01 * inp.bom_inforce;
    let flow_in = PolicyMonthReinsuranceInput {
        projection_date: inp.projection_date,
        attained_age: inp.attained_age,
        bom_inforce: inp.bom_inforce,
        death_benefit_unit: inp.death_benefit_unit,
        reserve_or_av_unit: inp.reserve_or_av_unit,
        first_year_premium: inp.premium * inp.bom_inforce,
        renewal_premium: 0.0,
        death_claims,
        surrender_benefits: 0.0,
        maturity_benefit: 0.0,
        monthly: true,
    };
    let ceded = apply_policy_month(&treaty, &flow_in).map_err(|e| e.to_string())?;
    let active = treaty.is_active_on(inp.projection_date);
    let (gross_amount, ceded_amount, expected_ceded_cap) = match inp.treaty_kind {
        TreatyVariantKind::Coinsurance => (
            flow_in.first_year_premium,
            ceded.ceded_premium,
            flow_in.first_year_premium * inp.ceded_percentage,
        ),
        TreatyVariantKind::Yrt => {
            let naar = (inp.death_benefit_unit - inp.reserve_or_av_unit).max(0.0);
            let ceded_share = if naar > inp.retention && naar > 0.0 {
                (naar - inp.retention) / naar
            } else {
                0.0
            };
            (
                death_claims,
                ceded.ceded_death_claim,
                death_claims * ceded_share,
            )
        }
    };

    Ok(PropertyCaseObservation {
        family: PropertyFamily::ReinsuranceTreaty,
        treaty_months: vec![TreatyMonthObservation {
            month: 1,
            active,
            gross_amount,
            ceded_amount,
            net_amount: gross_amount - ceded_amount,
            expected_ceded_cap,
        }],
        ..Default::default()
    })
}

fn build_bond_observation(inp: &ZeroCouponBondPropertyInput) -> PropertyCaseObservation {
    let model = BondPortfolioAssetModel::new();
    let econ = MonthlyEconomicData {
        month: 0,
        risk_free_rate: inp.discount_yield,
        credit_spread: 0.0,
        yield_curve: Some(YieldCurve::new(vec![
            (12, inp.discount_yield),
            (120, inp.discount_yield),
        ])),
        factor_values: None,
        derived: Vec::new(),
        equity_return: None,
    };
    let total = inp.remaining_months.max(1);
    let mut bond_months = Vec::with_capacity(total as usize + 1);
    for step in 0..=total {
        let rem = total - step;
        let mut p = AssetPortfolio::new(0.0);
        p.bonds.push(BondHolding {
            holding_id: "prop_zcb".into(),
            par_value: inp.par_value,
            coupon_rate: inp.coupon_rate,
            remaining_months: rem,
            purchase_yield: inp.discount_yield,
            rating: "1".into(),
            asset_class: "Corporate".into(),
            purchase_spread: 0.0,
            purchase_month: 0,
            default_charge: inp.default_charge,
            expense_charge: 0.0,
            reset_interval_months: None,
            pik_fraction: inp.pik_fraction,
            pik_rate_trigger: None,
        });
        model.month_end_valuation(&mut p, &econ);
        bond_months.push(ZeroCouponMonthObservation {
            month: step + 1,
            remaining_months: rem,
            market_value: p.market_value,
            redemption_cash_flow: if rem == 0 { p.market_value } else { 0.0 },
        });
    }
    PropertyCaseObservation {
        family: PropertyFamily::ZeroCouponBond,
        maturity_month: Some(total + 1),
        par_value: inp.par_value,
        discount_yield: inp.discount_yield,
        coupon_rate: inp.coupon_rate,
        default_charge: inp.default_charge,
        pik_fraction: inp.pik_fraction,
        callable: inp.callable,
        bond_months,
        ..Default::default()
    }
}

/// Execute one [`PropertyGeneratedInput`] on real production models and evaluate `PROP-R1..R8`.
pub fn replay_property_input(
    input: &PropertyGeneratedInput,
    fault: PropertyFaultInjection,
    policy: &NumericalPolicy,
) -> Result<PropertyCaseEvaluation, String> {
    let obs = match input {
        PropertyGeneratedInput::LifeContract(c) if c.family == PropertyFamily::UniversalLife => {
            build_ul_observation(c, fault)?
        }
        PropertyGeneratedInput::LifeContract(c) => build_fixed_observation(c, fault)?,
        PropertyGeneratedInput::ReinsuranceTreaty(r) => build_treaty_observation(r)?,
        PropertyGeneratedInput::ZeroCouponBond(b) => build_bond_observation(b),
    };
    evaluate_property_case(&obs, policy)
}

fn check_invalid_case(case: &InvalidInputCase) -> Result<(), String> {
    let v: serde_json::Value = serde_json::from_str(&case.input_json)
        .map_err(|e| format!("bad invalid-case JSON: {e}"))?;
    match case.family {
        PropertyFamily::TermLife => {
            if let Some(face) = v.get("face_amount").and_then(serde_json::Value::as_f64) {
                FixedProductSpec::Term(TermLifeProduct::new("inv", 35, 10, face, 100.0))
                    .as_ref()
                    .validate()
                    .map_err(|e| e.to_string())
            } else {
                let q_ok = v
                    .get("annual_q_x")
                    .and_then(serde_json::Value::as_f64)
                    .is_some_and(f64::is_finite);
                if q_ok {
                    Ok(())
                } else {
                    Err("non-finite mortality rate".into())
                }
            }
        }
        PropertyFamily::WholeLife => {
            let age = v
                .get("issue_age")
                .and_then(serde_json::Value::as_u64)
                .map_or(999, |a| a as u32);
            validate_age(age).map(|_| ()).map_err(|e| e.to_string())
        }
        PropertyFamily::UniversalLife => {
            let av = if let Some(raw_av) = v.get("initial_av") {
                raw_av
                    .as_f64()
                    .ok_or_else(|| "non-finite initial_av".to_string())?
            } else {
                5_000.0
            };
            let Some(req) = v.get("requested_loan").and_then(serde_json::Value::as_f64) else {
                return Err("missing requested_loan".into());
            };
            if req > av * 0.90 {
                Err(format!("requested_loan ({req}) exceeds maximum limit"))
            } else {
                Ok(())
            }
        }
        PropertyFamily::ReinsuranceTreaty => {
            let treaty = if let Some(pct) = v
                .get("ceded_percentage")
                .and_then(serde_json::Value::as_f64)
            {
                Treaty::Coinsurance(CoinsuranceTreaty {
                    treaty_id: "inv_c".into(),
                    ceded_percentage: pct,
                    commission_rate: None,
                    effective_date: chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
                        .expect("literal date"),
                    expiry_date: None,
                })
            } else {
                let Some(ret) = v.get("retention").and_then(serde_json::Value::as_f64) else {
                    return Err("missing retention".into());
                };
                Treaty::Yrt(YrtTreaty {
                    treaty_id: "inv_y".into(),
                    retention: ret,
                    yrt_rates: vec![0.01],
                    min_age: 0,
                    effective_date: chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
                        .expect("literal date"),
                    expiry_date: None,
                })
            };
            ReinsuranceConfig {
                treaties: vec![treaty],
                assignments: vec![],
            }
            .validate()
            .map_err(|e| e.to_string())
        }
        PropertyFamily::ZeroCouponBond => {
            let Some(par) = v.get("par_value").and_then(serde_json::Value::as_f64) else {
                return Err("missing par_value".into());
            };
            validate_positive(par, "par_value")
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
    }
}

/// Run invalid-input matrix across all 5 families, returning `(tested, rejected)` counts.
pub fn run_invalid_input_matrix() -> BTreeMap<PropertyFamily, (usize, usize)> {
    let mut counts: BTreeMap<PropertyFamily, (usize, usize)> = PropertyFamily::ALL
        .into_iter()
        .map(|f| (f, (0usize, 0usize)))
        .collect();
    for case in generate_invalid_inputs() {
        let entry = counts.entry(case.family).or_insert((0, 0));
        entry.0 += 1;
        if check_invalid_case(&case).is_err() {
            entry.1 += 1;
        }
    }
    counts
}

/// Execute the full `#645` production property verification suite + regressions.
pub fn run_property_verification_suite(
    cfg: &PropertyRunConfig,
    policy: &NumericalPolicy,
) -> Result<PropertyVerificationReport, String> {
    let regressions = match cfg.regressions_dir.as_ref() {
        Some(dir) => load_regression_corpus(dir)?.1,
        None => Vec::new(),
    };
    let invalid_counts = run_invalid_input_matrix();
    let total_rules = property_rule_catalog().len();
    let mut stats = Vec::with_capacity(PropertyFamily::ALL.len());
    let mut failures = Vec::new();

    for family in PropertyFamily::ALL {
        let inputs = generate_family_inputs(family, cfg.seed, cfg.cases_per_family);
        let mut attempted = 0usize;
        let mut executed = 0usize;
        let mut discarded = 0usize;
        let mut discard_reasons = BTreeMap::new();
        let mut regs_exec = 0usize;
        let mut regs_pass = 0usize;

        if cfg.fault_injection == PropertyFaultInjection::VacuousFamily(family) {
            attempted = inputs.len();
            discarded = inputs.len();
            discard_reasons.insert("vacuous_filter_discarded".to_string(), inputs.len());
        } else {
            for (idx, inp) in inputs.into_iter().enumerate() {
                attempted += 1;
                executed += 1;
                let ev = replay_property_input(&inp, cfg.fault_injection, policy)?;
                if let Some(viol) = ev.violations.first() {
                    let (shrunk, shrink_steps) =
                        shrink_failing_input(&inp, viol.rule_id, |cand, target| {
                            matches!(
                                replay_property_input(cand, cfg.fault_injection, policy),
                                Ok(r) if r.violations.iter().any(|v| v.rule_id == target)
                            )
                        });
                    failures.push(PropertyFailureRecord {
                        family,
                        rule_id: viol.rule_id,
                        seed: cfg.seed,
                        generator_version: PROPERTY_GENERATOR_VERSION.to_string(),
                        case_index: idx,
                        regression_id: None,
                        initial_input_json: serde_json::to_string(&inp)
                            .map_err(|e| e.to_string())?,
                        shrunk_input_json: serde_json::to_string(&shrunk)
                            .map_err(|e| e.to_string())?,
                        shrink_steps,
                        expected: viol.expected.clone(),
                        observed: viol.observed.clone(),
                        reproducer_command: format!(
                            "rips-engine verify-property --seed {} --cases-per-family {}",
                            cfg.seed, cfg.cases_per_family
                        ),
                    });
                }
            }

            for reg in regressions.iter().filter(|r| r.family == family) {
                regs_exec += 1;
                let ev = replay_property_input(&reg.input, PropertyFaultInjection::None, policy)?;
                let matched = if reg.expect_failure {
                    ev.violations.iter().any(|v| v.rule_id == reg.violated_rule)
                } else {
                    ev.violations.is_empty()
                };
                if matched {
                    regs_pass += 1;
                } else {
                    failures.push(PropertyFailureRecord {
                        family,
                        rule_id: reg.violated_rule,
                        seed: reg.seed,
                        generator_version: reg.generator_version.clone(),
                        case_index: 0,
                        regression_id: Some(reg.case_id.clone()),
                        initial_input_json: serde_json::to_string(&reg.input)
                            .map_err(|e| e.to_string())?,
                        shrunk_input_json: serde_json::to_string(&reg.input)
                            .map_err(|e| e.to_string())?,
                        shrink_steps: 0,
                        expected: format!(
                            "regression {} match expect_failure={}",
                            reg.case_id, reg.expect_failure
                        ),
                        observed: format!("violations={:?}", ev.violations),
                        reproducer_command: format!(
                            "rips-engine verify-property --seed {}",
                            reg.seed
                        ),
                    });
                }
            }
        }

        let (inv_tested, inv_rejected) = match invalid_counts.get(&family) {
            Some(&(t, r)) => (t, r),
            None => (0, 0),
        };
        stats.push(FamilyExecutionStats {
            family,
            attempted_cases: attempted,
            executed_cases: executed,
            discarded_cases: discarded,
            discard_reasons,
            invalid_inputs_tested: inv_tested,
            invalid_inputs_rejected: inv_rejected,
            regressions_executed: regs_exec,
            regressions_passed: regs_pass,
            rules_evaluated: if executed > 0 { total_rules } else { 0 },
            vacuous: executed == 0,
        });
    }

    Ok(build_property_verification_report(
        cfg.seed,
        policy.policy_hash.clone(),
        cfg.cases_per_family,
        stats,
        failures,
    ))
}
