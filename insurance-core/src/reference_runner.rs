//! Independent production evaluation runner for `#644` reference portfolios.
//!
//! Dispatches each validated [`ReferenceCase`] to its real production model across
//! `actuarial-math`, `flexible-engine`, and `insurance-core` without mutating fixtures
//! or inventing default inputs.

use std::collections::BTreeMap;
use std::path::Path;

use actuarial_math::ad::Dual;
use actuarial_math::annuity::rila::{bs_call, bs_put};
use actuarial_math::common::asset_reconciliation::{
    AssetEventKind, BlockMonthCashObservation, HoldingMonthAssetObservation,
    ReportedPortfolioAssetTotal, reconcile_assets,
};
use actuarial_math::common::numerical::NumericalPolicy;
use actuarial_math::common::rate_table::RateTableBuilder;
use actuarial_math::common::reference_portfolio::{
    ObservedCaseOutput, ReferenceCalculationClass, ReferenceCase,
    ReferencePortfolioVerificationReport, evaluate_reference_portfolio,
    load_and_validate_portfolio,
};
use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
use actuarial_math::fixed::monthly::project_term_life;
use actuarial_math::fixed::reserves::{
    crvm_whole_life_reserves, net_level_premium_reserves, whole_life_values,
};
use actuarial_math::fixed::{FixedProductSpec, ProjectionAssumptions, TermLifeProduct};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::reinsurance::ReinsuranceConfig;
use actuarial_math::reinsurance::apply::{PolicyMonthReinsuranceInput, apply_policy_month};
use actuarial_math::reinsurance::treaty::{CoinsuranceTreaty, Treaty, TreatyAssignment, YrtTreaty};
use actuarial_math::scenario::riskneutral::norm_cdf;
use chrono::NaiveDate;
use flexible_engine::aggregation::compute_cte;
use flexible_engine::{
    Charge, CoiRateConvention, CycleStep, FlexibleAssumptions, FlexibleProductEngine,
    UniversalLifeProduct, WithdrawalSpec,
};
use rayon::prelude::*;
use serde_json::Value;

use crate::alm::krd_optimizer::bond_cash_flows;
use crate::alm::types::{AssetPortfolio, MonthlyEconomicData};
use crate::alm::{AssetModel, BondHolding, BondPortfolioAssetModel, YieldCurve};

/// Parallelism mode for reference-portfolio execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionMode {
    Sequential,
    Parallel,
}

fn req_field<'a>(inputs: &'a Value, key: &str, case_id: &str) -> Result<&'a Value, String> {
    inputs
        .get(key)
        .ok_or_else(|| format!("case '{case_id}': missing required input '{key}'"))
}

fn req_f64(inputs: &Value, key: &str, case_id: &str) -> Result<f64, String> {
    let val = req_field(inputs, key, case_id)?
        .as_f64()
        .ok_or_else(|| format!("case '{case_id}': input '{key}' must be finite f64"))?;
    if !val.is_finite() {
        return Err(format!("case '{case_id}': input '{key}' is non-finite"));
    }
    Ok(val)
}

fn req_u32(inputs: &Value, key: &str, case_id: &str) -> Result<u32, String> {
    let n = req_field(inputs, key, case_id)?
        .as_u64()
        .ok_or_else(|| format!("case '{case_id}': input '{key}' must be non-negative integer"))?;
    u32::try_from(n).map_err(|_| format!("case '{case_id}': input '{key}' overflows u32"))
}

fn req_str<'a>(inputs: &'a Value, key: &str, case_id: &str) -> Result<&'a str, String> {
    req_field(inputs, key, case_id)?
        .as_str()
        .ok_or_else(|| format!("case '{case_id}': input '{key}' must be string"))
}

fn req_f64_vec(inputs: &Value, key: &str, case_id: &str) -> Result<Vec<f64>, String> {
    let arr = req_field(inputs, key, case_id)?
        .as_array()
        .ok_or_else(|| format!("case '{case_id}': input '{key}' must be numeric array"))?;
    arr.iter()
        .enumerate()
        .map(|(i, v)| {
            let x = v
                .as_f64()
                .ok_or_else(|| format!("case '{case_id}': input '{key}[{i}]' must be numeric"))?;
            if !x.is_finite() {
                return Err(format!(
                    "case '{case_id}': input '{key}[{i}]' is non-finite"
                ));
            }
            Ok(x)
        })
        .collect()
}

fn single_age_mortality(issue_age: u32, rates: Vec<f64>) -> MortalityAssumptionSet {
    let n = rates.len() as u32;
    let table = MortalityTable::new(rates, issue_age, issue_age, n, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn make_bond(
    par_value: f64,
    coupon_rate: f64,
    remaining_months: u32,
    annual_yield: f64,
) -> BondHolding {
    BondHolding {
        holding_id: "ref_bond".to_string(),
        par_value,
        coupon_rate,
        remaining_months,
        purchase_yield: annual_yield,
        rating: "1".to_string(),
        asset_class: "Corporate".to_string(),
        purchase_spread: 0.0,
        purchase_month: 0,
        default_charge: 0.0,
        expense_charge: 0.0,
        reset_interval_months: None,
        pik_fraction: 0.0,
        pik_rate_trigger: None,
    }
}

fn flat_econ(annual_yield: f64) -> MonthlyEconomicData {
    MonthlyEconomicData {
        month: 0,
        risk_free_rate: annual_yield,
        credit_spread: 0.0,
        yield_curve: Some(YieldCurve::new(vec![
            (12, annual_yield),
            (120, annual_yield),
        ])),
        factor_values: None,
        derived: Vec::new(),
        equity_return: None,
    }
}

fn out(
    case_id: &str,
    inter: impl IntoIterator<Item = (&'static str, f64)>,
    finals: impl IntoIterator<Item = (&'static str, f64)>,
) -> ObservedCaseOutput {
    ObservedCaseOutput {
        case_id: case_id.to_string(),
        intermediates: inter.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        finals: finals
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    }
}

fn run_term(case: &ReferenceCase) -> Result<ObservedCaseOutput, String> {
    let (id, inp) = (&case.case_id, &case.inputs);
    match req_str(inp, "kind", id)? {
        "term_net_level" => {
            let age = req_u32(inp, "issue_age", id)?;
            let term = req_u32(inp, "term", id)?;
            let face = req_f64(inp, "face_amount", id)?;
            let prem = req_f64(inp, "annual_premium", id)?;
            let rate = req_f64(inp, "interest", id)?;
            let q = req_f64_vec(inp, "mortality_rates", id)?;
            let mort = single_age_mortality(age, q);
            let spec = FixedProductSpec::Term(TermLifeProduct::new(id, age, term, face, prem));
            let res = net_level_premium_reserves(&spec, &mort, rate).map_err(|e| e.to_string())?;
            Ok(out(
                id,
                [
                    ("net_level_premium_annual", face * res.net_premium),
                    ("terminal_reserve_y5", face * res.terminal[5]),
                    ("terminal_reserve_y10", face * res.terminal[10]),
                ],
                [
                    ("terminal_reserve_y15", face * res.terminal[15]),
                    ("terminal_reserve_y20", face * res.terminal[term as usize]),
                ],
            ))
        }
        "term_1y_zero_terminal" => {
            let age = req_u32(inp, "issue_age", id)?;
            let term = req_u32(inp, "term", id)?;
            let face = req_f64(inp, "face_amount", id)?;
            let prem = req_f64(inp, "annual_premium", id)?;
            let rate = req_f64(inp, "interest", id)?;
            let q = req_f64_vec(inp, "mortality_rates", id)?;
            let mort = single_age_mortality(age, q);
            let spec = FixedProductSpec::Term(TermLifeProduct::new(id, age, term, face, prem));
            let res = net_level_premium_reserves(&spec, &mort, rate).map_err(|e| e.to_string())?;
            Ok(out(
                id,
                [
                    ("net_level_premium_annual", face * res.net_premium),
                    ("terminal_reserve_y0", face * res.terminal[0]),
                ],
                [("terminal_reserve_y1", face * res.terminal[term as usize])],
            ))
        }
        "term_high_lapse_projection" => {
            let age = req_u32(inp, "issue_age", id)?;
            let term = req_u32(inp, "term", id)?;
            let face = req_f64(inp, "face_amount", id)?;
            let prem = req_f64(inp, "annual_premium", id)?;
            let disc = req_f64(inp, "discount_rate", id)?;
            let q_ann = req_f64(inp, "annual_mortality", id)?;
            let w_ann = req_f64(inp, "annual_lapse", id)?;
            let mort = single_age_mortality(age, vec![q_ann; term as usize]);
            let meta = LapseMetadata::new(
                "ref_lapse".to_string(),
                "MIT".to_string(),
                case.version.clone(),
                LapseBasis::HealthyLife,
            );
            let lapse = LapseTable::new_simple(vec![w_ann; term as usize], meta, 1, term)
                .map_err(|e| e.to_string())?;
            let assumptions = ProjectionAssumptions::new(&mort, disc).with_lapse(&lapse);
            let prod = TermLifeProduct::new(id, age, term, face, prem);
            let proj = project_term_life(&prod, &assumptions).map_err(|e| e.to_string())?;
            let p1 = proj.periods.first().ok_or("missing year-1 period")?;
            let p3 = proj.periods.get(2).ok_or("missing year-3 period")?;
            Ok(out(
                id,
                [
                    ("y1_eop_inforce", p1.eop_inforce),
                    ("y1_death_benefit", p1.death_benefit),
                    ("y3_eop_inforce", p3.eop_inforce),
                ],
                [
                    ("pv_premiums", proj.pv_premiums),
                    ("pv_benefits", proj.pv_benefits),
                    ("npv", proj.npv),
                ],
            ))
        }
        other => Err(format!("case '{id}': unsupported term kind '{other}'")),
    }
}

fn run_whole_life(case: &ReferenceCase) -> Result<ObservedCaseOutput, String> {
    let (id, inp) = (&case.case_id, &case.inputs);
    let age = req_u32(inp, "issue_age", id)?;
    let face = req_f64(inp, "face_amount", id)?;
    let prem_years = req_u32(inp, "premium_years", id)?;
    let rate = req_f64(inp, "interest", id)?;
    let q = req_f64_vec(inp, "mortality_rates", id)?;
    let mort = single_age_mortality(age, q);
    let wl = whole_life_values(age, None, &mort, rate).map_err(|e| e.to_string())?;
    let c0 = wl.one_year_term(0).ok_or("missing year-0 term cost")?;
    let spec = FixedProductSpec::WholeLife(actuarial_math::fixed::WholeLifeProduct::new(
        id, age, face, 0.0, prem_years,
    ));
    let nlp = net_level_premium_reserves(&spec, &mort, rate).map_err(|e| e.to_string())?;
    let crvm =
        crvm_whole_life_reserves(age, None, prem_years, &mort, rate).map_err(|e| e.to_string())?;
    Ok(out(
        id,
        [
            ("nsp_a_x", face * wl.a[0]),
            ("one_year_term_c0", face * c0),
            ("net_level_premium", face * nlp.net_premium),
        ],
        [
            ("terminal_reserve_y1", face * nlp.terminal[1]),
            ("terminal_reserve_y2", face * nlp.terminal[2]),
            ("crvm_reserve_y1", face * crvm.terminal[1]),
        ],
    ))
}

fn run_ul(case: &ReferenceCase) -> Result<ObservedCaseOutput, String> {
    let (id, inp) = (&case.case_id, &case.inputs);
    let kind = req_str(inp, "kind", id)?;
    let age = req_u32(inp, "issue_age", id)?;
    let face = req_f64(inp, "face_amount", id)?;
    let init_prem = req_f64(inp, "initial_premium", id)?;
    let ann_prem = req_f64(inp, "annual_premium", id)?;
    let mode = req_u32(inp, "premium_mode", id)?;
    let fee = req_f64(inp, "monthly_policy_fee", id)?;
    let coi_per_1000 = req_f64(inp, "annual_coi_per_1000", id)?;
    let credited = req_f64(inp, "credited_rate_annual", id)?;
    let max_months = req_u32(inp, "max_months", id)?;

    let mut prod = UniversalLifeProduct::new(id, age, face, ann_prem);
    prod.premium_mode = mode;
    prod.guaranteed_interest_rate = 0.0;
    prod.guaranteed_rate_monthly = 0.0;
    prod.coi_rate_convention = CoiRateConvention::SimpleDivide;
    prod.charges = vec![Charge::new("policy_fee", fee)];

    let mort = single_age_mortality(age, vec![0.0; 2]);
    let coi_table = RateTableBuilder::new("ref_coi")
        .add_dimension("issue_age", age, age)
        .add_dimension("policy_year", 1, 2)
        .build_with_fill(coi_per_1000)
        .map_err(|e| e.to_string())?;
    let mut assumptions = FlexibleAssumptions::new(&mort, credited);
    assumptions.coi_table = Some(&coi_table);
    assumptions.max_months = Some(max_months);

    if kind == "ul_av_withdrawal" {
        prod.cycle_steps = vec![
            CycleStep::ApplyLapse,
            CycleStep::ApplyPremium,
            CycleStep::DeductExpenseCharges,
            CycleStep::CalculateDeathBenefit,
            CycleStep::CalculateNAAR,
            CycleStep::DeductCOI,
            CycleStep::CreditInterest,
            CycleStep::ProcessWithdrawal,
            CycleStep::ApplyMortality,
            CycleStep::CalculateSurrenderValue,
            CycleStep::RecordEndOfPeriod,
        ];
        prod.withdrawal_spec = Some(WithdrawalSpec {
            free_withdrawal_pct: req_f64(inp, "free_withdrawal_pct", id)?,
            fee_per_withdrawal: req_f64(inp, "fee_per_withdrawal", id)?,
            available_after_year: 0,
            min_remaining_face: 25_000.0,
        });
        assumptions = assumptions.with_withdrawal_rate(req_f64(inp, "withdrawal_rate_annual", id)?);
    }

    let proj = FlexibleProductEngine::new()
        .project_ul(&prod, &assumptions, init_prem)
        .map_err(|e| e.to_string())?;

    match kind {
        "ul_rollforward" => {
            if proj.periods.len() < 3 {
                return Err(format!(
                    "case '{id}': expected 3 UL months, got {}",
                    proj.periods.len()
                ));
            }
            let (m1, m2, m3) = (&proj.periods[0], &proj.periods[1], &proj.periods[2]);
            Ok(out(
                id,
                [
                    ("m1_coi_charge", m1.coi_charge),
                    ("m1_eom_av", m1.eom_account_value),
                    ("m2_eom_av", m2.eom_account_value),
                ],
                [
                    ("m3_eom_av", m3.eom_account_value),
                    ("m3_surrender_value", m3.surrender_value),
                ],
            ))
        }
        "ul_floor_boundary" => {
            if proj.periods.len() != 1 || proj.termination_reason.is_none() {
                return Err(format!(
                    "case '{id}': expected 1 month + termination, got {} periods ({:?})",
                    proj.periods.len(),
                    proj.termination_reason
                ));
            }
            let m1 = &proj.periods[0];
            Ok(out(
                id,
                [
                    ("m1_coi_shortfall", m1.coi_charge_shortfall),
                    ("m1_interest_credited", m1.interest_credited),
                    ("m1_eom_av", m1.eom_account_value),
                ],
                [
                    ("m1_surrender_value", m1.surrender_value),
                    ("m1_eom_inforce", m1.eom_inforce),
                ],
            ))
        }
        "ul_av_withdrawal" => {
            if proj.periods.len() != 1 {
                return Err(format!(
                    "case '{id}': expected 1 UL withdrawal month, got {}",
                    proj.periods.len()
                ));
            }
            let m1 = &proj.periods[0];
            Ok(out(
                id,
                [
                    ("m1_interest_credited", m1.interest_credited),
                    ("m1_withdrawal", m1.withdrawal_amount),
                ],
                [
                    ("m1_eom_av", m1.eom_account_value),
                    ("m1_surrender_value", m1.surrender_value),
                ],
            ))
        }
        other => Err(format!("case '{id}': unsupported UL kind '{other}'")),
    }
}

fn run_annuity(case: &ReferenceCase) -> Result<ObservedCaseOutput, String> {
    let (id, inp) = (&case.case_id, &case.inputs);
    let (s, k, tau, r, q, sigma) = (
        req_f64(inp, "spot", id)?,
        req_f64(inp, "strike", id)?,
        req_f64(inp, "tau", id)?,
        req_f64(inp, "r", id)?,
        req_f64(inp, "q", id)?,
        req_f64(inp, "sigma", id)?,
    );
    let call = bs_call(s, k, tau, r, q, sigma);
    let put = bs_put(s, k, tau, r, q, sigma);
    let parity = (call - put)
        - (s * actuarial_math::common::det_math::exp(-q * tau)
            - k * actuarial_math::common::det_math::exp(-r * tau));
    Ok(out(
        id,
        [
            ("bs_call_price", call),
            ("put_call_parity_residual", parity),
        ],
        [("gmmb_put_value", put)],
    ))
}

fn run_reinsurance(case: &ReferenceCase) -> Result<ObservedCaseOutput, String> {
    let (id, inp) = (&case.case_id, &case.inputs);
    let date = NaiveDate::parse_from_str(req_str(inp, "projection_date", id)?, "%Y-%m-%d")
        .map_err(|e| format!("case '{id}': invalid projection_date: {e}"))?;
    let age = req_u32(inp, "attained_age", id)?;
    let kind = inp
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("ord_yrt_and_coinsurance");
    match kind {
        "ord_yrt_and_coinsurance" => {
            let input = PolicyMonthReinsuranceInput {
                projection_date: date,
                attained_age: age,
                bom_inforce: req_f64(inp, "bom_inforce", id)?,
                death_benefit_unit: req_f64(inp, "death_benefit_unit", id)?,
                reserve_or_av_unit: req_f64(inp, "reserve_or_av_unit", id)?,
                first_year_premium: req_f64(inp, "first_year_premium", id)?,
                renewal_premium: req_f64(inp, "renewal_premium", id)?,
                death_claims: req_f64(inp, "death_claims", id)?,
                surrender_benefits: req_f64(inp, "surrender_benefits", id)?,
                maturity_benefit: 0.0,
                monthly: true,
            };
            let coins = Treaty::Coinsurance(CoinsuranceTreaty {
                treaty_id: "ref_coins".to_string(),
                ceded_percentage: req_f64(inp, "coins_ceded_pct", id)?,
                commission_rate: Some(req_f64(inp, "coins_commission_rate", id)?),
                effective_date: NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(),
                expiry_date: None,
            });
            let yrt = Treaty::Yrt(YrtTreaty {
                treaty_id: "ref_yrt".to_string(),
                retention: req_f64(inp, "yrt_retention", id)?,
                yrt_rates: vec![req_f64(inp, "yrt_annual_rate", id)?],
                min_age: age,
                effective_date: NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(),
                expiry_date: None,
            });
            let cf = apply_policy_month(&coins, &input).map_err(|e| e.to_string())?;
            let yf = apply_policy_month(&yrt, &input).map_err(|e| e.to_string())?;
            Ok(out(
                id,
                [
                    ("coins_ceded_premium", cf.ceded_premium),
                    ("coins_ceding_commission", cf.ceding_commission),
                    ("coins_ceded_death_claim", cf.ceded_death_claim),
                    ("coins_ceded_surrender", cf.ceded_surrender),
                ],
                [
                    ("yrt_premium", yf.yrt_premium),
                    ("yrt_ceded_death_claim", yf.ceded_death_claim),
                ],
            ))
        }
        "bnd_zero_full_and_yrt_retention" => {
            let eff = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap();
            let claim = req_f64(inp, "coins_claim", id)?;
            let c_in = PolicyMonthReinsuranceInput {
                projection_date: date,
                attained_age: age,
                bom_inforce: 1.0,
                death_benefit_unit: claim,
                reserve_or_av_unit: 0.0,
                first_year_premium: 0.0,
                renewal_premium: 0.0,
                death_claims: claim,
                surrender_benefits: 0.0,
                maturity_benefit: 0.0,
                monthly: true,
            };
            let mk_coins = |tid: &str, ceded_percentage| {
                Treaty::Coinsurance(CoinsuranceTreaty {
                    treaty_id: tid.to_string(),
                    ceded_percentage,
                    commission_rate: None,
                    effective_date: eff,
                    expiry_date: None,
                })
            };
            let f0 = apply_policy_month(&mk_coins("c0", 0.0), &c_in).map_err(|e| e.to_string())?;
            let f1 = apply_policy_month(&mk_coins("c1", 1.0), &c_in).map_err(|e| e.to_string())?;

            let yrt = Treaty::Yrt(YrtTreaty {
                treaty_id: "ref_yrt_ret".to_string(),
                retention: req_f64(inp, "yrt_retention", id)?,
                yrt_rates: vec![req_f64(inp, "yrt_annual_rate", id)?],
                min_age: age,
                effective_date: eff,
                expiry_date: None,
            });
            let bom_inf = req_f64(inp, "bom_inforce", id)?;
            let rsv = req_f64(inp, "yrt_reserve_unit", id)?;
            let mk_yrt_in = |db, dc| PolicyMonthReinsuranceInput {
                projection_date: date,
                attained_age: age,
                bom_inforce: bom_inf,
                death_benefit_unit: db,
                reserve_or_av_unit: rsv,
                first_year_premium: 0.0,
                renewal_premium: 0.0,
                death_claims: dc,
                surrender_benefits: 0.0,
                maturity_benefit: 0.0,
                monthly: true,
            };
            let ya = apply_policy_month(
                &yrt,
                &mk_yrt_in(
                    req_f64(inp, "yrt_db_at_ret", id)?,
                    req_f64(inp, "yrt_claim_at_ret", id)?,
                ),
            )
            .map_err(|e| e.to_string())?;
            let yb = apply_policy_month(
                &yrt,
                &mk_yrt_in(
                    req_f64(inp, "yrt_db_above", id)?,
                    req_f64(inp, "yrt_claim_above", id)?,
                ),
            )
            .map_err(|e| e.to_string())?;
            Ok(out(
                id,
                [
                    ("coins_zero_ceded", f0.ceded_death_claim),
                    ("coins_zero_net", claim - f0.ceded_death_claim),
                    ("coins_full_ceded", f1.ceded_death_claim),
                    ("coins_full_net", claim - f1.ceded_death_claim),
                    ("yrt_at_ret_premium", ya.yrt_premium),
                    ("yrt_at_ret_claim", ya.ceded_death_claim),
                ],
                [
                    ("yrt_above_premium", yb.yrt_premium),
                    ("yrt_above_claim", yb.ceded_death_claim),
                ],
            ))
        }
        "adv_excluded_and_inactive_window" => {
            let fut_eff =
                NaiveDate::parse_from_str(req_str(inp, "future_effective_date", id)?, "%Y-%m-%d")
                    .map_err(|e| format!("case '{id}': invalid future_effective_date: {e}"))?;
            let past_exp =
                NaiveDate::parse_from_str(req_str(inp, "past_expiry_date", id)?, "%Y-%m-%d")
                    .map_err(|e| format!("case '{id}': invalid past_expiry_date: {e}"))?;
            let pct = req_f64(inp, "ceded_pct", id)?;
            let inactive_claim = req_f64(inp, "inactive_claim", id)?;
            let active_claim = req_f64(inp, "active_claim", id)?;
            let mk_claim_in = |dc| PolicyMonthReinsuranceInput {
                projection_date: date,
                attained_age: age,
                bom_inforce: 1.0,
                death_benefit_unit: dc,
                reserve_or_av_unit: 0.0,
                first_year_premium: 0.0,
                renewal_premium: 0.0,
                death_claims: dc,
                surrender_benefits: 0.0,
                maturity_benefit: 0.0,
                monthly: true,
            };
            let pre_t = Treaty::Coinsurance(CoinsuranceTreaty {
                treaty_id: "pre_coins".to_string(),
                ceded_percentage: pct,
                commission_rate: None,
                effective_date: fut_eff,
                expiry_date: None,
            });
            let exp_t = Treaty::Yrt(YrtTreaty {
                treaty_id: "exp_yrt".to_string(),
                retention: 0.0,
                yrt_rates: vec![0.012],
                min_age: age,
                effective_date: NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(),
                expiry_date: Some(past_exp),
            });
            let active_t = Treaty::Coinsurance(CoinsuranceTreaty {
                treaty_id: "active_coins".to_string(),
                ceded_percentage: pct,
                commission_rate: None,
                effective_date: NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(),
                expiry_date: None,
            });
            let pre_f = apply_policy_month(&pre_t, &mk_claim_in(inactive_claim))
                .map_err(|e| e.to_string())?;
            let exp_f = apply_policy_month(&exp_t, &mk_claim_in(inactive_claim))
                .map_err(|e| e.to_string())?;
            let cfg = ReinsuranceConfig {
                treaties: vec![active_t],
                assignments: vec![TreatyAssignment {
                    product_codes: vec![req_str(inp, "covered_product", id)?.to_string()],
                    treaty_id: "active_coins".to_string(),
                }],
            };
            let excl_ceded = match cfg.find_treaty_for(req_str(inp, "excluded_product", id)?) {
                Some(t) => {
                    apply_policy_month(t, &mk_claim_in(inactive_claim))
                        .map_err(|e| e.to_string())?
                        .ceded_death_claim
                }
                None => 0.0,
            };
            let act_t = cfg
                .find_treaty_for(req_str(inp, "covered_product", id)?)
                .ok_or("missing active treaty assignment")?;
            let act_f =
                apply_policy_month(act_t, &mk_claim_in(active_claim)).map_err(|e| e.to_string())?;
            Ok(out(
                id,
                [
                    ("pre_eff_ceded_claim", pre_f.ceded_death_claim),
                    ("expired_yrt_ceded", exp_f.ceded_death_claim),
                    ("excluded_coverage_ceded", excl_ceded),
                ],
                [
                    ("active_coins_ceded", act_f.ceded_death_claim),
                    ("active_coins_net", active_claim - act_f.ceded_death_claim),
                ],
            ))
        }
        other => Err(format!(
            "case '{id}': unsupported reinsurance kind '{other}'"
        )),
    }
}

fn run_bond_dcf(case: &ReferenceCase) -> Result<ObservedCaseOutput, String> {
    let (id, inp) = (&case.case_id, &case.inputs);
    let par = req_f64(inp, "par_value", id)?;
    let coupon = req_f64(inp, "coupon_rate", id)?;
    let months = req_u32(inp, "remaining_months", id)?;
    let annual_yield = req_f64(inp, "annual_yield", id)?;
    let econ = flat_econ(annual_yield);
    let model = BondPortfolioAssetModel::new();
    let holding = make_bond(par, coupon, months, annual_yield);

    let mut portfolio = AssetPortfolio::new(0.0);
    portfolio.bonds.push(holding.clone());
    model.month_end_valuation(&mut portfolio, &econ);

    match req_str(inp, "kind", id)? {
        "semiannual_coupon" => {
            let monthly_rate =
                actuarial_math::common::det_math::compound_monthly_rate(annual_yield);
            let pvs: BTreeMap<u32, f64> = bond_cash_flows(&holding)
                .into_iter()
                .map(|(m, cf)| {
                    (
                        m,
                        cf * actuarial_math::common::det_math::pow(1.0 + monthly_rate, -(m as f64)),
                    )
                })
                .collect();
            let get = |m| {
                pvs.get(&m)
                    .copied()
                    .ok_or_else(|| format!("case '{id}': missing bond cash flow at month {m}"))
            };
            Ok(out(
                id,
                [
                    ("pv_m6", get(6)?),
                    ("pv_m12", get(12)?),
                    ("pv_m18", get(18)?),
                    ("pv_m24", get(24)?),
                ],
                [("total_market_value", portfolio.market_value)],
            ))
        }
        "zero_coupon_boundary" => {
            let mut matured = AssetPortfolio::new(0.0);
            matured.bonds.push(make_bond(par, coupon, 0, annual_yield));
            model.month_end_valuation(&mut matured, &econ);
            Ok(out(
                id,
                [("matured_par_mv", matured.market_value)],
                [("zero_coupon_3y_mv", portfolio.market_value)],
            ))
        }
        "discount_sale_and_maturity_bridge" => {
            let mv = portfolio.market_value;
            let realized_gl = mv - par;
            let holdings = vec![HoldingMonthAssetObservation {
                scenario_id: 0,
                block_id: "BLK_REF".to_string(),
                month: 1,
                holding_id: "REF_BOND_ADV".to_string(),
                asset_class: "Corporate".to_string(),
                events: vec![AssetEventKind::ForcedSale],
                opening_units: par,
                sales_units: par,
                opening_book: par,
                book_sold: par,
                opening_market: par,
                sale_proceeds: mv,
                realized_gain_loss: realized_gl,
                unrealized_revaluation: -(par - mv) - realized_gl,
                ..HoldingMonthAssetObservation::default()
            }];
            let block_cash = vec![BlockMonthCashObservation {
                scenario_id: 0,
                block_id: "BLK_REF".to_string(),
                month: 1,
                sale_proceeds: mv,
                closing_cash: mv,
                forced_sales_count: 1,
                reported_book_value: mv,
                reported_market_value: mv,
                reported_realized_gains: realized_gl,
                ..BlockMonthCashObservation::default()
            }];
            let totals = vec![ReportedPortfolioAssetTotal {
                scenario_id: 0,
                month: 1,
                reported_cash: mv,
                reported_book_value: mv,
                reported_market_value: mv,
                reported_realized_gains: realized_gl,
            }];
            let rep = reconcile_assets(
                &holdings,
                &block_cash,
                &totals,
                &NumericalPolicy::default_policy(),
            )?;
            Ok(out(
                id,
                [
                    ("stressed_market_value", mv),
                    ("realized_loss_on_forced_sale", realized_gl),
                    ("reconcile_exceptions", rep.total_exception_count as f64),
                ],
                [("ending_cash_after_forced_sale", mv)],
            ))
        }
        other => Err(format!("case '{id}': unsupported bond kind '{other}'")),
    }
}

fn run_duration(case: &ReferenceCase) -> Result<ObservedCaseOutput, String> {
    let (id, inp) = (&case.case_id, &case.inputs);
    let par = req_f64(inp, "par_value", id)?;
    let coupon = req_f64(inp, "coupon_rate", id)?;
    let months = req_u32(inp, "remaining_months", id)?;
    let annual_yield = req_f64(inp, "annual_yield", id)?;
    let dy = req_f64(inp, "bump_dy", id)?;
    let mut portfolio = AssetPortfolio::new(0.0);
    portfolio
        .bonds
        .push(make_bond(par, coupon, months, annual_yield));
    let curve = YieldCurve::new(vec![(12, annual_yield), (120, annual_yield)]);
    let rep = BondPortfolioAssetModel::new()
        .duration_report(&portfolio, &curve, 0, dy)
        .ok_or_else(|| format!("case '{id}': duration_report returned None"))?;
    Ok(out(
        id,
        [("macaulay_duration", rep.macaulay)],
        [("effective_duration_1bp", rep.effective)],
    ))
}

fn norm_cdf_dual<const N: usize>(z: Dual<f64, N>) -> Dual<f64, N> {
    let val = norm_cdf(z.val);
    let pdf = actuarial_math::common::det_math::exp(-0.5 * z.val * z.val)
        / (2.0 * std::f64::consts::PI).sqrt();
    let mut d = [0.0; N];
    for (dst, &src) in d.iter_mut().zip(&z.d) {
        *dst = pdf * src;
    }
    Dual::from_parts(val, d)
}

fn run_greeks(case: &ReferenceCase) -> Result<ObservedCaseOutput, String> {
    let (id, inp) = (&case.case_id, &case.inputs);
    let (s0, k, tau, r, q, sig0) = (
        req_f64(inp, "spot", id)?,
        req_f64(inp, "strike", id)?,
        req_f64(inp, "tau", id)?,
        req_f64(inp, "r", id)?,
        req_f64(inp, "q", id)?,
        req_f64(inp, "sigma", id)?,
    );
    let (ds, dsig, dr) = (
        req_f64(inp, "ds", id)?,
        req_f64(inp, "dsigma", id)?,
        req_f64(inp, "dr", id)?,
    );
    let delta_fd =
        (bs_put(s0 + ds, k, tau, r, q, sig0) - bs_put(s0 - ds, k, tau, r, q, sig0)) / (2.0 * ds);
    let vega_fd = (bs_put(s0, k, tau, r, q, sig0 + dsig) - bs_put(s0, k, tau, r, q, sig0 - dsig))
        / (2.0 * dsig);
    let rho_fd =
        (bs_put(s0, k, tau, r + dr, q, sig0) - bs_put(s0, k, tau, r - dr, q, sig0)) / (2.0 * dr);

    let s = Dual::<f64, 2>::variable(s0, 0);
    let sig = Dual::<f64, 2>::variable(sig0, 1);
    let sqrt_t = tau.sqrt();
    let d1 = ((s / k).ln() + (r - q + sig * sig * 0.5) * tau) / (sig * sqrt_t);
    let d2 = d1 - sig * sqrt_t;
    let put_ad = norm_cdf_dual(-d2) * (k * actuarial_math::common::det_math::exp(-r * tau))
        - s * norm_cdf_dual(-d1) * actuarial_math::common::det_math::exp(-q * tau);
    Ok(out(
        id,
        [
            ("put_delta_fd", delta_fd),
            ("put_vega_fd", vega_fd),
            ("put_rho_fd", rho_fd),
        ],
        [("put_delta_ad", put_ad.d[0]), ("put_vega_ad", put_ad.d[1])],
    ))
}

fn run_cte(case: &ReferenceCase) -> Result<ObservedCaseOutput, String> {
    let (id, inp) = (&case.case_id, &case.inputs);
    match inp.get("kind").and_then(|v| v.as_str()) {
        Some("cte_bridge") => {
            let pol_a = req_f64_vec(inp, "policy_a_reserves", id)?;
            let pol_b = req_f64_vec(inp, "policy_b_reserves", id)?;
            if pol_a.len() != pol_b.len() {
                return Err(format!(
                    "case '{id}': policy_a_reserves ({}) != policy_b_reserves ({})",
                    pol_a.len(),
                    pol_b.len()
                ));
            }
            let level = req_f64(inp, "cte_level", id)?;
            let agg_floor = req_f64(inp, "aggregate_floor", id)?;
            let cte_a = compute_cte(&pol_a, level)
                .map_err(|e| e.to_string())?
                .reserve;
            let cte_b = compute_cte(&pol_b, level)
                .map_err(|e| e.to_string())?
                .reserve;
            let standalone_sum = cte_a + cte_b;
            let agg_vec: Vec<f64> = pol_a.iter().zip(pol_b.iter()).map(|(a, b)| a + b).collect();
            let agg_cte = compute_cte(&agg_vec, level)
                .map_err(|e| e.to_string())?
                .reserve;
            let div_credit = agg_cte - standalone_sum;
            let floor_lift = (agg_floor - agg_cte).max(0.0);
            let reported = standalone_sum + div_credit + floor_lift;

            let d = chrono::NaiveDate::from_ymd_opt(2026, 12, 14).ok_or("invalid date")?;
            let exp = [cte_a, cte_b]
                .into_iter()
                .enumerate()
                .map(|(i, _)| actuarial_math::common::ExpectedReserveUnit {
                    scenario_id: 0,
                    block_id: "BLK_CTE".into(),
                    month: 1,
                    policy_id: format!("P{i}"),
                    basis: "statutory".into(),
                    expected_kind: actuarial_math::common::ExpectedReserveKind::FreshValuation,
                    expected_source_month: Some(1),
                    expected_source_date: Some(d),
                    expected_method: String::new(),
                    expected_edition: String::new(),
                    expected_execution_path: String::new(),
                    exemption_reason: None,
                    allow_zero: true,
                    allow_negative: false,
                })
                .collect::<Vec<_>>();
            let prod = [cte_a, cte_b]
                .into_iter()
                .enumerate()
                .map(
                    |(i, amt)| actuarial_math::common::ProducedReserveObservation {
                        scenario_id: 0,
                        block_id: "BLK_CTE".into(),
                        month: 1,
                        policy_id: format!("P{i}"),
                        basis: "statutory".into(),
                        produced_kind: actuarial_math::common::ProducedReserveKind::FreshValuation,
                        amount: amt,
                        source_month: Some(1),
                        source_date: Some(d),
                        method: String::new(),
                        edition: String::new(),
                        execution_path: "cte_standalone".into(),
                    },
                )
                .collect::<Vec<_>>();
            let bridges = vec![actuarial_math::common::ReportedBlockReserveBridge {
                scenario_id: 0,
                block_id: "BLK_CTE".into(),
                month: 1,
                basis: "statutory".into(),
                reported_block_total: reported,
                overlays: vec![
                    actuarial_math::common::AggregateOverlayItem {
                        kind: actuarial_math::common::AggregateOverlayKind::Diversification,
                        item_id: "cte_diversification".into(),
                        amount: div_credit,
                    },
                    actuarial_math::common::AggregateOverlayItem {
                        kind: actuarial_math::common::AggregateOverlayKind::Floor,
                        item_id: "cte_floor".into(),
                        amount: floor_lift,
                    },
                ],
            }];
            let tot = vec![actuarial_math::common::ReportedPortfolioReserveTotal {
                scenario_id: 0,
                month: 1,
                basis: "statutory".into(),
                reported_portfolio_total: reported,
            }];
            let rep = actuarial_math::common::reconcile_reserve_coverage(
                &exp,
                &prod,
                &bridges,
                &tot,
                &actuarial_math::common::NumericalPolicy::default_policy(),
            )?;
            if !rep.all_passed() {
                return Err(format!(
                    "case '{id}': reserve coverage bridge failed: {rep:?}"
                ));
            }
            Ok(out(
                id,
                [
                    ("standalone_sum", standalone_sum),
                    ("aggregate_cte", agg_cte),
                    ("diversification_credit", div_credit),
                    ("floor_lift", floor_lift),
                ],
                [("reported_block_reserve", reported)],
            ))
        }
        None | Some("cte_noninteger") => {
            let reserves = req_f64_vec(inp, "reserves", id)?;
            let p_lvl = req_f64(inp, "cte_level_primary", id)?;
            let t_lvl = req_f64(inp, "cte_level_tail", id)?;
            let mean = compute_cte(&reserves, 0.0)
                .map_err(|e| e.to_string())?
                .reserve;
            let tail = compute_cte(&reserves, t_lvl)
                .map_err(|e| e.to_string())?
                .reserve;
            let prim = compute_cte(&reserves, p_lvl)
                .map_err(|e| e.to_string())?
                .reserve;
            Ok(out(
                id,
                [("mean_level_0", mean), ("cte_80_worst_one", tail)],
                [("cte_70_noninteger", prim)],
            ))
        }
        Some(other) => Err(format!("case '{id}': unsupported cte kind '{other}'")),
    }
}

/// Execute one validated [`ReferenceCase`] using its corresponding production model.
pub fn execute_reference_case(case: &ReferenceCase) -> Result<ObservedCaseOutput, String> {
    match case.class {
        ReferenceCalculationClass::TermProspectiveReserve => run_term(case),
        ReferenceCalculationClass::WholeLifeCommutation => run_whole_life(case),
        ReferenceCalculationClass::SequentialUlValues => run_ul(case),
        ReferenceCalculationClass::AnnuityGuarantees => run_annuity(case),
        ReferenceCalculationClass::ReinsuranceTreaty => run_reinsurance(case),
        ReferenceCalculationClass::DiscountedBondCashFlows => run_bond_dcf(case),
        ReferenceCalculationClass::DurationByRepricing => run_duration(case),
        ReferenceCalculationClass::FiniteDifferenceGreeks => run_greeks(case),
        ReferenceCalculationClass::StochasticAggregation => run_cte(case),
    }
}

/// Execute all reference cases sequentially or via Rayon in deterministic `case_id` order.
pub fn execute_reference_portfolio(
    cases: &[ReferenceCase],
    mode: ExecutionMode,
) -> Result<Vec<ObservedCaseOutput>, String> {
    let mut out = match mode {
        ExecutionMode::Sequential => cases
            .iter()
            .map(execute_reference_case)
            .collect::<Result<Vec<_>, _>>()?,
        ExecutionMode::Parallel => cases
            .par_iter()
            .map(execute_reference_case)
            .collect::<Result<Vec<_>, _>>()?,
    };
    out.sort_by(|a, b| a.case_id.cmp(&b.case_id));
    Ok(out)
}

/// Load, SHA-256 verify, execute on production models, and evaluate a reference portfolio dir.
pub fn verify_reference_portfolio_dir(
    version_dir: &Path,
    prior_version_dir: Option<&Path>,
    numerical_policy: &NumericalPolicy,
    mode: ExecutionMode,
) -> Result<ReferencePortfolioVerificationReport, Vec<String>> {
    let (manifest, cases, manifest_hash) = load_and_validate_portfolio(version_dir)?;
    let prior_loaded = prior_version_dir
        .map(load_and_validate_portfolio)
        .transpose()?;
    let observed = execute_reference_portfolio(&cases, mode).map_err(|e| vec![e])?;
    let prior_ref = prior_loaded.as_ref().map(|(m, c, _)| (m, c.as_slice()));
    evaluate_reference_portfolio(
        &manifest,
        &manifest_hash,
        &cases,
        &observed,
        numerical_policy,
        prior_ref,
    )
    .map_err(|e| vec![e])
}
