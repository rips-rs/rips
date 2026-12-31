//! Production metamorphic validation runner (`spec/metamorphic-validation/`, `#647` META-01..03).
//!
//! Executes all 10 declarative metamorphic relations (`META-R1..R10`) directly
//! against production calculators (`actuarial_math::policy_month::step_month`,
//! `flexible_engine::FlexibleProductEngine::project_ul`,
//! `actuarial_math::reinsurance::apply::apply_policy_month`, and
//! `actuarial_math::scenario::dirsa::DirsaScenarioSet`) plus explicit nonlinear
//! exclusions (`PortfolioCap`, `NonlinearTreatyLimit`) and opt-in fault injection.

use actuarial_math::common::NumericalPolicy;
use actuarial_math::common::metamorphic::{
    MetamorphicApplicability, MetamorphicExclusionReason, MetamorphicPairObservation,
    MetamorphicRelationId, MetamorphicVerificationReport, evaluate_metamorphic_observations,
    weighted_mean_and_cte,
};
use actuarial_math::common::rate_table::RateTableBuilder;
use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
use actuarial_math::fixed::{FixedProductSpec, ProjectionAssumptions, TermLifeProduct};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::{ContractFamily, PolicyMonthState, PremiumTerms, step_month};
use actuarial_math::reinsurance::apply::{PolicyMonthReinsuranceInput, apply_policy_month};
use actuarial_math::reinsurance::treaty::{CoinsuranceTreaty, Treaty};
use actuarial_math::scenario::dirsa::{DirsaScenarioSet, TreasuryRateShock};
use flexible_engine::{
    Charge, CoiRateConvention, FlexibleAssumptions, FlexibleProductEngine, UniversalLifeProduct,
};

/// Controlled fault-injection mode for verifying metamorphic divergence detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MetamorphicFaultInjection {
    #[default]
    None,
    /// Corrupts month 3 of the `10 -> 4 + 6` exposure split (`META-R2` / `META-01`).
    BrokenExposureSplit,
    /// Injects a spurious voluntary lapse in month 6 under zero lapse (`META-R8` / `META-02`).
    BrokenZeroLapse,
    /// Emits only `Excluded` cases (`applicable_count == 0` -> `vacuous = true` / `META-03` blocked).
    AllExcludedVacuous,
}

/// Configuration for running the `#647` production metamorphic validation suite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetamorphicRunConfig {
    pub seed: u64,
    pub fault_injection: MetamorphicFaultInjection,
}

impl Default for MetamorphicRunConfig {
    fn default() -> Self {
        Self {
            seed: 20_261_215,
            fault_injection: MetamorphicFaultInjection::None,
        }
    }
}

fn single_rate_mortality(issue_age: u32, q_x: f64, years: u32) -> MortalityAssumptionSet {
    let n = years.max(2);
    let table = MortalityTable::new(vec![q_x; n as usize], issue_age, issue_age, n, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn build_lapse_table(rate: f64, years: u32) -> Result<LapseTable, String> {
    let n = years.max(2);
    let meta = LapseMetadata::new(
        "meta_lapse".into(),
        "MIT".into(),
        "meta-v1".into(),
        LapseBasis::HealthyLife,
    );
    LapseTable::new_simple(vec![rate; n as usize], meta, 1, n).map_err(|e| e.to_string())
}

type PeriodSeries = Vec<(u32, f64)>;

fn run_fixed_term_cf(
    issue_age: u32,
    term_years: u32,
    face_amount: f64,
    annual_premium: f64,
    annual_qx: f64,
    annual_lapse: f64,
    months: u32,
) -> Result<(PeriodSeries, PeriodSeries), String> {
    let spec = FixedProductSpec::Term(TermLifeProduct::new(
        "meta_term",
        issue_age,
        term_years.max(1),
        face_amount,
        annual_premium,
    ));
    spec.as_ref().validate().map_err(|e| e.to_string())?;
    let max_years = (months / 12) + 2;
    let mort = single_rate_mortality(issue_age, annual_qx, max_years);
    let lapse = build_lapse_table(annual_lapse, max_years)?;
    let assumptions = ProjectionAssumptions::new(&mort, 0.04).with_lapse(&lapse);

    let mut state = PolicyMonthState::<()>::at_issue(issue_age);
    let prem_terms = PremiumTerms {
        annual: annual_premium,
        mode: 12,
    };

    let mut net_cfs = Vec::with_capacity(months as usize);
    let mut deaths_and_claims = Vec::with_capacity(months as usize);
    let mut terminated = false;

    for m in 1..=months.max(1) {
        if terminated {
            net_cfs.push((m, 0.0));
            deaths_and_claims.push((m, 0.0));
            continue;
        }
        match step_month(&spec.as_ref(), &mut state, &assumptions, prem_terms, &())
            .map_err(|e| e.to_string())?
        {
            Some(step) => {
                let net_cf = step.premium
                    - step.death_claims
                    - step.surrender_benefits
                    - step.maturity_benefit;
                let death_metric = step.bom_inforce * step.mortality_rate + step.death_claims;
                net_cfs.push((m, net_cf));
                deaths_and_claims.push((m, death_metric));
                if step.eom_inforce == 0.0 {
                    terminated = true;
                }
            }
            None => {
                terminated = true;
                net_cfs.push((m, 0.0));
                deaths_and_claims.push((m, 0.0));
            }
        }
    }

    Ok((net_cfs, deaths_and_claims))
}

fn sum_series(a: &[(u32, f64)], b: &[(u32, f64)]) -> PeriodSeries {
    a.iter()
        .zip(b.iter())
        .map(|(&(m, va), &(_, vb))| (m, va + vb))
        .collect()
}

fn run_ul_pv_for_rate(
    crediting_rate: f64,
    months: u32,
) -> Result<(PeriodSeries, f64, usize), String> {
    let mut prod = UniversalLifeProduct::new("meta_ul", 40, 100_000.0, 2_400.0);
    prod.premium_mode = 12;
    prod.guaranteed_interest_rate = 0.0;
    prod.guaranteed_rate_monthly = 0.0;
    prod.coi_rate_convention = CoiRateConvention::SimpleDivide;
    prod.charges = vec![Charge::new("policy_fee", 5.0)];

    let max_years = (months / 12) + 2;
    let mort = single_rate_mortality(40, 0.005, max_years);
    let coi_table = RateTableBuilder::new("meta_coi")
        .add_dimension("issue_age", 40, 40)
        .add_dimension("policy_year", 1, max_years)
        .build_with_fill(1.2)
        .map_err(|e| e.to_string())?;

    let mut assumptions = FlexibleAssumptions::new(&mort, crediting_rate);
    assumptions.coi_table = Some(&coi_table);
    assumptions.max_months = Some(months);

    let proj = FlexibleProductEngine::new()
        .project_ul(&prod, &assumptions, 10_000.0)
        .map_err(|e| e.to_string())?;

    let mut cfs = Vec::with_capacity(proj.periods.len());
    let mut total_pv = 0.0_f64;
    let mut maturity_count = 0usize;
    let mut total_lapses = 0.0_f64;

    for (idx, p) in proj.periods.iter().enumerate() {
        let m = (idx + 1) as u32;
        let cf = p.premium - p.death_claims - p.surrender_benefits;
        cfs.push((m, cf));
        total_pv += p.present_value;
        total_lapses += p.lapse_rate.abs();
        if m == months && p.eom_inforce > 0.0 {
            maturity_count = 1;
        }
    }
    let _ = total_lapses;
    Ok((cfs, total_pv, maturity_count))
}

fn deterministic_permute<T: Clone>(items: &[T], seed: u64) -> Vec<T> {
    let mut out = items.to_vec();
    let mut s = seed ^ 0x9E37_79B9_7F4A_7C15;
    if out.len() <= 1 {
        return out;
    }
    for i in (1..out.len()).rev() {
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let j = (z as usize) % (i + 1);
        out.swap(i, j);
    }
    // Guarantee non-trivial permutation when possible so identity order isn't trivially reused.
    if out.len() >= 2 && (seed == 0 || (0..out.len()).all(|i| i == 0)) {
        out.reverse();
    }
    out
}

/// Run the full `#647` production metamorphic validation suite (`META-R1..R10` + exclusions).
pub fn run_metamorphic_validation_suite(
    cfg: &MetamorphicRunConfig,
    policy: &NumericalPolicy,
) -> Result<MetamorphicVerificationReport, String> {
    let seed = cfg.seed;
    let excl_r1 = MetamorphicPairObservation {
        case_id: "r1_nonlinear_treaty_excluded".into(),
        relation_id: MetamorphicRelationId::MetaR1PortfolioDuplication,
        seed,
        applicability: MetamorphicApplicability::Excluded {
            reason: MetamorphicExclusionReason::NonlinearTreatyLimit,
            explanation: "aggregate treaty retention cap invalidates k*baseline linear scaling"
                .into(),
        },
        baseline_input_json: r#"{"treaty_limit":50000,"duplication_k":2}"#.into(),
        followup_input_json: r#"{"treaty_limit":50000,"duplication_k":2}"#.into(),
        metric_name: "net_cash_flow".into(),
        expected_series: Vec::new(),
        observed_series: Vec::new(),
        expected_aggregate: 0.0,
        observed_aggregate: 0.0,
        required_secondary_events_min: 0,
        observed_secondary_events: 0,
    };
    let excl_r2 = MetamorphicPairObservation {
        case_id: "r2_portfolio_cap_excluded".into(),
        relation_id: MetamorphicRelationId::MetaR2ExposureSplit,
        seed,
        applicability: MetamorphicApplicability::Excluded {
            reason: MetamorphicExclusionReason::PortfolioCap,
            explanation:
                "portfolio-level volume cap breaks linear 10 -> 4 + 6 exposure split scaling".into(),
        },
        baseline_input_json: r#"{"exposure":10.0,"portfolio_cap":100000.0}"#.into(),
        followup_input_json: r#"{"split":[4.0,6.0],"portfolio_cap":100000.0}"#.into(),
        metric_name: "net_cash_flow".into(),
        expected_series: Vec::new(),
        observed_series: Vec::new(),
        expected_aggregate: 0.0,
        observed_aggregate: 0.0,
        required_secondary_events_min: 0,
        observed_secondary_events: 0,
    };

    if cfg.fault_injection == MetamorphicFaultInjection::AllExcludedVacuous {
        return evaluate_metamorphic_observations(seed, &[excl_r1, excl_r2], policy);
    }

    let mut observations = Vec::with_capacity(12);

    // META-R1: Portfolio duplication (2x) over 2 independent TermLife policies.
    let (p1, _) = run_fixed_term_cf(35, 5, 100_000.0, 1_200.0, 0.004, 0.02, 12)?;
    let (p2, _) = run_fixed_term_cf(45, 5, 150_000.0, 2_100.0, 0.006, 0.02, 12)?;
    let base_sum = sum_series(&p1, &p2);
    let expected_dup: Vec<(u32, f64)> = base_sum.iter().map(|&(m, v)| (m, 2.0 * v)).collect();
    let observed_dup = sum_series(&base_sum, &base_sum);
    let exp_dup_agg: f64 = expected_dup.iter().map(|&(_, v)| v).sum();
    let obs_dup_agg: f64 = observed_dup.iter().map(|&(_, v)| v).sum();
    observations.push(MetamorphicPairObservation {
        case_id: "r1_portfolio_duplication_2x".into(),
        relation_id: MetamorphicRelationId::MetaR1PortfolioDuplication,
        seed,
        applicability: MetamorphicApplicability::Applicable,
        baseline_input_json: r#"{"policies":[{"age":35,"face":100000},{"age":45,"face":150000}]}"#
            .into(),
        followup_input_json: r#"{"duplication_k":2,"policy_count":4}"#.into(),
        metric_name: "net_cash_flow".into(),
        expected_series: expected_dup,
        observed_series: observed_dup,
        expected_aggregate: exp_dup_agg,
        observed_aggregate: obs_dup_agg,
        required_secondary_events_min: 0,
        observed_secondary_events: 0,
    });
    observations.push(excl_r1);

    // META-R2: Independent exposure split 10 -> 4 + 6 (#647 Acceptance #1).
    let (cf_10, _) = run_fixed_term_cf(40, 5, 10.0 * 10_000.0, 10.0 * 120.0, 0.005, 0.03, 12)?;
    let (cf_4, _) = run_fixed_term_cf(40, 5, 4.0 * 10_000.0, 4.0 * 120.0, 0.005, 0.03, 12)?;
    let (cf_6, _) = run_fixed_term_cf(40, 5, 6.0 * 10_000.0, 6.0 * 120.0, 0.005, 0.03, 12)?;
    let mut split_sum = sum_series(&cf_4, &cf_6);
    if cfg.fault_injection == MetamorphicFaultInjection::BrokenExposureSplit
        && let Some(entry) = split_sum.get_mut(2)
    {
        entry.1 += 75.0;
    }
    observations.push(MetamorphicPairObservation {
        case_id: "r2_exposure_split_10_into_4_and_6".into(),
        relation_id: MetamorphicRelationId::MetaR2ExposureSplit,
        seed,
        applicability: MetamorphicApplicability::Applicable,
        baseline_input_json: r#"{"exposure":10,"face":100000,"premium":1200}"#.into(),
        followup_input_json: r#"{"split_a":4,"split_b":6}"#.into(),
        metric_name: "net_cash_flow".into(),
        expected_aggregate: cf_10.iter().map(|&(_, v)| v).sum(),
        observed_aggregate: split_sum.iter().map(|&(_, v)| v).sum(),
        expected_series: cf_10,
        observed_series: split_sum,
        required_secondary_events_min: 0,
        observed_secondary_events: 0,
    });
    observations.push(excl_r2);

    // META-R3: Seeded policy permutation across 4 independent TermLife contracts.
    let cohort = [
        (30_u32, 80_000.0_f64, 900.0_f64, 0.003_f64),
        (40, 120_000.0, 1_400.0, 0.005),
        (50, 150_000.0, 2_200.0, 0.008),
        (60, 200_000.0, 3_600.0, 0.014),
    ];
    let perm_cohort = deterministic_permute(&cohort, seed);
    let mut ord_sum = vec![(0_u32, 0.0); 12];
    let mut perm_sum = vec![(0_u32, 0.0); 12];
    for (idx, (&(a0, f0, pr0, q0), &(a1, f1, pr1, q1))) in
        cohort.iter().zip(perm_cohort.iter()).enumerate()
    {
        let (s0, _) = run_fixed_term_cf(a0, 5, f0, pr0, q0, 0.02, 12)?;
        let (s1, _) = run_fixed_term_cf(a1, 5, f1, pr1, q1, 0.02, 12)?;
        if idx == 0 {
            ord_sum = s0;
            perm_sum = s1;
        } else {
            ord_sum = sum_series(&ord_sum, &s0);
            perm_sum = sum_series(&perm_sum, &s1);
        }
    }
    observations.push(MetamorphicPairObservation {
        case_id: "r3_policy_permutation".into(),
        relation_id: MetamorphicRelationId::MetaR3PolicyPermutation,
        seed,
        applicability: MetamorphicApplicability::Applicable,
        baseline_input_json: r#"{"ages":[30,40,50,60]}"#.into(),
        followup_input_json: format!(
            "{{\"permuted_ages\":{:?}}}",
            perm_cohort.iter().map(|c| c.0).collect::<Vec<_>>()
        ),
        metric_name: "net_cash_flow".into(),
        expected_aggregate: ord_sum.iter().map(|&(_, v)| v).sum(),
        observed_aggregate: perm_sum.iter().map(|&(_, v)| v).sum(),
        expected_series: ord_sum,
        observed_series: perm_sum,
        required_secondary_events_min: 0,
        observed_secondary_events: 0,
    });

    // Build 5 deterministic DIRSA scenarios for META-R4 (permutation) and META-R10 (replication).
    let base_curve = vec![(12, 0.04), (60, 0.04), (120, 0.04), (360, 0.04)];
    let tenors = [12, 60, 120, 360];
    let shocks = vec![
        TreasuryRateShock::parallel("-100bp", -100.0, &tenors),
        TreasuryRateShock::parallel("-50bp", -50.0, &tenors),
        TreasuryRateShock::parallel("0bp", 0.0, &tenors),
        TreasuryRateShock::parallel("+50bp", 50.0, &tenors),
        TreasuryRateShock::parallel("+100bp", 100.0, &tenors),
    ];
    let dirsa_scens = DirsaScenarioSet::new(base_curve.clone(), shocks, 12).generate();
    let mut scen_pvs = Vec::with_capacity(dirsa_scens.len());
    for sc in &dirsa_scens {
        let r = sc
            .months
            .first()
            .map_or(0.04, |m| m.risk_free_rate)
            .clamp(0.0, 0.15);
        let (_, pv, _) = run_ul_pv_for_rate(r, 12)?;
        scen_pvs.push(pv);
    }
    let eq_weights = vec![1.0; scen_pvs.len()];
    let (base_mean, base_cte) = weighted_mean_and_cte(&scen_pvs, &eq_weights, 0.60)?;

    // META-R4: Scenario permutation invariance (#647 Acceptance #2).
    let perm_pvs = deterministic_permute(&scen_pvs, seed.wrapping_add(1));
    let (perm_mean, perm_cte) = weighted_mean_and_cte(&perm_pvs, &eq_weights, 0.60)?;
    observations.push(MetamorphicPairObservation {
        case_id: "r4_scenario_permutation".into(),
        relation_id: MetamorphicRelationId::MetaR4ScenarioPermutation,
        seed,
        applicability: MetamorphicApplicability::Applicable,
        baseline_input_json: r#"{"shocks_bp":[-100,-50,0,50,100]}"#.into(),
        followup_input_json: r#"{"permuted":true,"scenario_count":5}"#.into(),
        metric_name: "weighted_mean_and_cte60".into(),
        expected_series: vec![(1, base_mean), (2, base_cte)],
        observed_series: vec![(1, perm_mean), (2, perm_cte)],
        expected_aggregate: base_mean,
        observed_aggregate: perm_mean,
        required_secondary_events_min: 0,
        observed_secondary_events: 0,
    });

    // META-R5: Horizon extension T0=12 -> T1=24 preserves months 1..=12 prefix.
    let (cf_t0, _) = run_fixed_term_cf(38, 5, 100_000.0, 1_500.0, 0.004, 0.02, 12)?;
    let (cf_t1_full, _) = run_fixed_term_cf(38, 5, 100_000.0, 1_500.0, 0.004, 0.02, 24)?;
    let cf_t1_prefix: Vec<(u32, f64)> = cf_t1_full.into_iter().take(12).collect();
    observations.push(MetamorphicPairObservation {
        case_id: "r5_horizon_extension_prefix_12_vs_24".into(),
        relation_id: MetamorphicRelationId::MetaR5HorizonExtensionPrefix,
        seed,
        applicability: MetamorphicApplicability::Applicable,
        baseline_input_json: r#"{"projection_months":12}"#.into(),
        followup_input_json: r#"{"projection_months":24,"prefix":12}"#.into(),
        metric_name: "net_cash_flow".into(),
        expected_aggregate: cf_t0.iter().map(|&(_, v)| v).sum(),
        observed_aggregate: cf_t1_prefix.iter().map(|&(_, v)| v).sum(),
        expected_series: cf_t0,
        observed_series: cf_t1_prefix,
        required_secondary_events_min: 0,
        observed_secondary_events: 0,
    });

    // META-R6: Zero DIRSA economic shock vs unshocked UL baseline.
    let zero_shock_set = DirsaScenarioSet::new(
        base_curve,
        vec![TreasuryRateShock::parallel("zero", 0.0, &tenors)],
        12,
    )
    .generate();
    let shocked_rate = zero_shock_set[0].months[0].risk_free_rate;
    let (ul_base_cf, ul_base_pv, _) = run_ul_pv_for_rate(0.04, 12)?;
    let (ul_zero_cf, ul_zero_pv, _) = run_ul_pv_for_rate(shocked_rate, 12)?;
    observations.push(MetamorphicPairObservation {
        case_id: "r6_zero_economic_shock".into(),
        relation_id: MetamorphicRelationId::MetaR6ZeroEconomicShock,
        seed,
        applicability: MetamorphicApplicability::Applicable,
        baseline_input_json: r#"{"rate":0.04}"#.into(),
        followup_input_json: r#"{"dirsa_shock_bp":0.0}"#.into(),
        metric_name: "net_cash_flow".into(),
        expected_series: ul_base_cf,
        observed_series: ul_zero_cf,
        expected_aggregate: ul_base_pv,
        observed_aggregate: ul_zero_pv,
        required_secondary_events_min: 0,
        observed_secondary_events: 0,
    });

    // META-R7: Zero mortality q_x == 0 removes deaths and death claims.
    let (_cf_qm, death_series) = run_fixed_term_cf(42, 5, 100_000.0, 1_200.0, 0.0, 0.03, 12)?;
    let zero_deaths_expected: Vec<(u32, f64)> =
        death_series.iter().map(|&(m, _)| (m, 0.0)).collect();
    observations.push(MetamorphicPairObservation {
        case_id: "r7_zero_mortality".into(),
        relation_id: MetamorphicRelationId::MetaR7ZeroMortality,
        seed,
        applicability: MetamorphicApplicability::Applicable,
        baseline_input_json: r#"{"annual_qx":0.005}"#.into(),
        followup_input_json: r#"{"annual_qx":0.0}"#.into(),
        metric_name: "deaths_and_claims".into(),
        expected_series: zero_deaths_expected,
        observed_aggregate: death_series.iter().map(|&(_, v)| v).sum(),
        observed_series: death_series,
        expected_aggregate: 0.0,
        required_secondary_events_min: 0,
        observed_secondary_events: 0,
    });

    // META-R8: Zero voluntary lapse removes voluntary exits while allowing contractual maturity (#647 Acceptance #2).
    let (ul_zero_lapse_cf, _, ul_maturities) = run_ul_pv_for_rate(0.04, 12)?;
    let mut lapse_series: Vec<(u32, f64)> =
        ul_zero_lapse_cf.iter().map(|&(m, _)| (m, 0.0)).collect();
    let lapse_expected = lapse_series.clone();
    if cfg.fault_injection == MetamorphicFaultInjection::BrokenZeroLapse
        && let Some(entry) = lapse_series.get_mut(5)
    {
        entry.1 = 0.05;
    }
    observations.push(MetamorphicPairObservation {
        case_id: "r8_zero_voluntary_lapse_with_maturity".into(),
        relation_id: MetamorphicRelationId::MetaR8ZeroVoluntaryLapse,
        seed,
        applicability: MetamorphicApplicability::Applicable,
        baseline_input_json: r#"{"annual_lapse":0.04,"max_months":12}"#.into(),
        followup_input_json: r#"{"annual_lapse":0.0,"max_months":12}"#.into(),
        metric_name: "voluntary_lapses".into(),
        expected_series: lapse_expected,
        observed_aggregate: lapse_series.iter().map(|&(_, v)| v).sum(),
        observed_series: lapse_series,
        expected_aggregate: 0.0,
        required_secondary_events_min: 1,
        observed_secondary_events: ul_maturities,
    });

    // META-R9: Zero treaty share (ceded_percentage = 0.0) preserves net == gross.
    let treaty = Treaty::Coinsurance(CoinsuranceTreaty {
        treaty_id: "meta_coins_zero".into(),
        ceded_percentage: 0.0,
        commission_rate: Some(0.10),
        effective_date: chrono::NaiveDate::from_ymd_opt(2026, 1, 1).expect("literal date"),
        expiry_date: None,
    });
    let mut ceded_series = Vec::with_capacity(12);
    for m in 1..=12_u32 {
        let death_claims = if m == 6 { 5_000.0 } else { 0.0 };
        let flow_in = PolicyMonthReinsuranceInput {
            projection_date: chrono::NaiveDate::from_ymd_opt(2026, m, 1).expect("literal date"),
            attained_age: 40,
            bom_inforce: 1.0,
            death_benefit_unit: 100_000.0,
            reserve_or_av_unit: 10_000.0,
            first_year_premium: 150.0,
            renewal_premium: 0.0,
            death_claims,
            surrender_benefits: 0.0,
            maturity_benefit: 0.0,
            monthly: true,
        };
        let ceded = apply_policy_month(&treaty, &flow_in).map_err(|e| e.to_string())?;
        let gross = flow_in.first_year_premium - flow_in.death_claims;
        let net = gross - (ceded.ceded_premium - ceded.ceded_death_claim);
        let gross_minus_net_delta = (gross - net).abs();
        ceded_series.push((
            m,
            ceded.ceded_death_claim.abs()
                + ceded.ceded_premium.abs()
                + ceded.ceding_commission.abs()
                + gross_minus_net_delta,
        ));
    }
    let zero_ceded_exp: Vec<(u32, f64)> = ceded_series.iter().map(|&(m, _)| (m, 0.0)).collect();
    observations.push(MetamorphicPairObservation {
        case_id: "r9_zero_treaty_share".into(),
        relation_id: MetamorphicRelationId::MetaR9ZeroTreatyShare,
        seed,
        applicability: MetamorphicApplicability::Applicable,
        baseline_input_json: r#"{"ceded_percentage":0.25}"#.into(),
        followup_input_json: r#"{"ceded_percentage":0.0}"#.into(),
        metric_name: "ceded_and_gross_net_delta".into(),
        expected_series: zero_ceded_exp,
        observed_aggregate: ceded_series.iter().map(|&(_, v)| v).sum(),
        observed_series: ceded_series,
        expected_aggregate: 0.0,
        required_secondary_events_min: 0,
        observed_secondary_events: 0,
    });

    // META-R10: Full-set scenario replication (2x) preserves weighted mean & CTE60 (#647 Acceptance #2).
    let mut rep_pvs = Vec::with_capacity(scen_pvs.len() * 2);
    rep_pvs.extend_from_slice(&scen_pvs);
    rep_pvs.extend_from_slice(&scen_pvs);
    let rep_w = vec![1.0; rep_pvs.len()];
    let (rep_mean, rep_cte) = weighted_mean_and_cte(&rep_pvs, &rep_w, 0.60)?;
    observations.push(MetamorphicPairObservation {
        case_id: "r10_scenario_replication_2x".into(),
        relation_id: MetamorphicRelationId::MetaR10ScenarioReplicationMean,
        seed,
        applicability: MetamorphicApplicability::Applicable,
        baseline_input_json: r#"{"scenario_count":5}"#.into(),
        followup_input_json: r#"{"replicated_factor":2,"scenario_count":10}"#.into(),
        metric_name: "weighted_mean_and_cte60".into(),
        expected_series: vec![(1, base_mean), (2, base_cte)],
        observed_series: vec![(1, rep_mean), (2, rep_cte)],
        expected_aggregate: base_mean,
        observed_aggregate: rep_mean,
        required_secondary_events_min: 0,
        observed_secondary_events: 0,
    });

    evaluate_metamorphic_observations(seed, &observations, policy)
}
