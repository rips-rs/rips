//! Pure property-based contract invariants, seeded family generators, deterministic
//! counterexample shrinker, and vacuous-coverage governance (`spec/property-invariants/`,
//! `#645` PROP-01..03).

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use serde::{Deserialize, Serialize};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::numerical::NumericalPolicy;

pub const PROPERTY_INVARIANTS_EVIDENCE_KEY: &str = "property_invariants_verification";
pub const PROPERTY_GENERATOR_VERSION: &str = "prop-gen-v1.0.0";
pub const MAX_STORED_PROPERTY_FAILURES: usize = 64;
pub const PROPERTY_EXPOSURE_METRIC_ID: &str = "inforce_exposure";
pub const PROPERTY_VALUE_METRIC_ID: &str = "account_value";
pub const PROPERTY_CASH_FLOW_METRIC_ID: &str = "cash_flow";

const fn ymd(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).expect("valid literal calendar date")
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PropertyFamily {
    #[default]
    TermLife = 0,
    WholeLife = 1,
    UniversalLife = 2,
    ReinsuranceTreaty = 3,
    ZeroCouponBond = 4,
}

impl PropertyFamily {
    pub const ALL: [Self; 5] = [
        Self::TermLife,
        Self::WholeLife,
        Self::UniversalLife,
        Self::ReinsuranceTreaty,
        Self::ZeroCouponBond,
    ];
    pub const fn as_str(self) -> &'static str {
        [
            "term_life",
            "whole_life",
            "universal_life",
            "reinsurance_treaty",
            "zero_coupon_bond",
        ][self as usize]
    }
}

/// Property rule identifiers governed by `PROP-02` (`REQ-201`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropertyRuleId {
    PropR1SurvivalBounds = 0,
    PropR2DeathsWithinExposure = 1,
    PropR3ExclusiveExits = 2,
    PropR4LoanConstraints = 3,
    PropR5MaturityCessation = 4,
    PropR6ZeroMortalityClaims = 5,
    PropR7TreatyLimits = 6,
    PropR8ZeroCouponConvergence = 7,
}

impl PropertyRuleId {
    pub const ALL: [Self; 8] = [
        Self::PropR1SurvivalBounds,
        Self::PropR2DeathsWithinExposure,
        Self::PropR3ExclusiveExits,
        Self::PropR4LoanConstraints,
        Self::PropR5MaturityCessation,
        Self::PropR6ZeroMortalityClaims,
        Self::PropR7TreatyLimits,
        Self::PropR8ZeroCouponConvergence,
    ];
    pub const fn as_str(self) -> &'static str {
        [
            "PROP-R1", "PROP-R2", "PROP-R3", "PROP-R4", "PROP-R5", "PROP-R6", "PROP-R7", "PROP-R8",
        ][self as usize]
    }
}

/// Machine-readable property specification with declared preconditions and exclusions (`REQ-202`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PropertyRuleSpec {
    pub rule_id: PropertyRuleId,
    pub name: String,
    pub applicable_families: Vec<PropertyFamily>,
    pub preconditions: Vec<String>,
    pub exclusions: Vec<String>,
}

/// Canonical catalog of `#645` contract & asset invariants (`PROP-R1..R8`).
pub fn property_rule_catalog() -> Vec<PropertyRuleSpec> {
    use PropertyFamily::{ReinsuranceTreaty, TermLife, UniversalLife, WholeLife, ZeroCouponBond};
    use PropertyRuleId::*;
    let life = vec![TermLife, WholeLife, UniversalLife];
    let mk = |rule_id, name: &str, fams, pre: &[&str], exc: &[&str]| PropertyRuleSpec {
        rule_id,
        name: name.into(),
        applicable_families: fams,
        preconditions: pre.iter().map(|s| (*s).into()).collect(),
        exclusions: exc.iter().map(|s| (*s).into()).collect(),
    };
    vec![
        mk(
            PropR1SurvivalBounds,
            "Survival bounds & monotone exposure",
            life.clone(),
            &["exposure in [0,1]", "entries==0 && reinst==0"],
            &["entries/reinst > 0"],
        ),
        mk(
            PropR2DeathsWithinExposure,
            "Deaths bounded by opening exposure",
            life.clone(),
            &["finite non-negative deaths/opening"],
            &["reinsurance or bonds"],
        ),
        mk(
            PropR3ExclusiveExits,
            "Exclusive decrements and single exit",
            life.clone(),
            &["finite non-negative exits"],
            &["non-contract families"],
        ),
        mk(
            PropR4LoanConstraints,
            "Loan principal within limit & accrual",
            vec![WholeLife, UniversalLife],
            &["loan_applicable"],
            &["term_life", "!loan_applicable"],
        ),
        mk(
            PropR5MaturityCessation,
            "Zero active cash flows post-maturity",
            life.clone(),
            &["month > maturity_month"],
            &["post_maturity_settlement >= 0"],
        ),
        mk(
            PropR6ZeroMortalityClaims,
            "Zero deaths/claims under q_x == 0",
            life,
            &["zero_mortality_assumed"],
            &["q_x > 0"],
        ),
        mk(
            PropR7TreatyLimits,
            "Ceded within gross/cap & net = gross-ceded",
            vec![ReinsuranceTreaty],
            &["valid treaty metadata"],
            &["direct policies"],
        ),
        mk(
            PropR8ZeroCouponConvergence,
            "Zero-coupon pull-to-par & redemption",
            vec![ZeroCouponBond],
            &["coupon==default==pik==0", "!callable && r>=0"],
            &["coupon/default/PIK/callable/r<0"],
        ),
    ]
}

/// Boundary regime explicitly exercised by generated cases (`REQ-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropertyBoundaryTag {
    Standard,
    BoundaryAge,
    LeapDate,
    Anniversary,
    ShortDuration,
    ZeroBalance,
    ExtremeRate,
    FractionalExposure,
    LoanLimit,
    TerminalMaturity,
    ZeroMortality,
    PostMaturitySettlement,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifeContractPropertyInput {
    pub family: PropertyFamily,
    pub boundary: PropertyBoundaryTag,
    pub issue_date: NaiveDate,
    pub issue_age: u32,
    pub term_years: u32,
    pub maturity_month: u32,
    pub projection_months: u32,
    pub face_amount: f64,
    pub initial_av: f64,
    pub annual_premium: f64,
    pub crediting_rate: f64,
    pub annual_q_x: f64,
    pub annual_lapse_rate: f64,
    pub bom_inforce: f64,
    pub requested_loan: f64,
    pub loan_interest_rate: f64,
    pub simulate_post_maturity_settlement: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TreatyVariantKind {
    Coinsurance,
    Yrt,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReinsurancePropertyInput {
    pub boundary: PropertyBoundaryTag,
    pub treaty_kind: TreatyVariantKind,
    pub projection_date: NaiveDate,
    pub effective_date: NaiveDate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry_date: Option<NaiveDate>,
    pub attained_age: u32,
    pub bom_inforce: f64,
    pub death_benefit_unit: f64,
    pub reserve_or_av_unit: f64,
    pub premium: f64,
    pub ceded_percentage: f64,
    pub commission_rate: f64,
    pub retention: f64,
    pub yrt_rate: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZeroCouponBondPropertyInput {
    pub boundary: PropertyBoundaryTag,
    pub par_value: f64,
    pub remaining_months: u32,
    pub discount_yield: f64,
    pub coupon_rate: f64,
    pub default_charge: f64,
    pub pik_fraction: f64,
    pub callable: bool,
}

/// Serializable, shrinkable contract or economic-path test case across the 5 families.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PropertyGeneratedInput {
    LifeContract(LifeContractPropertyInput),
    ReinsuranceTreaty(ReinsurancePropertyInput),
    ZeroCouponBond(ZeroCouponBondPropertyInput),
}

impl PropertyGeneratedInput {
    pub const fn family(&self) -> PropertyFamily {
        match self {
            Self::LifeContract(x) => x.family,
            Self::ReinsuranceTreaty(_) => PropertyFamily::ReinsuranceTreaty,
            Self::ZeroCouponBond(_) => PropertyFamily::ZeroCouponBond,
        }
    }

    pub const fn boundary(&self) -> PropertyBoundaryTag {
        match self {
            Self::LifeContract(x) => x.boundary,
            Self::ReinsuranceTreaty(x) => x.boundary,
            Self::ZeroCouponBond(x) => x.boundary,
        }
    }
}

/// Deterministic seeded generator producing boundary cases first, followed by uniform valid cases.
pub fn generate_family_inputs(
    family: PropertyFamily,
    seed: u64,
    count: usize,
) -> Vec<PropertyGeneratedInput> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed ^ (0x51A7_0001 + family as u64));
    (0..count)
        .map(|idx| match family {
            PropertyFamily::TermLife
            | PropertyFamily::WholeLife
            | PropertyFamily::UniversalLife => {
                PropertyGeneratedInput::LifeContract(gen_life_contract(family, idx, &mut rng))
            }
            PropertyFamily::ReinsuranceTreaty => {
                PropertyGeneratedInput::ReinsuranceTreaty(gen_reinsurance(idx, &mut rng))
            }
            PropertyFamily::ZeroCouponBond => {
                PropertyGeneratedInput::ZeroCouponBond(gen_zero_coupon(idx, &mut rng))
            }
        })
        .collect()
}

fn pick_date(idx: usize) -> NaiveDate {
    const DATES: [(i32, u32, u32); 5] = [
        (2024, 2, 29),
        (2028, 2, 29),
        (2026, 1, 1),
        (2026, 12, 31),
        (2025, 3, 15),
    ];
    let (y, m, d) = DATES[idx % DATES.len()];
    ymd(y, m, d)
}

fn rand_range_f64(rng: &mut ChaCha8Rng, lo: f64, hi: f64) -> f64 {
    lo + (hi - lo) * rng.random::<f64>()
}

fn gen_life_contract(
    family: PropertyFamily,
    idx: usize,
    rng: &mut ChaCha8Rng,
) -> LifeContractPropertyInput {
    let ages = if family == PropertyFamily::WholeLife {
        [0, 18, 55, 85, 98]
    } else {
        [0, 18, 45, 70, 95]
    };
    let issue_age = if family == PropertyFamily::WholeLife && idx == 0 {
        99
    } else {
        ages[idx % 5]
    };
    let term_years = (rng.random::<u32>() % 5) + 1;
    let maturity_month = if family == PropertyFamily::TermLife {
        term_years * 12
    } else if family == PropertyFamily::WholeLife {
        ((100 - issue_age) * 12).min(24)
    } else {
        (rng.random::<u32>() % 12) + 3
    };
    let initial_av = if family == PropertyFamily::UniversalLife && !idx.is_multiple_of(5) {
        rand_range_f64(rng, 1_000.0, 40_000.0).round()
    } else {
        0.0
    };
    let mut x = LifeContractPropertyInput {
        family,
        boundary: match (family, idx % 4) {
            (PropertyFamily::TermLife, 0) => PropertyBoundaryTag::ShortDuration,
            (PropertyFamily::TermLife, _) => PropertyBoundaryTag::Anniversary,
            (_, 0) => PropertyBoundaryTag::TerminalMaturity,
            _ => PropertyBoundaryTag::LoanLimit,
        },
        issue_date: pick_date(idx),
        issue_age,
        term_years,
        maturity_month,
        projection_months: maturity_month + 3,
        face_amount: rand_range_f64(rng, 10_000.0, 300_000.0).round(),
        initial_av,
        annual_premium: rand_range_f64(rng, 200.0, 6_000.0).round(),
        crediting_rate: rand_range_f64(rng, 0.0, 0.10),
        annual_q_x: if idx.is_multiple_of(6) {
            0.0
        } else {
            rand_range_f64(rng, 0.0005, 0.18)
        },
        annual_lapse_rate: rand_range_f64(rng, 0.0, 0.10),
        bom_inforce: rand_range_f64(rng, 0.05, 1.0),
        requested_loan: if family == PropertyFamily::TermLife {
            0.0
        } else {
            rand_range_f64(rng, 0.0, 2_000.0).round()
        },
        loan_interest_rate: rand_range_f64(rng, 0.02, 0.08),
        simulate_post_maturity_settlement: family == PropertyFamily::UniversalLife
            && idx.is_multiple_of(8),
    };
    match (family, idx) {
        (PropertyFamily::UniversalLife, 0) => {
            x.boundary = PropertyBoundaryTag::PostMaturitySettlement;
            x.issue_date = ymd(2024, 2, 29);
            x.maturity_month = 6;
            x.projection_months = 9;
            x.initial_av = 15_000.0;
            x.requested_loan = 0.0;
            x.simulate_post_maturity_settlement = true;
        }
        (PropertyFamily::UniversalLife, 1) => {
            x.boundary = PropertyBoundaryTag::ZeroBalance;
            x.issue_date = ymd(2026, 1, 1);
            x.annual_premium = 0.0;
            x.crediting_rate = 0.0;
            x.requested_loan = 0.0;
        }
        (PropertyFamily::UniversalLife, 2) => {
            x.boundary = PropertyBoundaryTag::ExtremeRate;
            x.issue_date = ymd(2028, 2, 29);
            x.initial_av = 12_000.0;
            x.crediting_rate = 0.12;
            x.requested_loan = 4_000.0;
        }
        (_, 0) => {
            x.boundary = PropertyBoundaryTag::BoundaryAge;
            x.issue_date = ymd(2026, 1, 1);
            x.bom_inforce = 1.0;
        }
        (_, 1) => {
            x.boundary = PropertyBoundaryTag::LeapDate;
            x.issue_date = ymd(2024, 2, 29);
            x.initial_av = 0.0;
            x.requested_loan = 1_500.0;
        }
        (_, 2) => {
            x.boundary = PropertyBoundaryTag::ZeroMortality;
            x.issue_date = ymd(2028, 2, 29);
            x.annual_q_x = 0.0;
        }
        (_, 3) => {
            x.boundary = PropertyBoundaryTag::FractionalExposure;
            x.bom_inforce = 0.125;
        }
        _ => {}
    }
    x
}

fn gen_reinsurance(idx: usize, rng: &mut ChaCha8Rng) -> ReinsurancePropertyInput {
    let eff = ymd(2024, 2, 29);
    let proj = if idx == 0 {
        eff
    } else if idx == 1 {
        ymd(2028, 2, 29)
    } else {
        ymd(2026, (idx as u32 % 12) + 1, 15)
    };
    ReinsurancePropertyInput {
        boundary: if idx < 2 {
            PropertyBoundaryTag::LeapDate
        } else {
            PropertyBoundaryTag::FractionalExposure
        },
        treaty_kind: if idx.is_multiple_of(2) {
            TreatyVariantKind::Coinsurance
        } else {
            TreatyVariantKind::Yrt
        },
        projection_date: proj,
        effective_date: eff,
        expiry_date: (idx % 5 == 4).then(|| ymd(2025, 12, 31)),
        attained_age: [0, 18, 45, 75, 99][idx % 5],
        bom_inforce: if idx == 0 {
            0.001
        } else {
            rand_range_f64(rng, 0.05, 1.0)
        },
        death_benefit_unit: rand_range_f64(rng, 50_000.0, 500_000.0).round(),
        reserve_or_av_unit: rand_range_f64(rng, 0.0, 100_000.0).round(),
        premium: rand_range_f64(rng, 100.0, 5_000.0).round(),
        ceded_percentage: if idx == 0 {
            0.0
        } else if idx == 2 {
            1.0
        } else {
            rand_range_f64(rng, 0.05, 0.90)
        },
        commission_rate: rand_range_f64(rng, 0.0, 0.25),
        retention: rand_range_f64(rng, 10_000.0, 250_000.0).round(),
        yrt_rate: rand_range_f64(rng, 0.0005, 0.05),
    }
}

fn gen_zero_coupon(idx: usize, rng: &mut ChaCha8Rng) -> ZeroCouponBondPropertyInput {
    let (boundary, par_value, remaining_months, discount_yield) = match idx {
        0 => (PropertyBoundaryTag::ShortDuration, 100_000.0, 1, 0.05),
        1 => (PropertyBoundaryTag::ExtremeRate, 250_000.0, 12, 0.0),
        _ => (
            PropertyBoundaryTag::Standard,
            rand_range_f64(rng, 10_000.0, 1_000_000.0).round(),
            (rng.random::<u32>() % 24) + 1,
            rand_range_f64(rng, 0.0, 0.12),
        ),
    };
    ZeroCouponBondPropertyInput {
        boundary,
        par_value,
        remaining_months,
        discount_yield,
        coupon_rate: 0.0,
        default_charge: 0.0,
        pik_fraction: 0.0,
        callable: false,
    }
}

/// Negative test-matrix entry verifying explicit validation errors (never silent clamping) (`REQ-102`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvalidInputCase {
    pub family: PropertyFamily,
    pub case_label: String,
    pub input_json: String,
    pub expected_rejection_reason: String,
}

/// Return deterministic invalid inputs spanning all 5 families.
pub fn generate_invalid_inputs() -> Vec<InvalidInputCase> {
    use PropertyFamily::*;
    let mk = |family, l: &str, j: &str, r: &str| InvalidInputCase {
        family,
        case_label: l.into(),
        input_json: j.into(),
        expected_rejection_reason: r.into(),
    };
    vec![
        mk(
            TermLife,
            "term_neg_face",
            r#"{"face_amount":-10000.0}"#,
            "face_amount > 0",
        ),
        mk(
            TermLife,
            "term_nan_qx",
            r#"{"annual_q_x":"NaN"}"#,
            "non-finite mortality rate",
        ),
        mk(
            WholeLife,
            "wl_age_oob",
            r#"{"issue_age":130}"#,
            "issue_age out of table bounds",
        ),
        mk(
            UniversalLife,
            "ul_excess_loan",
            r#"{"requested_loan":12000.0}"#,
            "exceeds max loan limit",
        ),
        mk(
            ReinsuranceTreaty,
            "coins_pct_oob",
            r#"{"ceded_percentage":1.25}"#,
            "ceded_percentage in [0,1]",
        ),
        mk(
            ReinsuranceTreaty,
            "yrt_neg_ret",
            r#"{"retention":-500.0}"#,
            "retention >= 0",
        ),
        mk(
            ZeroCouponBond,
            "zcb_neg_par",
            r#"{"par_value":-1000.0}"#,
            "par_value > 0",
        ),
    ]
}

/// Monthly contract-level telemetry observed from a single policy run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PropertyMonthObservation {
    pub month: u32,
    pub opening_exposure: f64,
    pub new_entries: f64,
    pub reinstatements: f64,
    pub deaths: f64,
    pub lapses: f64,
    pub maturities: f64,
    pub other_exits: f64,
    pub ending_exposure: f64,
    pub prior_terminated: bool,
    pub zero_mortality_assumed: bool,
    pub death_claims: f64,
    pub loan_applicable: bool,
    pub loan_balance: f64,
    pub max_loan_limit: f64,
    pub loan_interest: f64,
    pub loan_repayment: f64,
    pub active_cash_flows_abs: f64,
    pub post_maturity_settlement: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TreatyMonthObservation {
    pub month: u32,
    pub active: bool,
    pub gross_amount: f64,
    pub ceded_amount: f64,
    pub net_amount: f64,
    pub expected_ceded_cap: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZeroCouponMonthObservation {
    pub month: u32,
    pub remaining_months: u32,
    pub market_value: f64,
    pub redemption_cash_flow: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PropertyCaseObservation {
    pub family: PropertyFamily,
    pub maturity_month: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contract_months: Vec<PropertyMonthObservation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub treaty_months: Vec<TreatyMonthObservation>,
    #[serde(default)]
    pub par_value: f64,
    #[serde(default)]
    pub discount_yield: f64,
    #[serde(default)]
    pub coupon_rate: f64,
    #[serde(default)]
    pub default_charge: f64,
    #[serde(default)]
    pub pik_fraction: f64,
    #[serde(default)]
    pub callable: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bond_months: Vec<ZeroCouponMonthObservation>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PropertyRuleViolation {
    pub rule_id: PropertyRuleId,
    pub month: u32,
    pub expected: String,
    pub observed: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PropertyCaseEvaluation {
    pub violations: Vec<PropertyRuleViolation>,
    pub evaluated_rules: BTreeSet<PropertyRuleId>,
    pub discarded_rules: BTreeMap<PropertyRuleId, String>,
}

impl PropertyCaseEvaluation {
    fn fail(
        &mut self,
        rule_id: PropertyRuleId,
        month: u32,
        expected: impl Into<String>,
        observed: impl Into<String>,
    ) {
        self.violations.push(PropertyRuleViolation {
            rule_id,
            month,
            expected: expected.into(),
            observed: observed.into(),
        });
    }
}

fn metric_abs_tol(policy: &NumericalPolicy, metric_id: &str) -> Result<f64, String> {
    let metric = policy.metric(metric_id)?;
    let rule = metric
        .deterministic
        .as_ref()
        .ok_or_else(|| format!("metric '{metric_id}' lacks deterministic rule"))?;
    Ok(rule.abs_tol)
}

fn check_finite(vals: &[f64], label: &str) -> Result<(), String> {
    if vals.iter().all(|v| v.is_finite()) {
        Ok(())
    } else {
        Err(format!("non-finite observation in {label}"))
    }
}

/// Evaluate all applicable `PROP-R1..R8` rules on `obs` under `NumericalPolicy`.
pub fn evaluate_property_case(
    obs: &PropertyCaseObservation,
    policy: &NumericalPolicy,
) -> Result<PropertyCaseEvaluation, String> {
    let exp_tol = metric_abs_tol(policy, PROPERTY_EXPOSURE_METRIC_ID)?;
    let val_tol = metric_abs_tol(policy, PROPERTY_VALUE_METRIC_ID)?;
    let cf_tol = metric_abs_tol(policy, PROPERTY_CASH_FLOW_METRIC_ID)?;
    let mut ev = PropertyCaseEvaluation::default();
    match obs.family {
        PropertyFamily::TermLife | PropertyFamily::WholeLife | PropertyFamily::UniversalLife => {
            eval_contract_months(obs, exp_tol, val_tol, cf_tol, &mut ev)?;
        }
        PropertyFamily::ReinsuranceTreaty => eval_treaty_months(obs, cf_tol, &mut ev)?,
        PropertyFamily::ZeroCouponBond => eval_bond_months(obs, val_tol, &mut ev)?,
    }
    Ok(ev)
}

fn eval_contract_months(
    obs: &PropertyCaseObservation,
    exp_tol: f64,
    val_tol: f64,
    cf_tol: f64,
    ev: &mut PropertyCaseEvaluation,
) -> Result<(), String> {
    use PropertyRuleId as R;
    if obs.contract_months.is_empty() {
        return Err("contract observation has zero months".into());
    }
    for m in &obs.contract_months {
        let lbl = format!("month {}", m.month);
        check_finite(
            &[
                m.opening_exposure,
                m.new_entries,
                m.reinstatements,
                m.deaths,
                m.lapses,
                m.maturities,
                m.other_exits,
                m.ending_exposure,
            ],
            &lbl,
        )?;
        check_finite(
            &[
                m.death_claims,
                m.loan_balance,
                m.max_loan_limit,
                m.loan_interest,
                m.loan_repayment,
                m.active_cash_flows_abs,
                m.post_maturity_settlement,
            ],
            &lbl,
        )?;
        if m.new_entries > exp_tol || m.reinstatements > exp_tol {
            ev.discarded_rules.insert(
                R::PropR1SurvivalBounds,
                "excluded: entries/reinstatements > 0".into(),
            );
        } else {
            ev.evaluated_rules.insert(R::PropR1SurvivalBounds);
            if m.opening_exposure < -exp_tol
                || m.opening_exposure > 1.0 + exp_tol
                || m.ending_exposure < -exp_tol
                || m.ending_exposure > m.opening_exposure + exp_tol
            {
                ev.fail(
                    R::PropR1SurvivalBounds,
                    m.month,
                    "0<=end<=open<=1",
                    format!("{}/{}", m.opening_exposure, m.ending_exposure),
                );
            }
        }
        ev.evaluated_rules.insert(R::PropR2DeathsWithinExposure);
        if m.deaths < -exp_tol || m.deaths > m.opening_exposure + exp_tol {
            ev.fail(
                R::PropR2DeathsWithinExposure,
                m.month,
                format!("deaths<={}", m.opening_exposure),
                format!("{}", m.deaths),
            );
        }
        ev.evaluated_rules.insert(R::PropR3ExclusiveExits);
        let exits = m.deaths + m.lapses + m.maturities + m.other_exits;
        if m.deaths < -exp_tol
            || m.lapses < -exp_tol
            || m.maturities < -exp_tol
            || m.other_exits < -exp_tol
            || exits > m.opening_exposure + exp_tol
            || (m.prior_terminated && exits > exp_tol)
        {
            ev.fail(
                R::PropR3ExclusiveExits,
                m.month,
                format!("exits<={}", m.opening_exposure),
                format!("exits={exits}"),
            );
        }
        if m.loan_applicable {
            ev.evaluated_rules.insert(R::PropR4LoanConstraints);
            if m.loan_balance < -val_tol
                || m.loan_balance > m.max_loan_limit + val_tol
                || m.loan_interest < -cf_tol
                || m.loan_repayment < -cf_tol
            {
                ev.fail(
                    R::PropR4LoanConstraints,
                    m.month,
                    format!("loan<={}", m.max_loan_limit),
                    format!("loan={}", m.loan_balance),
                );
            }
        } else if obs.family != PropertyFamily::TermLife {
            ev.discarded_rules
                .entry(R::PropR4LoanConstraints)
                .or_insert_with(|| "excluded: loan_applicable == false".into());
        }
        if let Some(mat_m) = obs.maturity_month.filter(|mat| m.month > *mat) {
            ev.evaluated_rules.insert(R::PropR5MaturityCessation);
            if m.active_cash_flows_abs > cf_tol || m.post_maturity_settlement < -cf_tol {
                ev.fail(
                    R::PropR5MaturityCessation,
                    m.month,
                    format!("cf<=tol after m{mat_m}"),
                    format!("cf={}", m.active_cash_flows_abs),
                );
            }
        }
        if m.zero_mortality_assumed {
            ev.evaluated_rules.insert(R::PropR6ZeroMortalityClaims);
            if m.deaths.abs() > exp_tol || m.death_claims.abs() > cf_tol {
                ev.fail(
                    R::PropR6ZeroMortalityClaims,
                    m.month,
                    "deaths/claims==0",
                    format!("{}/{}", m.deaths, m.death_claims),
                );
            }
        } else {
            ev.discarded_rules
                .entry(R::PropR6ZeroMortalityClaims)
                .or_insert_with(|| "excluded: q_x > 0".into());
        }
    }
    Ok(())
}

fn eval_treaty_months(
    obs: &PropertyCaseObservation,
    cf_tol: f64,
    ev: &mut PropertyCaseEvaluation,
) -> Result<(), String> {
    if obs.treaty_months.is_empty() {
        return Err("treaty observation has zero months".into());
    }
    ev.evaluated_rules
        .insert(PropertyRuleId::PropR7TreatyLimits);
    for m in &obs.treaty_months {
        check_finite(
            &[
                m.gross_amount,
                m.ceded_amount,
                m.net_amount,
                m.expected_ceded_cap,
            ],
            &format!("treaty m{}", m.month),
        )?;
        let limit = if m.active { m.expected_ceded_cap } else { 0.0 };
        if m.ceded_amount < -cf_tol
            || m.ceded_amount > m.gross_amount + cf_tol
            || m.ceded_amount > limit + cf_tol
            || ((m.gross_amount - m.ceded_amount) - m.net_amount).abs() > cf_tol
        {
            ev.fail(
                PropertyRuleId::PropR7TreatyLimits,
                m.month,
                format!("0<=ceded<=min({},{limit})", m.gross_amount),
                format!("ceded={}", m.ceded_amount),
            );
        }
    }
    Ok(())
}

fn eval_bond_months(
    obs: &PropertyCaseObservation,
    val_tol: f64,
    ev: &mut PropertyCaseEvaluation,
) -> Result<(), String> {
    use PropertyRuleId::PropR8ZeroCouponConvergence as R8;
    check_finite(
        &[
            obs.par_value,
            obs.discount_yield,
            obs.coupon_rate,
            obs.default_charge,
            obs.pik_fraction,
        ],
        "zero_coupon_bond",
    )?;
    if obs.coupon_rate != 0.0
        || obs.default_charge != 0.0
        || obs.pik_fraction != 0.0
        || obs.callable
        || obs.discount_yield < 0.0
        || obs.par_value <= 0.0
    {
        ev.discarded_rules.insert(
            R8,
            "excluded: violates zero-coupon/no-default/yield>=0 preconditions".into(),
        );
        return Ok(());
    }
    if obs.bond_months.is_empty() {
        return Err("zero_coupon_bond observation has zero months".into());
    }
    ev.evaluated_rules.insert(R8);
    let mut prev_mv: Option<f64> = None;
    for m in &obs.bond_months {
        check_finite(
            &[m.market_value, m.redemption_cash_flow],
            &format!("bond m{}", m.month),
        )?;
        if m.remaining_months > 0 {
            if m.market_value <= 0.0 || m.market_value > obs.par_value + val_tol {
                ev.fail(
                    R8,
                    m.month,
                    format!("0<mv<={}", obs.par_value),
                    format!("mv={}", m.market_value),
                );
            }
            if let Some(prev) = prev_mv.filter(|p| m.market_value + val_tol < *p) {
                ev.fail(
                    R8,
                    m.month,
                    format!("mv>={prev}"),
                    format!("mv={}", m.market_value),
                );
            }
            prev_mv = Some(m.market_value);
        } else if (m.redemption_cash_flow - obs.par_value).abs() > val_tol {
            ev.fail(
                R8,
                m.month,
                format!("redemption=={}", obs.par_value),
                format!("{}", m.redemption_cash_flow),
            );
        }
    }
    Ok(())
}

/// Deterministic shrinker (`REQ-301`) reducing numeric fields while preserving `target_rule` failure.
pub fn shrink_failing_input<F>(
    initial: &PropertyGeneratedInput,
    target_rule: PropertyRuleId,
    mut check_violates: F,
) -> (PropertyGeneratedInput, usize)
where
    F: FnMut(&PropertyGeneratedInput, PropertyRuleId) -> bool,
{
    let mut best = initial.clone();
    if !check_violates(&best, target_rule) {
        return (best, 0);
    }
    let mut steps = 0usize;
    for _ in 0..8 {
        let Some(next) = shrink_candidates(&best)
            .into_iter()
            .find(|c| check_violates(c, target_rule))
        else {
            break;
        };
        best = next;
        steps += 1;
        if steps >= 32 {
            break;
        }
    }
    (best, steps)
}

fn shrink_f64(v: f64, floor: f64) -> Option<f64> {
    if v <= floor + 1e-6 {
        None
    } else {
        let next = ((v + floor) * 0.5).max(floor);
        Some(if (next - v).abs() <= 1e-6 {
            floor
        } else {
            (next * 100.0).round() / 100.0
        })
    }
}

fn shrink_candidates(input: &PropertyGeneratedInput) -> Vec<PropertyGeneratedInput> {
    use PropertyGeneratedInput as G;
    let mut cands = Vec::new();
    let mut push_life = |f: fn(&mut LifeContractPropertyInput)| {
        if let G::LifeContract(c) = input {
            let mut x = c.clone();
            f(&mut x);
            cands.push(G::LifeContract(x));
        }
    };
    match input {
        G::LifeContract(c) => {
            if c.projection_months > 2 {
                push_life(|x| x.projection_months = (x.projection_months / 2).max(2));
            }
            if shrink_f64(c.requested_loan, 1.0).is_some() {
                push_life(|x| {
                    if let Some(l) = shrink_f64(x.requested_loan, 1.0) {
                        x.requested_loan = l;
                    }
                });
            }
            if shrink_f64(c.initial_av, 0.0).is_some() {
                push_life(|x| {
                    if let Some(a) = shrink_f64(x.initial_av, 0.0) {
                        x.initial_av = a;
                    }
                });
            }
            if shrink_f64(c.face_amount, 1_000.0).is_some() {
                push_life(|x| {
                    if let Some(f) = shrink_f64(x.face_amount, 1_000.0) {
                        x.face_amount = f;
                    }
                });
            }
        }
        G::ReinsuranceTreaty(r) => {
            if let Some(p) = shrink_f64(r.premium, 10.0) {
                let mut x = r.clone();
                x.premium = p;
                cands.push(G::ReinsuranceTreaty(x));
            }
        }
        G::ZeroCouponBond(b) => {
            if b.remaining_months > 1 {
                let mut x = b.clone();
                x.remaining_months = (b.remaining_months / 2).max(1);
                cands.push(G::ZeroCouponBond(x));
            }
            if let Some(p) = shrink_f64(b.par_value, 100.0) {
                let mut x = b.clone();
                x.par_value = p;
                cands.push(G::ZeroCouponBond(x));
            }
        }
    }
    cands
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PropertyFailureRecord {
    pub family: PropertyFamily,
    pub rule_id: PropertyRuleId,
    pub seed: u64,
    pub generator_version: String,
    pub case_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regression_id: Option<String>,
    pub initial_input_json: String,
    pub shrunk_input_json: String,
    pub shrink_steps: usize,
    pub expected: String,
    pub observed: String,
    pub reproducer_command: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PropertyRegressionCase {
    pub case_id: String,
    pub seed: u64,
    pub generator_version: String,
    pub family: PropertyFamily,
    pub violated_rule: PropertyRuleId,
    pub expect_failure: bool,
    pub notes: String,
    pub input: PropertyGeneratedInput,
}

pub fn promote_failure_to_regression_case(
    case_id: impl Into<String>,
    seed: u64,
    shrunk_input: &PropertyGeneratedInput,
    violated_rule: PropertyRuleId,
    expect_failure: bool,
    notes: impl Into<String>,
) -> PropertyRegressionCase {
    PropertyRegressionCase {
        case_id: case_id.into(),
        seed,
        generator_version: PROPERTY_GENERATOR_VERSION.to_string(),
        family: shrunk_input.family(),
        violated_rule,
        expect_failure,
        notes: notes.into(),
        input: shrunk_input.clone(),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FamilyExecutionStats {
    pub family: PropertyFamily,
    pub attempted_cases: usize,
    pub executed_cases: usize,
    pub discarded_cases: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub discard_reasons: BTreeMap<String, usize>,
    pub invalid_inputs_tested: usize,
    pub invalid_inputs_rejected: usize,
    pub regressions_executed: usize,
    pub regressions_passed: usize,
    pub rules_evaluated: usize,
    pub vacuous: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PropertyVerificationReport {
    pub seed: u64,
    pub generator_version: String,
    pub numerical_policy_hash: String,
    pub cases_per_family: usize,
    pub rule_specs: Vec<PropertyRuleSpec>,
    pub family_stats: Vec<FamilyExecutionStats>,
    pub total_cases_attempted: usize,
    pub total_cases_executed: usize,
    pub total_cases_discarded: usize,
    pub total_regressions_executed: usize,
    pub total_failures: usize,
    pub any_vacuous: bool,
    pub prop03_not_evaluated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<PropertyFailureRecord>,
    pub prop01_passed: bool,
    pub prop02_passed: bool,
    pub prop03_passed: bool,
}

impl PropertyVerificationReport {
    pub const fn all_passed(&self) -> bool {
        self.prop01_passed
            && self.prop02_passed
            && self.prop03_passed
            && !self.any_vacuous
            && !self.prop03_not_evaluated
    }
}

pub fn build_property_verification_report(
    seed: u64,
    numerical_policy_hash: String,
    cases_per_family: usize,
    mut family_stats: Vec<FamilyExecutionStats>,
    failures: Vec<PropertyFailureRecord>,
) -> PropertyVerificationReport {
    let (mut att, mut exec, mut disc, mut regs, mut any_vacuous, mut inv_ok) =
        (0, 0, 0, 0, false, true);
    let mut covered = BTreeSet::new();
    for st in &mut family_stats {
        st.vacuous = st.executed_cases == 0;
        any_vacuous |= st.vacuous;
        inv_ok &= st.invalid_inputs_tested > 0
            && st.invalid_inputs_rejected >= st.invalid_inputs_tested
            && st.regressions_passed >= st.regressions_executed;
        covered.insert(st.family);
        att += st.attempted_cases;
        exec += st.executed_cases;
        disc += st.discarded_cases;
        regs += st.regressions_executed;
    }
    let all_fams = PropertyFamily::ALL.iter().all(|f| covered.contains(f));
    any_vacuous |= !all_fams;
    let total_failures = failures.len();
    let prop01_passed = all_fams && inv_ok && exec > 0;
    let prop02_passed = total_failures == 0 && !any_vacuous && exec > 0;
    let prop03_not_evaluated = any_vacuous || exec == 0;
    PropertyVerificationReport {
        seed,
        generator_version: PROPERTY_GENERATOR_VERSION.to_string(),
        numerical_policy_hash,
        cases_per_family,
        rule_specs: property_rule_catalog(),
        family_stats,
        total_cases_attempted: att,
        total_cases_executed: exec,
        total_cases_discarded: disc,
        total_regressions_executed: regs,
        total_failures,
        any_vacuous,
        prop03_not_evaluated,
        failures: failures
            .into_iter()
            .take(MAX_STORED_PROPERTY_FAILURES)
            .collect(),
        prop01_passed,
        prop02_passed,
        prop03_passed: !prop03_not_evaluated && prop02_passed && inv_ok,
    }
}

pub fn property_control_definitions() -> Vec<ControlDefinition> {
    [
        ("PROP-01", "Generate reproducible contracts & economic paths by family covering boundary regimes and separate invalid-input rejection", "seeded_property_generators_and_invalid_input_matrix"),
        ("PROP-02", "Verify contract & zero-coupon asset invariants PROP-R1..R8 with declared preconditions and exclusions", "contract_and_asset_invariant_oracles"),
        ("PROP-03", "Retain seed/generator provenance, shrunk minimal counterexamples, promoted regressions, and block vacuous coverage", "non_vacuous_execution_and_shrunk_regression_provenance"),
    ].into_iter().map(|(id, purpose, rule)| ControlDefinition {
        control_id: id.into(), owner_role: "model_validation".into(), business_purpose: purpose.into(),
        applicable_products: ProductApplicability::All, applicable_bases: BasisApplicability::All,
        scope: ControlScope::Run, frequency: ControlFrequency::EndOfRun, severity: ControlSeverity::Required,
        comparison_rule: rule.into(), required_evidence: vec![PROPERTY_INVARIANTS_EVIDENCE_KEY.into()],
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{CURRENT_CONTROL_CATALOG_VERSION, ControlCatalog};
    use proptest::prelude::*;

    fn bm(month: u32, opening: f64, deaths: f64, ending: f64) -> PropertyMonthObservation {
        PropertyMonthObservation {
            month,
            opening_exposure: opening,
            deaths,
            ending_exposure: ending,
            death_claims: deaths * 50_000.0,
            active_cash_flows_abs: 100.0,
            ..Default::default()
        }
    }

    fn zcb_m(month: u32, rem: u32, mv: f64, red: f64) -> ZeroCouponMonthObservation {
        ZeroCouponMonthObservation {
            month,
            remaining_months: rem,
            market_value: mv,
            redemption_cash_flow: red,
        }
    }

    fn has_v(ev: &PropertyCaseEvaluation, r: PropertyRuleId) -> bool {
        ev.violations.iter().any(|v| v.rule_id == r)
    }

    #[test]
    fn generators_seeded_boundaries_and_invalid_matrix() {
        for f in PropertyFamily::ALL {
            assert_eq!(
                generate_family_inputs(f, 42, 8),
                generate_family_inputs(f, 42, 8)
            );
        }
        let tl = generate_family_inputs(PropertyFamily::TermLife, 7, 5);
        let tags: Vec<_> = tl.iter().map(PropertyGeneratedInput::boundary).collect();
        for b in [
            PropertyBoundaryTag::BoundaryAge,
            PropertyBoundaryTag::LeapDate,
            PropertyBoundaryTag::ZeroMortality,
            PropertyBoundaryTag::FractionalExposure,
        ] {
            assert!(tags.contains(&b));
        }
        assert!(generate_invalid_inputs().len() >= 7);
    }

    #[test]
    fn prop_r1_through_r8_pass_fail_and_exclusions() {
        use PropertyRuleId::*;
        let p = NumericalPolicy::default_policy();
        let m2 = PropertyMonthObservation {
            active_cash_flows_abs: 0.0,
            post_maturity_settlement: 12_500.0,
            ..bm(2, 0.0, 0.0, 0.0)
        };
        let mut ul = PropertyCaseObservation {
            family: PropertyFamily::UniversalLife,
            maturity_month: Some(1),
            contract_months: vec![bm(1, 1.0, 0.0, 1.0), m2],
            ..Default::default()
        };
        let ok = evaluate_property_case(&ul, &p).unwrap();
        assert!(ok.violations.is_empty() && ok.evaluated_rules.contains(&PropR5MaturityCessation));
        ul.contract_months[1].active_cash_flows_abs = 250.0;
        assert!(has_v(
            &evaluate_property_case(&ul, &p).unwrap(),
            PropR5MaturityCessation
        ));

        let bad = PropertyMonthObservation {
            prior_terminated: true,
            zero_mortality_assumed: true,
            death_claims: 100.0,
            loan_applicable: true,
            loan_balance: 5_000.0,
            max_loan_limit: 2_000.0,
            ..bm(1, 0.5, 0.6, 0.75)
        };
        let ev_l = evaluate_property_case(
            &PropertyCaseObservation {
                family: PropertyFamily::WholeLife,
                contract_months: vec![bad],
                ..Default::default()
            },
            &p,
        )
        .unwrap();
        for r in [
            PropR1SurvivalBounds,
            PropR2DeathsWithinExposure,
            PropR3ExclusiveExits,
            PropR4LoanConstraints,
            PropR6ZeroMortalityClaims,
        ] {
            assert!(has_v(&ev_l, r), "missing {r:?}");
        }

        let tr = TreatyMonthObservation {
            month: 1,
            active: true,
            gross_amount: 1_000.0,
            ceded_amount: 1_200.0,
            net_amount: -200.0,
            expected_ceded_cap: 500.0,
        };
        let ev_t = evaluate_property_case(
            &PropertyCaseObservation {
                family: PropertyFamily::ReinsuranceTreaty,
                treaty_months: vec![tr],
                ..Default::default()
            },
            &p,
        )
        .unwrap();
        assert!(has_v(&ev_t, PropR7TreatyLimits));

        let bms = vec![
            zcb_m(1, 2, 980.0, 0.0),
            zcb_m(2, 1, 950.0, 0.0),
            zcb_m(3, 0, 0.0, 990.0),
        ];
        let mut zcb = PropertyCaseObservation {
            family: PropertyFamily::ZeroCouponBond,
            par_value: 1_000.0,
            discount_yield: 0.05,
            bond_months: bms,
            ..Default::default()
        };
        assert_eq!(
            evaluate_property_case(&zcb, &p).unwrap().violations.len(),
            2
        );
        zcb.coupon_rate = 0.04;
        assert!(
            evaluate_property_case(&zcb, &p)
                .unwrap()
                .discarded_rules
                .contains_key(&PropR8ZeroCouponConvergence)
        );
    }

    #[test]
    fn shrinker_promotes_toml_regression_and_vacuous_blocks() {
        assert_eq!(CURRENT_CONTROL_CATALOG_VERSION, "2026.12.19");
        assert_eq!(ControlCatalog::current().controls.len(), 61);
        assert_eq!(property_control_definitions().len(), 3);
        let init = generate_family_inputs(PropertyFamily::UniversalLife, 1, 3).swap_remove(2);
        let (shrunk, steps) = shrink_failing_input(
            &init,
            PropertyRuleId::PropR4LoanConstraints,
            |c, _| matches!(c, PropertyGeneratedInput::LifeContract(u) if u.requested_loan > 500.0),
        );
        assert!(steps > 0);
        let reg = promote_failure_to_regression_case(
            "reg-ul-loan",
            1,
            &shrunk,
            PropertyRuleId::PropR4LoanConstraints,
            false,
            "excess loan",
        );
        let s = toml::to_string_pretty(&reg).unwrap();
        assert_eq!(toml::from_str::<PropertyRegressionCase>(&s).unwrap(), reg);
        let stats: Vec<_> = PropertyFamily::ALL
            .iter()
            .enumerate()
            .map(|(i, f)| FamilyExecutionStats {
                family: *f,
                attempted_cases: 5,
                executed_cases: usize::from(i > 0) * 5,
                discarded_cases: usize::from(i == 0) * 5,
                invalid_inputs_tested: 1,
                invalid_inputs_rejected: 1,
                rules_evaluated: 3,
                ..Default::default()
            })
            .collect();
        let rep = build_property_verification_report(1, "h".into(), 5, stats, vec![]);
        assert!(
            rep.any_vacuous && rep.prop03_not_evaluated && !rep.prop03_passed && !rep.all_passed()
        );
    }

    proptest! {
        #[test]
        fn proptest_zero_coupon_pull_to_par(par in 1_000.0_f64..500_000.0, months in 2_u32..36, y in 0.0_f64..0.10) {
            let p = NumericalPolicy::default_policy();
            let mr = (1.0 + y).powf(1.0 / 12.0) - 1.0;
            let bond_months = (0..=months).map(|s| zcb_m(s + 1, months - s, par / (1.0 + mr).powf((months - s) as f64), if months == s { par } else { 0.0 })).collect();
            let ev = evaluate_property_case(&PropertyCaseObservation { family: PropertyFamily::ZeroCouponBond, par_value: par, discount_yield: y, bond_months, ..Default::default() }, &p).unwrap();
            prop_assert!(ev.violations.is_empty(), "{:?}", ev.violations);
        }

        #[test]
        fn proptest_survival_exits_loan_and_treaty_bounds(opening in 0.05_f64..1.0, d in 0.0_f64..0.5, l in 0.0_f64..0.4, max_loan in 1_000.0_f64..50_000.0, lf in 0.0_f64..1.0, gross in 10.0_f64..100_000.0, pct in 0.0_f64..1.0) {
            let p = NumericalPolicy::default_policy();
            let (deaths, lapses) = (opening * d, opening * l);
            let m = PropertyMonthObservation { lapses, loan_applicable: true, max_loan_limit: max_loan, loan_balance: max_loan * lf, ..bm(1, opening, deaths, (opening - deaths - lapses).max(0.0)) };
            let ev_l = evaluate_property_case(&PropertyCaseObservation { family: PropertyFamily::UniversalLife, contract_months: vec![m], ..Default::default() }, &p).unwrap();
            prop_assert!(ev_l.violations.is_empty(), "{:?}", ev_l.violations);
            let ceded = gross * pct;
            let ev_t = evaluate_property_case(&PropertyCaseObservation { family: PropertyFamily::ReinsuranceTreaty, treaty_months: vec![TreatyMonthObservation { month: 1, active: true, gross_amount: gross, ceded_amount: ceded, net_amount: gross - ceded, expected_ceded_cap: ceded }], ..Default::default() }, &p).unwrap();
            prop_assert!(ev_t.violations.is_empty(), "{:?}", ev_t.violations);
        }
    }
}
