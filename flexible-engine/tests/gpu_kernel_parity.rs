//! Per-mechanic differential parity suite between the IR-generated GPU kernel
//! (`actuarial_math::gpu::generated_kernel`) and `flexible_engine::FlexibleProductEngine`
//! (`spec/gpu-kernel-parity`, Wave 3 / A1 & A2).
//!
//! Each test isolates one UL mechanic and verifies that:
//! 1. The IR-generated `f64` kernel matches `FlexibleProductEngine`'s behavior
//!    when that mechanic binds.
//! 2. The IR-generated `f32` shader mirror agrees with the `f64` reference within
//!    the hybrid tolerance.

use actuarial_math::common::rate_table::{RateTable, RateTableBuilder};
use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
use actuarial_math::gpu::aggregate::{project_pair_ncf_f32_shader_mirror, project_pair_ncf_f64};
use actuarial_math::gpu::{
    AuxTableRefs, GpuPolicyInput, KernelId, KernelRegistry, MechanicId, PairProjectionParams,
    UlPolicyInputF64,
};
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::charges::{
    Charge, ChargeBasis, ChargeFrequency, ExpenseCharges, SurrenderChargeSchedule,
};
use flexible_engine::loans::PolicyLoanSpec;
use flexible_engine::nlg::{NlgType, NoLapseGuaranteeSpec, ShadowAccountSpec};
use flexible_engine::product_config::LoanInterestConvention;
use flexible_engine::types::{CoiRateConvention, CycleStep};
use flexible_engine::{
    DeathBenefitOption, FlexibleAssumptions, FlexibleProductEngine, UniversalLifeProduct,
};

fn flat_coi_rate_table(name: &str, annual_rate_per_1000: f64) -> RateTable {
    RateTableBuilder::new(name)
        .add_dimension("Issue_Age", 25, 85)
        .add_dimension("Policy_Year", 1, 40)
        .build(vec![annual_rate_per_1000; 61 * 40])
        .unwrap()
}

fn flat_mortality(annual_q: f64) -> (MortalityAssumptionSet, Vec<f32>) {
    let table = MortalityTable::new(vec![annual_q; 66 * 50], 20, 85, 50, 0);
    let set = MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ));
    let q_monthly = (1.0 - (1.0 - annual_q).powf(1.0 / 12.0)) as f32;
    (set, vec![q_monthly; 1440])
}

fn flat_lapse(annual_w: f64, years: usize) -> (LapseTable, Vec<f32>) {
    let table = LapseTable::new_simple(
        vec![annual_w; years],
        LapseMetadata::new(
            "parity_lapse".into(),
            "test".into(),
            "1.0".into(),
            LapseBasis::HealthyLife,
        ),
        1,
        years as u32,
    )
    .unwrap();
    let w_monthly = (1.0 - (1.0 - annual_w).powf(1.0 / 12.0)) as f32;
    (table, vec![w_monthly; years * 12])
}

/// Assert month-by-month net cash flow (`premium - death_claims - surrender_benefits`)
/// agreement between the IR-generated `f64` kernel and `FlexibleProductEngine`.
///
/// Uses a hybrid tolerance `max(abs_tol, rel_tol * |engine_ncf|)` on every month
/// so offsetting early/late errors cannot hide behind cumulative sums.
fn assert_monthly_ncf_parity(
    label: &str,
    kernel_ncf: &[f64],
    engine_periods: &[flexible_engine::MonthlyPeriod],
    abs_tol: f64,
    rel_tol: f64,
) {
    assert_eq!(
        kernel_ncf.len(),
        engine_periods.len(),
        "{label}: month count mismatch (kernel={}, engine={})",
        kernel_ncf.len(),
        engine_periods.len()
    );
    for (m, (&k_ncf, p)) in kernel_ncf.iter().zip(engine_periods.iter()).enumerate() {
        let e_ncf = p.premium - p.death_claims - p.surrender_benefits;
        let diff = (k_ncf - e_ncf).abs();
        let tol = abs_tol.max(rel_tol * e_ncf.abs());
        assert!(
            diff <= tol,
            "{label} month {m}: kernel NCF ({k_ncf:.6}) vs engine NCF ({e_ncf:.6}), \
             diff={diff:.6} > tol={tol:.6}"
        );
    }
}

/// Mechanic 1 (A2.1): Duration-indexed surrender charge schedule.
///
/// Isolates surrender charges (zero mortality/COI/expenses, monthly premium +
/// flat crediting + flat lapse + graded SC schedule 10% -> 8% -> 6% -> 4% -> 2% -> 0%)
/// and verifies that:
/// - Applying the surrender charge schedule strictly reduces surrender outflows
///   (higher NCF) vs an empty schedule in years 1..=5 and matches in year 6 (0%).
/// - The IR-generated `f64` kernel's cumulative surrender-charge savings and
///   monthly net cash flows match `FlexibleProductEngine` within tight tolerance.
/// - The IR-generated `f32` shader mirror agrees with `f64` within 1e-4 relative.
#[test]
fn mechanic_1_surrender_charge_schedule_parity() {
    let annual_q = 0.0; // isolate surrender charges (COI basis is Mechanic 5 / PR-5)
    let annual_w = 0.08;
    let annual_cr = 0.04;
    let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;
    let months: u32 = 72; // 6 policy years (5 years of SC + 1 year at 0%)

    let (mort_set, mort_gpu) = flat_mortality(annual_q);
    let (lapse_table, lapse_gpu) = flat_lapse(annual_w, 10);

    // Annual surrender charge schedule: 10%, 8%, 6%, 4%, 2%, 0%
    let sc_annual = vec![0.10, 0.08, 0.06, 0.04, 0.02, 0.0];
    let mut sc_monthly_gpu = Vec::with_capacity(months as usize);
    for &rate in &sc_annual {
        for _ in 0..12 {
            sc_monthly_gpu.push(rate as f32);
        }
    }

    // 1. FlexibleProductEngine: with vs without surrender charge schedule
    // Uses unmodified standard_ul_cycle() (BOP lapse before premium/interest/mortality).
    let engine = FlexibleProductEngine::new();
    let mut base_product =
        UniversalLifeProduct::new("UL_PARITY_SC", 40, 100_000.0, 2_400.0).with_premium_mode(12);
    // Zero policy-side expense charges to isolate Mechanic 1 (expenses are Mechanic 6 / PR-6).
    base_product.expense_charges = ExpenseCharges {
        premium_load_percent: 0.0,
        per_policy_monthly: 0.0,
        per_unit_monthly: 0.0,
    };
    let sc_product = base_product
        .clone()
        .with_surrender_schedule(SurrenderChargeSchedule::percentage(sc_annual));
    let assumptions = FlexibleAssumptions::new(&mort_set, annual_cr)
        .with_lapse(&lapse_table)
        .with_max_months(months);

    // initial_premium = 0.0 matches gpu_policy.account_value = 0.0 (monthly premium comes from target_premium / 12)
    let proj_no_sc = engine.project_ul(&base_product, &assumptions, 0.0).unwrap();
    let proj_with_sc = engine.project_ul(&sc_product, &assumptions, 0.0).unwrap();

    let eng_surrender_no_sc: f64 = proj_no_sc
        .periods
        .iter()
        .map(|p| p.surrender_benefits)
        .sum();
    let eng_surrender_with_sc: f64 = proj_with_sc
        .periods
        .iter()
        .map(|p| p.surrender_benefits)
        .sum();
    let eng_sc_savings = eng_surrender_no_sc - eng_surrender_with_sc;
    assert!(
        eng_sc_savings > 0.0,
        "engine surrender charge must strictly reduce surrender outflows"
    );

    // 2. IR-generated GPU kernel (f64 reference & f32 mirror): with vs without SC
    let gpu_policy = GpuPolicyInput {
        account_value: 0.0,
        face_amount: 100_000.0,
        premium_monthly: 200.0,
        attained_age_months: 40 * 12,
        remaining_months: months + 12, // avoid maturity endowment in month 72
        policy_month: 0,
        weight: 1.0,
        ..Default::default()
    };
    let credited_rates = vec![monthly_cr as f32; months as usize];

    let params_no_sc = PairProjectionParams {
        mortality_table: &mort_gpu,
        aux: AuxTableRefs {
            lapse_table: &lapse_gpu,
            ..Default::default()
        },
        ..Default::default()
    };
    let params_with_sc = PairProjectionParams {
        mortality_table: &mort_gpu,
        aux: AuxTableRefs {
            lapse_table: &lapse_gpu,
            surrender_charge_table: &sc_monthly_gpu,
            ..Default::default()
        },
        ..Default::default()
    };

    let ncf_no_sc = project_pair_ncf_f64(&gpu_policy, &credited_rates, &params_no_sc);
    let ncf_with_sc = project_pair_ncf_f64(&gpu_policy, &credited_rates, &params_with_sc);
    let ncf_with_sc_f32 =
        project_pair_ncf_f32_shader_mirror(&gpu_policy, &credited_rates, &params_with_sc);

    // Month 0 has av_bop = 0 -> SC = 0; months 1..60 have strictly higher NCF (lower
    // surrender payout) with SC, and year 6 (0% SC) matches the no-SC baseline.
    assert!((ncf_with_sc.ncf[0] - ncf_no_sc.ncf[0]).abs() < 1e-12);
    for m in 1..60usize {
        assert!(
            ncf_with_sc.ncf[m] > ncf_no_sc.ncf[m],
            "month {m}: surrender charge must increase NCF (with={}, without={})",
            ncf_with_sc.ncf[m],
            ncf_no_sc.ncf[m]
        );
    }
    for m in 60..72usize {
        assert!(
            (ncf_with_sc.ncf[m] - ncf_no_sc.ncf[m]).abs() < 1e-12,
            "month {m}: 0% SC year must match no-SC baseline"
        );
    }

    // Kernel's cumulative SC savings matches FlexibleProductEngine's SC savings closely
    // (small residual only from f32 table quantization of credited_rates / lapse_table).
    let kernel_sc_savings = ncf_no_sc.gross_benefits - ncf_with_sc.gross_benefits;
    assert!(kernel_sc_savings > 0.0);
    let rel_diff = (kernel_sc_savings - eng_sc_savings).abs() / eng_sc_savings;
    assert!(
        rel_diff < 1e-3,
        "kernel SC savings ({kernel_sc_savings:.6}) vs engine SC savings ({eng_sc_savings:.6}); rel_diff={rel_diff:.2e}"
    );
    assert_monthly_ncf_parity(
        "Mechanic 1 (surrender charge)",
        &ncf_with_sc.ncf,
        &proj_with_sc.periods,
        1e-2,
        1e-3,
    );

    // f32 shader mirror matches f64 reference within 1e-4 relative on gross benefits
    let f32_rel_err = ((ncf_with_sc_f32.gross_benefits as f64) - ncf_with_sc.gross_benefits).abs()
        / ncf_with_sc.gross_benefits.max(1.0);
    assert!(
        f32_rel_err < 1e-4,
        "f32 mirror vs f64 reference relative error {f32_rel_err:.2e} exceeded 1e-4"
    );
}

/// Mechanic 2 (A2.2): No-Lapse Guarantee (NLG) shadow account.
///
/// Verifies that when AV depletes to `<= 0`:
/// - Without NLG (`has_nlg = 0`), both `FlexibleProductEngine` and the IR-generated
///   kernel terminate the policy early so no further death claims are paid.
/// - With an active shadow account (`has_nlg = 1`, `shadow_av > 0`), both
///   `FlexibleProductEngine` and the IR-generated kernel keep the policy in force
///   through the full horizon and continue paying death claims.
/// - When `shadow_av` is exhausted (`<= 0`), the policy lapses just like `has_nlg = 0`.
/// - The IR-generated `f32` shader mirror agrees with `f64` within 1e-4 relative.
#[test]
fn mechanic_2_nlg_shadow_account_parity() {
    let annual_q = 0.02; // high mortality so COI quickly depletes small AV
    let annual_cr = 0.03;
    let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;
    let months: u32 = 60;

    let (mort_set, mort_gpu) = flat_mortality(annual_q);
    let coi_table = flat_coi_rate_table("high_coi", 50.0); // $50/$1K annual COI to deplete AV quickly
    let shadow_coi_table = flat_coi_rate_table("shadow_coi", 0.5); // $0.50/$1K so shadow stays positive

    // 1. FlexibleProductEngine: identical low-AV policy without vs with shadow NLG
    let engine = FlexibleProductEngine::new();
    let mut base_product = UniversalLifeProduct::new("UL_NLG_PARITY", 65, 200_000.0, 0.0)
        .with_premium_mode(12)
        .with_cycle_steps(CycleStep::standard_gul_cycle());
    base_product.expense_charges = ExpenseCharges {
        premium_load_percent: 0.0,
        per_policy_monthly: 0.0,
        per_unit_monthly: 0.0,
    };

    let mut nlg_product = base_product.clone();
    nlg_product.nlg = Some(NoLapseGuaranteeSpec {
        enabled: true,
        nlg_type: NlgType::ShadowAccount,
        catch_up_allowed: false,
        shadow_accounts: vec![ShadowAccountSpec {
            name: "primary".to_string(),
            charges: vec![
                Charge::new("zero_fee", 0.0)
                    .with_frequency(ChargeFrequency::Monthly)
                    .with_basis(ChargeBasis::Flat)
                    .with_guaranteed_amount(0.0),
            ],
            coi_table_name: "shadow_coi".to_string(),
            coi_rate_convention: CoiRateConvention::Compound,
            credited_rate_schedule: vec![annual_cr],
            grace_period_months: 0,
        }],
        ..Default::default()
    });

    let assumptions_no_nlg = FlexibleAssumptions::new(&mort_set, annual_cr)
        .with_coi_table(&coi_table)
        .with_max_months(months);
    let assumptions_nlg = FlexibleAssumptions::new(&mort_set, annual_cr)
        .with_coi_table(&coi_table)
        .with_shadow_coi_tables(vec![Some(&shadow_coi_table)])
        .with_max_months(months);

    // Small initial AV ($2,000) depletes in a few months under $50/$1K COI on $200K face.
    let proj_no_nlg = engine
        .project_ul(&base_product, &assumptions_no_nlg, 2_000.0)
        .unwrap();
    let proj_nlg = engine
        .project_ul(&nlg_product, &assumptions_nlg, 2_000.0)
        .unwrap();

    assert!(
        proj_no_nlg.num_months() < months as usize,
        "engine non-NLG policy must lapse early when AV depletes (survived {} months)",
        proj_no_nlg.num_months()
    );
    assert_eq!(
        proj_nlg.num_months(),
        months as usize,
        "engine shadow-NLG policy must stay in force for full horizon"
    );
    let eng_db_no_nlg: f64 = proj_no_nlg.periods.iter().map(|p| p.death_claims).sum();
    let eng_db_nlg: f64 = proj_nlg.periods.iter().map(|p| p.death_claims).sum();
    assert!(
        eng_db_nlg > eng_db_no_nlg,
        "engine shadow-NLG must pay strictly more death benefits ({eng_db_nlg} vs {eng_db_no_nlg})"
    );

    // 2. IR-generated GPU kernel (f64 reference & f32 mirror): no NLG vs active NLG vs exhausted NLG
    let base_gpu = GpuPolicyInput {
        account_value: 2_000.0,
        face_amount: 200_000.0,
        premium_monthly: 0.0,
        attained_age_months: 65 * 12,
        remaining_months: months + 12,
        policy_month: 0,
        weight: 1.0,
        ..Default::default()
    };
    let nlg_active_gpu = GpuPolicyInput {
        has_nlg: 1,
        shadow_av: 50_000.0, // well-funded shadow account stays > 0 for all 60 months
        shadow_rate_monthly: monthly_cr as f32,
        ..base_gpu
    };
    let nlg_exhausted_gpu = GpuPolicyInput {
        has_nlg: 1,
        shadow_av: 0.0, // exhausted shadow account provides no protection
        shadow_rate_monthly: monthly_cr as f32,
        ..base_gpu
    };

    let credited_rates = vec![monthly_cr as f32; months as usize];
    let params = PairProjectionParams {
        mortality_table: &mort_gpu,
        ..Default::default()
    };

    let ncf_no_nlg = project_pair_ncf_f64(&base_gpu, &credited_rates, &params);
    let ncf_nlg = project_pair_ncf_f64(&nlg_active_gpu, &credited_rates, &params);
    let ncf_nlg_exhausted = project_pair_ncf_f64(&nlg_exhausted_gpu, &credited_rates, &params);
    let ncf_nlg_f32 = project_pair_ncf_f32_shader_mirror(&nlg_active_gpu, &credited_rates, &params);

    // Without NLG, policy terminates early (fewer projected months than horizon).
    assert!(
        ncf_no_nlg.ncf.len() < months as usize,
        "kernel non-NLG policy must lapse before month {months} (projected {} months)",
        ncf_no_nlg.ncf.len()
    );
    // With active shadow NLG, policy stays in force for all 60 months and pays death claims.
    assert_eq!(
        ncf_nlg.ncf.len(),
        months as usize,
        "kernel shadow-NLG policy must stay in force for all {months} months"
    );
    assert!(
        ncf_nlg.ncf.last().copied().unwrap_or(0.0) < 0.0,
        "kernel shadow-NLG policy must keep paying death claims through month {months}"
    );
    assert!(
        ncf_nlg.gross_benefits > ncf_no_nlg.gross_benefits * 2.0,
        "kernel shadow-NLG gross benefits ({}) must far exceed lapsed non-NLG ({})",
        ncf_nlg.gross_benefits,
        ncf_no_nlg.gross_benefits
    );
    // Exhausted shadow account collapses to non-NLG behavior.
    assert!(
        (ncf_nlg_exhausted.gross_benefits - ncf_no_nlg.gross_benefits).abs() < 1e-9,
        "exhausted shadow account must match non-NLG lapse behavior"
    );

    // Because both engine and kernel keep inforce decaying only by mortality q_m for all 60 months
    // with flat death benefit = $200K, cumulative death benefits must match closely!
    let rel_diff = (ncf_nlg.gross_benefits - eng_db_nlg).abs() / eng_db_nlg;
    assert!(
        rel_diff < 1e-3,
        "kernel NLG death benefits ({:.4}) vs engine ({:.4}); rel_diff={rel_diff:.2e}",
        ncf_nlg.gross_benefits,
        eng_db_nlg
    );

    // f32 shader mirror agrees with f64 reference within 1e-4 relative.
    let f32_rel_err = ((ncf_nlg_f32.gross_benefits as f64) - ncf_nlg.gross_benefits).abs()
        / ncf_nlg.gross_benefits.max(1.0);
    assert!(
        f32_rel_err < 1e-4,
        "f32 NLG mirror vs f64 reference relative error {f32_rel_err:.2e} exceeded 1e-4"
    );
}

/// Mechanic 3 (A2.3): Policy loans (interest accrual, net DB/CSV, overloan termination).
///
/// Verifies that:
/// - A policy with an outstanding loan accrues loan interest at `loan_rate_monthly`
///   and reduces death benefits (`max(db - loan, 0)`) and surrender payouts
///   (`max(csv - loan, 0)`), matching `FlexibleProductEngine`'s net-of-loan direction
///   and the exact closed-form loan-compound offset.
/// - When `loan_balance` exceeds `csv` without NLG protection, the policy terminates
///   due to overloan; with active NLG, overloan termination is prevented.
/// - The IR-generated `f32` shader mirror agrees with `f64` within 1e-4 relative.
#[test]
fn mechanic_3_policy_loan_parity() {
    let annual_q = 0.01;
    let annual_w = 0.05;
    let annual_cr = 0.04;
    let annual_loan_rate = 0.06;
    let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;
    let monthly_loan_rate = (1.0_f64 + annual_loan_rate).powf(1.0 / 12.0) - 1.0;
    let months: u32 = 36;

    let (mort_set, mort_gpu) = flat_mortality(annual_q);
    let (lapse_table, lapse_gpu) = flat_lapse(annual_w, 10);

    // 1. FlexibleProductEngine: unloaned vs loaned policy
    let engine = FlexibleProductEngine::new();
    let mut product_no_loan =
        UniversalLifeProduct::new("UL_LOAN_PARITY", 45, 200_000.0, 2_400.0).with_premium_mode(12);
    product_no_loan.expense_charges = ExpenseCharges {
        premium_load_percent: 0.0,
        per_policy_monthly: 0.0,
        per_unit_monthly: 0.0,
    };

    let mut product_loan = product_no_loan.clone();
    product_loan.cycle_steps = vec![
        CycleStep::ApplyLapse,
        CycleStep::ApplyPremium,
        CycleStep::DeductExpenseCharges,
        CycleStep::CalculateDeathBenefit,
        CycleStep::CalculateNAAR,
        CycleStep::DeductCOI,
        CycleStep::CreditInterest,
        CycleStep::MaintainPolicyLoan,
        CycleStep::ApplyMortality,
        CycleStep::CalculateSurrenderValue,
        CycleStep::RecordEndOfPeriod,
    ];
    product_loan.loan_spec = Some(PolicyLoanSpec {
        loan_interest_rate_monthly: monthly_loan_rate,
        loan_credited_rate_monthly: monthly_cr,
        interest_convention: LoanInterestConvention::Advance,
        preferred_loan_after_year: 0,
        preferred_interest_rate_monthly: monthly_loan_rate,
        preferred_credited_rate_monthly: monthly_cr,
    });

    let assumptions_no_loan = FlexibleAssumptions::new(&mort_set, annual_cr)
        .with_lapse(&lapse_table)
        .with_max_months(months);
    let assumptions_loan = FlexibleAssumptions::new(&mort_set, annual_cr)
        .with_lapse(&lapse_table)
        .with_loan_utilization_rate(0.25)
        .with_max_months(months);

    let proj_no_loan = engine
        .project_ul(&product_no_loan, &assumptions_no_loan, 40_000.0)
        .unwrap();
    let proj_loan = engine
        .project_ul(&product_loan, &assumptions_loan, 40_000.0)
        .unwrap();

    let eng_net_surr_no_loan: f64 = proj_no_loan
        .periods
        .iter()
        .map(|p| p.surrender_benefits - p.loan_released_at_surrender)
        .sum();
    let eng_net_surr_loan: f64 = proj_loan
        .periods
        .iter()
        .map(|p| p.surrender_benefits - p.loan_released_at_surrender)
        .sum();
    assert!(
        eng_net_surr_loan < eng_net_surr_no_loan,
        "engine policy loan must strictly reduce net surrender payouts ({eng_net_surr_loan} vs {eng_net_surr_no_loan})"
    );

    // 2. IR-generated GPU kernel: unloaned vs loaned policy + closed-form offset check
    let unloaned_gpu = GpuPolicyInput {
        account_value: 40_000.0,
        face_amount: 200_000.0,
        premium_monthly: 200.0,
        attained_age_months: 45 * 12,
        remaining_months: months + 12,
        policy_month: 0,
        weight: 1.0,
        ..Default::default()
    };
    let loaned_gpu = GpuPolicyInput {
        loan_balance: 10_000.0,
        loan_rate_monthly: monthly_loan_rate as f32,
        ..unloaned_gpu
    };

    let credited_rates = vec![monthly_cr as f32; months as usize];
    let params = PairProjectionParams {
        mortality_table: &mort_gpu,
        aux: AuxTableRefs {
            lapse_table: &lapse_gpu,
            ..Default::default()
        },
        ..Default::default()
    };

    let ncf_unloaned = project_pair_ncf_f64(&unloaned_gpu, &credited_rates, &params);
    let ncf_loaned = project_pair_ncf_f64(&loaned_gpu, &credited_rates, &params);
    let ncf_loaned_f32 = project_pair_ncf_f32_shader_mirror(&loaned_gpu, &credited_rates, &params);

    assert!(
        ncf_loaned.gross_benefits < ncf_unloaned.gross_benefits,
        "kernel policy loan must strictly reduce gross benefits ({} vs {})",
        ncf_loaned.gross_benefits,
        ncf_unloaned.gross_benefits
    );

    // Closed-form check: in standard_ul_cycle(), BOP surrenders settle the BOP loan
    // before interest accrual, then loan compounds to L_m = L_{m-1} * (1 + r_loan),
    // and EOP deaths settle the EOP loan:
    //   delta_benefit_m = surrenders_m * L_bop + deaths_m * L_eop.
    let q_m = mort_gpu[0] as f64;
    let w_m = lapse_gpu[0] as f64;
    let r_l = (monthly_loan_rate as f32) as f64;
    let mut expected_reduction = 0.0_f64;
    let mut inforce = 1.0_f64;
    let mut loan = 10_000.0_f64;
    for _ in 0..months {
        let surrenders = inforce * w_m;
        let after_lapse = inforce - surrenders;
        let loan_bop = loan;
        loan *= 1.0 + r_l;
        let deaths = after_lapse * q_m;
        expected_reduction += surrenders * loan_bop + deaths * loan;
        inforce = after_lapse - deaths;
    }
    let actual_reduction = ncf_unloaned.gross_benefits - ncf_loaned.gross_benefits;
    let rel_err = (actual_reduction - expected_reduction).abs() / expected_reduction;
    assert!(
        rel_err < 1e-10,
        "kernel loan benefit reduction ({actual_reduction:.6}) must match analytical ({expected_reduction:.6}); rel_err={rel_err:.2e}"
    );

    // 3. Overloan termination: when loan starts near AV and compounds faster than credited rate
    // (6% loan vs 1% credited), loan overtakes CSV -> policy terminates without NLG,
    // but stays in force with active NLG.
    let low_cr = vec![((1.01_f64).powf(1.0 / 12.0) - 1.0) as f32; months as usize];
    let overloan_gpu = GpuPolicyInput {
        account_value: 10_000.0,
        face_amount: 200_000.0,
        premium_monthly: 0.0,
        attained_age_months: 45 * 12,
        remaining_months: months + 12,
        policy_month: 0,
        weight: 1.0,
        loan_balance: 9_900.0,
        loan_rate_monthly: monthly_loan_rate as f32,
        ..Default::default()
    };
    let overloan_with_nlg = GpuPolicyInput {
        has_nlg: 1,
        shadow_av: 50_000.0,
        shadow_rate_monthly: monthly_cr as f32,
        ..overloan_gpu
    };
    let ncf_overloan = project_pair_ncf_f64(&overloan_gpu, &low_cr, &params);
    let ncf_overloan_nlg = project_pair_ncf_f64(&overloan_with_nlg, &low_cr, &params);

    assert!(
        ncf_overloan.ncf.len() < months as usize,
        "overloan without NLG must terminate policy early (projected {} months)",
        ncf_overloan.ncf.len()
    );
    assert_eq!(
        ncf_overloan_nlg.ncf.len(),
        months as usize,
        "active NLG must prevent overloan termination"
    );

    // 4. f32 shader mirror agrees with f64 reference within 1e-4 relative.
    let f32_rel_err = ((ncf_loaned_f32.gross_benefits as f64) - ncf_loaned.gross_benefits).abs()
        / ncf_loaned.gross_benefits.max(1.0);
    assert!(
        f32_rel_err < 1e-4,
        "f32 loan mirror vs f64 reference relative error {f32_rel_err:.2e} exceeded 1e-4"
    );
}

/// Mechanic 4 (A2.4): Death benefit option (Level A vs Increasing B) &
/// attained-age IRC §7702 corridor schedule.
///
/// Verifies that:
/// - Switching from `db_option = 0` (Level A) to `db_option = 1` (Increasing B)
///   pays `face + AV` instead of `max(face, AV * corridor)` and matches
///   `FlexibleProductEngine` within 1e-3 relative.
/// - Supplying an attained-age `corridor_table` (IRC §7702 schedule stepping down
///   with attained age) lifts the Level A death benefit above `face_amount` when
///   `AV * corridor(age) > face` and matches `FlexibleProductEngine` within 1e-3.
/// - The IR-generated `f32` shader mirror agrees with `f64` within 1e-4 relative.
#[test]
fn mechanic_4_db_option_and_corridor_parity() {
    let annual_q = 0.01;
    let annual_cr = 0.04;
    let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;
    let months: u32 = 60; // 5 years: ages 40..44

    let (mort_set, mort_gpu) = flat_mortality(annual_q);

    // Subtest A: Level (Option A, corridor = 1.0) vs Increasing (Option B)
    let engine = FlexibleProductEngine::new();
    let mut level_product = UniversalLifeProduct::new("UL_DB_LEVEL", 40, 100_000.0, 0.0)
        .with_premium_mode(12)
        .with_db_option(DeathBenefitOption::LevelA)
        .with_corridor_factors(vec![1.0; 122]);
    level_product.expense_charges = ExpenseCharges {
        premium_load_percent: 0.0,
        per_policy_monthly: 0.0,
        per_unit_monthly: 0.0,
    };
    let inc_product = level_product
        .clone()
        .with_db_option(DeathBenefitOption::IncreasingB);

    let assumptions = FlexibleAssumptions::new(&mort_set, annual_cr).with_max_months(months);
    let proj_level = engine
        .project_ul(&level_product, &assumptions, 80_000.0)
        .unwrap();
    let proj_inc = engine
        .project_ul(&inc_product, &assumptions, 80_000.0)
        .unwrap();

    let eng_db_level: f64 = proj_level.periods.iter().map(|p| p.death_claims).sum();
    let eng_db_inc: f64 = proj_inc.periods.iter().map(|p| p.death_claims).sum();
    assert!(
        eng_db_inc > eng_db_level * 1.5,
        "engine IncreasingB death claims ({eng_db_inc}) must far exceed LevelA ({eng_db_level})"
    );

    let level_gpu = GpuPolicyInput {
        account_value: 80_000.0,
        face_amount: 100_000.0,
        premium_monthly: 0.0,
        attained_age_months: 40 * 12,
        remaining_months: months + 12,
        policy_month: 0,
        weight: 1.0,
        db_option: 0,
        ..Default::default()
    };
    let inc_gpu = GpuPolicyInput {
        db_option: 1,
        ..level_gpu
    };
    let credited_rates = vec![monthly_cr as f32; months as usize];
    let params_flat = PairProjectionParams {
        mortality_table: &mort_gpu,
        corridor_factor: 1.0,
        coi_discount_rate_monthly: monthly_cr,
        ..Default::default()
    };

    let ncf_level = project_pair_ncf_f64(&level_gpu, &credited_rates, &params_flat);
    let ncf_inc = project_pair_ncf_f64(&inc_gpu, &credited_rates, &params_flat);
    let ncf_inc_f32 = project_pair_ncf_f32_shader_mirror(&inc_gpu, &credited_rates, &params_flat);

    let rel_err_level = (ncf_level.gross_benefits - eng_db_level).abs() / eng_db_level;
    let rel_err_inc = (ncf_inc.gross_benefits - eng_db_inc).abs() / eng_db_inc;
    assert!(
        rel_err_level < 1e-3,
        "LevelA kernel ({:.4}) vs engine ({:.4}); rel_err={rel_err_level:.2e}",
        ncf_level.gross_benefits,
        eng_db_level
    );
    assert!(
        rel_err_inc < 1e-3,
        "IncreasingB kernel ({:.4}) vs engine ({:.4}); rel_err={rel_err_inc:.2e}",
        ncf_inc.gross_benefits,
        eng_db_inc
    );

    // Subtest B: Attained-age IRC §7702 corridor schedule stepping down by attained age
    // Age 40 -> 2.50, Age 41 -> 2.43, Age 42 -> 2.36, Age 43 -> 2.29, Age 44 -> 2.22, ...
    let mut corridor_f64 = vec![2.50_f64; 122];
    for (age, slot) in corridor_f64.iter_mut().enumerate().skip(41) {
        *slot = (2.50 - 0.07 * (age - 40) as f64).max(1.05);
    }
    let corridor_f32: Vec<f32> = corridor_f64.iter().map(|&v| v as f32).collect();

    let corridor_product = level_product
        .clone()
        .with_corridor_factors(corridor_f64.clone());
    let proj_corridor = engine
        .project_ul(&corridor_product, &assumptions, 80_000.0)
        .unwrap();
    let eng_db_corridor: f64 = proj_corridor.periods.iter().map(|p| p.death_claims).sum();
    assert!(
        eng_db_corridor > eng_db_level * 1.8,
        "engine IRC 7702 corridor must lift LevelA death benefit well above face"
    );

    let params_corridor = PairProjectionParams {
        mortality_table: &mort_gpu,
        aux: AuxTableRefs {
            corridor_table: &corridor_f32,
            ..Default::default()
        },
        corridor_factor: 1.0,
        coi_discount_rate_monthly: monthly_cr,
        ..Default::default()
    };
    let ncf_corridor = project_pair_ncf_f64(&level_gpu, &credited_rates, &params_corridor);
    let ncf_corridor_f32 =
        project_pair_ncf_f32_shader_mirror(&level_gpu, &credited_rates, &params_corridor);

    let rel_err_corridor = (ncf_corridor.gross_benefits - eng_db_corridor).abs() / eng_db_corridor;
    assert!(
        rel_err_corridor < 1e-3,
        "Corridor kernel ({:.4}) vs engine ({:.4}); rel_err={rel_err_corridor:.2e}",
        ncf_corridor.gross_benefits,
        eng_db_corridor
    );
    assert_monthly_ncf_parity(
        "Mechanic 4 (LevelA)",
        &ncf_level.ncf,
        &proj_level.periods,
        1e-2,
        1e-3,
    );
    assert_monthly_ncf_parity(
        "Mechanic 4 (IncreasingB)",
        &ncf_inc.ncf,
        &proj_inc.periods,
        1e-2,
        1e-3,
    );
    assert_monthly_ncf_parity(
        "Mechanic 4 (IRC 7702 corridor)",
        &ncf_corridor.ncf,
        &proj_corridor.periods,
        1e-2,
        1e-3,
    );

    // f32 mirror checks
    let f32_inc_err = ((ncf_inc_f32.gross_benefits as f64) - ncf_inc.gross_benefits).abs()
        / ncf_inc.gross_benefits.max(1.0);
    let f32_corr_err = ((ncf_corridor_f32.gross_benefits as f64) - ncf_corridor.gross_benefits)
        .abs()
        / ncf_corridor.gross_benefits.max(1.0);
    assert!(f32_inc_err < 1e-4, "IncreasingB f32 err {f32_inc_err:.2e}");
    assert!(f32_corr_err < 1e-4, "Corridor f32 err {f32_corr_err:.2e}");
}

/// Mechanic 5 (A2.5 & A4): Distinct COI basis (`coi_table` decoupled from mortality `qx`)
/// and one-month COI discounting (`DB / (1 + r) - AV`).
///
/// Verifies that:
/// - Supplying a distinct `coi_table` (higher than mortality `qx`) drains AV faster
///   and reduces surrender payouts while keeping death claims driven by `mortality_table`,
///   matching `FlexibleProductEngine` within 1e-3 relative.
/// - Supplying `coi_discount_rate_monthly > 0` reduces NAAR (`DB / (1 + r) - AV`),
///   reducing COI charges and leaving higher AV/surrender payouts, matching
///   `FlexibleProductEngine`'s `step_calculate_n_a_a_r` formula.
/// - The IR-generated `f32` shader mirror agrees with `f64` within 1e-4 relative.
#[test]
fn mechanic_5_coi_basis_and_discounting_parity() {
    let annual_q = 0.005; // mortality qx = 0.5%/yr
    let annual_coi_per_1000 = 24.0; // distinct COI = $24/$1K/yr (~4.8x mortality)
    let annual_w = 0.06;
    let annual_cr = 0.04;
    let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;
    let monthly_coi = (annual_coi_per_1000 / 12_000.0) as f32; // matches CoiRateConvention::Simple default
    let months: u32 = 48;

    let (mort_set, mort_gpu) = flat_mortality(annual_q);
    let (lapse_table, lapse_gpu) = flat_lapse(annual_w, 10);
    let coi_rate_table = flat_coi_rate_table("distinct_coi", annual_coi_per_1000);
    let coi_gpu = vec![monthly_coi; 1440];

    // 1. FlexibleProductEngine with distinct COI table (and guaranteed_rate = 0% vs 4% for NAAR discounting)
    let engine = FlexibleProductEngine::new();
    let mut prod_undisc = UniversalLifeProduct::new("UL_COI_PARITY", 45, 200_000.0, 0.0)
        .with_premium_mode(12)
        .with_guaranteed_rate(0.0)
        .with_corridor_factors(vec![1.0; 122]);
    prod_undisc.expense_charges = ExpenseCharges {
        premium_load_percent: 0.0,
        per_policy_monthly: 0.0,
        per_unit_monthly: 0.0,
    };
    // Uses unmodified standard_ul_cycle() (BOP lapse before premium/COI/interest/mortality).
    let prod_disc = prod_undisc.clone().with_guaranteed_rate(annual_cr);

    let assumptions = FlexibleAssumptions::new(&mort_set, annual_cr)
        .with_lapse(&lapse_table)
        .with_coi_table(&coi_rate_table)
        .with_max_months(months);

    let proj_undisc = engine
        .project_ul(&prod_undisc, &assumptions, 50_000.0)
        .unwrap();
    let proj_disc = engine
        .project_ul(&prod_disc, &assumptions, 50_000.0)
        .unwrap();

    let eng_ben_undisc: f64 = proj_undisc
        .periods
        .iter()
        .map(|p| p.death_claims + p.surrender_benefits)
        .sum();
    let eng_ben_disc: f64 = proj_disc
        .periods
        .iter()
        .map(|p| p.death_claims + p.surrender_benefits)
        .sum();
    assert!(
        eng_ben_disc > eng_ben_undisc,
        "engine one-month COI discounting must reduce COI and leave higher surrender benefits"
    );

    // 2. IR-generated GPU kernel: fallback (qx) vs distinct COI (undiscounted) vs distinct COI (discounted)
    let gpu_policy = GpuPolicyInput {
        account_value: 50_000.0,
        face_amount: 200_000.0,
        premium_monthly: 0.0,
        attained_age_months: 45 * 12,
        remaining_months: months + 12,
        policy_month: 0,
        weight: 1.0,
        ..Default::default()
    };
    let credited_rates = vec![monthly_cr as f32; months as usize];

    let params_fallback = PairProjectionParams {
        mortality_table: &mort_gpu,
        aux: AuxTableRefs {
            lapse_table: &lapse_gpu,
            ..Default::default()
        },
        ..Default::default()
    };
    let params_coi_undisc = PairProjectionParams {
        mortality_table: &mort_gpu,
        aux: AuxTableRefs {
            lapse_table: &lapse_gpu,
            coi_table: &coi_gpu,
            ..Default::default()
        },
        coi_discount_rate_monthly: 0.0,
        ..Default::default()
    };
    let params_coi_disc = PairProjectionParams {
        mortality_table: &mort_gpu,
        aux: AuxTableRefs {
            lapse_table: &lapse_gpu,
            coi_table: &coi_gpu,
            ..Default::default()
        },
        coi_discount_rate_monthly: monthly_cr,
        ..Default::default()
    };

    let ncf_fallback = project_pair_ncf_f64(&gpu_policy, &credited_rates, &params_fallback);
    let ncf_undisc = project_pair_ncf_f64(&gpu_policy, &credited_rates, &params_coi_undisc);
    let ncf_disc = project_pair_ncf_f64(&gpu_policy, &credited_rates, &params_coi_disc);
    let ncf_disc_f32 =
        project_pair_ncf_f32_shader_mirror(&gpu_policy, &credited_rates, &params_coi_disc);

    // Distinct higher COI drains AV faster -> strictly lower surrender benefits than mortality fallback
    assert!(
        ncf_undisc.gross_benefits < ncf_fallback.gross_benefits,
        "distinct higher coi_table must drain AV faster than mortality fallback ({} vs {})",
        ncf_undisc.gross_benefits,
        ncf_fallback.gross_benefits
    );
    // One-month COI discounting reduces NAAR -> lower COI -> strictly higher surrender benefits
    assert!(
        ncf_disc.gross_benefits > ncf_undisc.gross_benefits,
        "one-month COI discounting must reduce COI and raise surrender benefits ({} vs {})",
        ncf_disc.gross_benefits,
        ncf_undisc.gross_benefits
    );

    // Differential parity against FlexibleProductEngine for both undiscounted and discounted COI
    let rel_undisc = (ncf_undisc.gross_benefits - eng_ben_undisc).abs() / eng_ben_undisc;
    let rel_disc = (ncf_disc.gross_benefits - eng_ben_disc).abs() / eng_ben_disc;
    assert!(
        rel_undisc < 1e-3,
        "Distinct COI (undiscounted) kernel ({:.4}) vs engine ({:.4}); rel_err={rel_undisc:.2e}",
        ncf_undisc.gross_benefits,
        eng_ben_undisc
    );
    assert!(
        rel_disc < 1e-3,
        "Distinct COI (discounted) kernel ({:.4}) vs engine ({:.4}); rel_err={rel_disc:.2e}",
        ncf_disc.gross_benefits,
        eng_ben_disc
    );
    assert_monthly_ncf_parity(
        "Mechanic 5 (distinct COI undiscounted)",
        &ncf_undisc.ncf,
        &proj_undisc.periods,
        1e-2,
        1e-3,
    );
    assert_monthly_ncf_parity(
        "Mechanic 5 (distinct COI discounted)",
        &ncf_disc.ncf,
        &proj_disc.periods,
        1e-2,
        1e-3,
    );

    // f32 mirror agrees with f64 reference within 1e-4 relative
    let f32_rel_err = ((ncf_disc_f32.gross_benefits as f64) - ncf_disc.gross_benefits).abs()
        / ncf_disc.gross_benefits.max(1.0);
    assert!(
        f32_rel_err < 1e-4,
        "f32 COI mirror vs f64 reference relative error {f32_rel_err:.2e} exceeded 1e-4"
    );
}

/// Mechanic 6 (A2.6): Structured policy expenses (per-policy, per-$1K unit, % of premium load)
/// and crediting spread / guaranteed rate floor.
///
/// Verifies that:
/// - Per-policy flat fee, per-$1K face unit fee, and % of premium load reduce AV and
///   surrender outflows identically to `FlexibleProductEngine` within 1e-3 relative.
/// - Crediting spread (`raw - spread`) and guaranteed rate floor (`max(net, guaranteed)`)
///   match `FlexibleProductEngine` in both floor-binding (low rate) and spread-only
///   (high rate) regimes within 1e-3 relative.
/// - The IR-generated `f32` shader mirror agrees with `f64` within 1e-4 relative.
#[test]
fn mechanic_6_expenses_and_crediting_floor_parity() {
    let annual_q = 0.0; // isolate expenses & crediting
    let annual_w = 0.08;
    let annual_cr = 0.04;
    let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;
    let months: u32 = 60;

    let (mort_set, mort_gpu) = flat_mortality(annual_q);
    let (lapse_table, lapse_gpu) = flat_lapse(annual_w, 10);

    // Subtest A: Structured expenses (per-policy $15/mo, per-$1K $0.10/mo, 6% premium load)
    // Uses unmodified standard_ul_cycle() (BOP lapse before premium/expenses/interest).
    let engine = FlexibleProductEngine::new();
    let mut base_product =
        UniversalLifeProduct::new("UL_EXP_PARITY", 40, 200_000.0, 3_600.0).with_premium_mode(12);
    base_product = base_product.with_expense_charges(ExpenseCharges {
        premium_load_percent: 0.0,
        per_policy_monthly: 0.0,
        per_unit_monthly: 0.0,
    });
    let exp_product = base_product.clone().with_expense_charges(ExpenseCharges {
        premium_load_percent: 0.06,
        per_policy_monthly: 15.0,
        per_unit_monthly: 0.10, // $20/mo on $200K face
    });

    let assumptions = FlexibleAssumptions::new(&mort_set, annual_cr)
        .with_lapse(&lapse_table)
        .with_max_months(months);

    let proj_no_exp = engine.project_ul(&base_product, &assumptions, 0.0).unwrap();
    let proj_exp = engine.project_ul(&exp_product, &assumptions, 0.0).unwrap();

    let eng_surr_no_exp: f64 = proj_no_exp
        .periods
        .iter()
        .map(|p| p.surrender_benefits)
        .sum();
    let eng_surr_exp: f64 = proj_exp.periods.iter().map(|p| p.surrender_benefits).sum();
    assert!(
        eng_surr_exp < eng_surr_no_exp,
        "engine structured expenses must strictly reduce surrender outflows"
    );

    let base_gpu = GpuPolicyInput {
        account_value: 0.0,
        face_amount: 200_000.0,
        premium_monthly: 300.0,
        attained_age_months: 40 * 12,
        remaining_months: months + 12,
        policy_month: 0,
        weight: 1.0,
        ..Default::default()
    };
    let exp_gpu = GpuPolicyInput {
        expense_per_policy_monthly: 15.0,
        expense_per_unit_monthly: 0.10,
        premium_load_pct: 0.06,
        ..base_gpu
    };
    let credited_rates = vec![monthly_cr as f32; months as usize];
    let params = PairProjectionParams {
        mortality_table: &mort_gpu,
        aux: AuxTableRefs {
            lapse_table: &lapse_gpu,
            ..Default::default()
        },
        ..Default::default()
    };

    let ncf_no_exp = project_pair_ncf_f64(&base_gpu, &credited_rates, &params);
    let ncf_exp = project_pair_ncf_f64(&exp_gpu, &credited_rates, &params);
    let ncf_exp_f32 = project_pair_ncf_f32_shader_mirror(&exp_gpu, &credited_rates, &params);

    assert!(
        ncf_exp.gross_benefits < ncf_no_exp.gross_benefits,
        "kernel structured expenses must strictly reduce surrender outflows"
    );
    let rel_exp = (ncf_exp.gross_benefits - eng_surr_exp).abs() / eng_surr_exp;
    assert!(
        rel_exp < 1e-3,
        "Structured expenses kernel ({:.4}) vs engine ({:.4}); rel_err={rel_exp:.2e}",
        ncf_exp.gross_benefits,
        eng_surr_exp
    );

    // Subtest B: Crediting spread & guaranteed rate floor
    // Floor-binding regime: raw 1.5%/yr - 0.5%/yr spread < 3.0%/yr floor => credits 3.0%/yr
    let monthly_floor = (1.03_f64).powf(1.0 / 12.0) - 1.0;
    let monthly_low_raw = (1.015_f64).powf(1.0 / 12.0) - 1.0;
    let monthly_spread_low = 0.005 / 12.0;

    let floor_assumptions = FlexibleAssumptions::new(&mort_set, 0.03)
        .with_lapse(&lapse_table)
        .with_max_months(months);
    let proj_floor = engine
        .project_ul(&base_product, &floor_assumptions, 20_000.0)
        .unwrap();
    let eng_surr_floor: f64 = proj_floor
        .periods
        .iter()
        .map(|p| p.surrender_benefits)
        .sum();

    let floor_gpu = GpuPolicyInput {
        account_value: 20_000.0,
        guaranteed_rate_monthly: monthly_floor as f32,
        crediting_spread_monthly: monthly_spread_low as f32,
        ..base_gpu
    };
    let low_rates = vec![monthly_low_raw as f32; months as usize];
    let ncf_floor = project_pair_ncf_f64(&floor_gpu, &low_rates, &params);
    let rel_floor = (ncf_floor.gross_benefits - eng_surr_floor).abs() / eng_surr_floor;
    assert!(
        rel_floor < 1e-3,
        "Crediting floor kernel ({:.4}) vs engine @3% ({:.4}); rel_err={rel_floor:.2e}",
        ncf_floor.gross_benefits,
        eng_surr_floor
    );

    // Spread-only regime (above floor): raw rate chosen so raw - spread = monthly(5%), above 3% floor
    let monthly_5pct = (1.05_f64).powf(1.0 / 12.0) - 1.0;
    let monthly_spread_hi = 0.001_f64;
    let monthly_high_raw = monthly_5pct + monthly_spread_hi;

    let spread_assumptions = FlexibleAssumptions::new(&mort_set, 0.05)
        .with_lapse(&lapse_table)
        .with_max_months(months);
    let proj_spread = engine
        .project_ul(&base_product, &spread_assumptions, 20_000.0)
        .unwrap();
    let eng_surr_spread: f64 = proj_spread
        .periods
        .iter()
        .map(|p| p.surrender_benefits)
        .sum();

    let spread_gpu = GpuPolicyInput {
        account_value: 20_000.0,
        guaranteed_rate_monthly: monthly_floor as f32,
        crediting_spread_monthly: monthly_spread_hi as f32,
        ..base_gpu
    };
    let high_rates = vec![monthly_high_raw as f32; months as usize];
    let ncf_spread = project_pair_ncf_f64(&spread_gpu, &high_rates, &params);
    let ncf_spread_f32 = project_pair_ncf_f32_shader_mirror(&spread_gpu, &high_rates, &params);
    let rel_spread = (ncf_spread.gross_benefits - eng_surr_spread).abs() / eng_surr_spread;
    assert!(
        rel_spread < 1e-3,
        "Crediting spread kernel ({:.4}) vs engine @5% ({:.4}); rel_err={rel_spread:.2e}",
        ncf_spread.gross_benefits,
        eng_surr_spread
    );
    assert_monthly_ncf_parity(
        "Mechanic 6 (structured expenses)",
        &ncf_exp.ncf,
        &proj_exp.periods,
        1e-2,
        1e-3,
    );
    assert_monthly_ncf_parity(
        "Mechanic 6 (crediting floor)",
        &ncf_floor.ncf,
        &proj_floor.periods,
        1e-2,
        1e-3,
    );
    assert_monthly_ncf_parity(
        "Mechanic 6 (crediting spread)",
        &ncf_spread.ncf,
        &proj_spread.periods,
        1e-2,
        1e-3,
    );

    // f32 mirror agrees with f64 reference within 1e-4 relative
    let f32_exp_err = ((ncf_exp_f32.gross_benefits as f64) - ncf_exp.gross_benefits).abs()
        / ncf_exp.gross_benefits.max(1.0);
    let f32_spread_err = ((ncf_spread_f32.gross_benefits as f64) - ncf_spread.gross_benefits).abs()
        / ncf_spread.gross_benefits.max(1.0);
    assert!(f32_exp_err < 1e-4, "Expenses f32 err {f32_exp_err:.2e}");
    assert!(f32_spread_err < 1e-4, "Spread f32 err {f32_spread_err:.2e}");
}

/// Active NLG shadow account must suppress voluntary lapses in the kernel,
/// matching `FlexibleProductEngine::step_apply_lapse` (`if state.nlg_active { 0.0 }`).
#[test]
fn active_nlg_suppresses_voluntary_lapses_in_kernel() {
    let months = 36u32;
    let (_mort_set, mort_gpu) = flat_mortality(0.0);
    let (_lapse_table, lapse_gpu) = flat_lapse(0.15, 10);
    let credited_rates = vec![0.003_f32; months as usize];
    let params = PairProjectionParams {
        mortality_table: &mort_gpu,
        aux: AuxTableRefs {
            lapse_table: &lapse_gpu,
            ..Default::default()
        },
        ..Default::default()
    };

    let without_nlg = GpuPolicyInput {
        account_value: 20_000.0,
        face_amount: 100_000.0,
        premium_monthly: 200.0,
        attained_age_months: 45 * 12,
        remaining_months: 240,
        policy_month: 0,
        weight: 1.0,
        has_nlg: 0,
        shadow_av: 0.0,
        ..Default::default()
    };
    let with_active_nlg = GpuPolicyInput {
        has_nlg: 1,
        shadow_av: 25_000.0,
        shadow_rate_monthly: 0.003,
        ..without_nlg
    };

    let res_no_nlg = project_pair_ncf_f64(&without_nlg, &credited_rates, &params);
    let res_nlg = project_pair_ncf_f64(&with_active_nlg, &credited_rates, &params);

    assert!(
        res_no_nlg.gross_benefits > 1_000.0,
        "without NLG, 15% annual lapse must produce substantial surrender payouts"
    );
    assert_eq!(
        res_nlg.gross_benefits, 0.0,
        "with active NLG (shadow_av > 0) and zero mortality, voluntary lapses must be suppressed"
    );
    for (m, &ncf) in res_nlg.ncf[..months as usize].iter().enumerate() {
        assert!(
            (ncf - 200.0).abs() < 1e-9,
            "month {m}: full $200 premium must be collected with zero lapse decrement"
        );
    }
}

/// Engine-vs-kernel parity for `MultiplyBaseRate` NAAR-banded COI across
/// breakpoints and mid-projection band transitions.
#[test]
fn parity_multiply_base_rate_banded_coi() {
    use flexible_engine::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec};

    let months = 60u32;
    let annual_q = 0.004;
    let annual_w = 0.03;
    let annual_cr = 0.045;
    let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;

    let (mort_set, mort_gpu) = flat_mortality(annual_q);
    let (lapse_table, lapse_gpu) = flat_lapse(annual_w, 10);

    let mut product = UniversalLifeProduct::new("BANDED_PARITY", 38, 120_000.0, 4_800.0);
    product.maturity_age = 121;
    product.guaranteed_rate_monthly = 0.0;
    product.banded_coi = Some(BandedCoiSpec {
        bands: vec![
            BandedCoiBand {
                upper_naar: Some(100_000.0),
                rate_multiplier: 1.0,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
            BandedCoiBand {
                upper_naar: Some(300_000.0),
                rate_multiplier: 0.90,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
            BandedCoiBand {
                upper_naar: None,
                rate_multiplier: 0.80,
                rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
            },
        ],
    });
    let banded_gpu = vec![100_000.0_f32, 1.0, 300_000.0, 0.90, 0.0, 0.80];

    let engine = FlexibleProductEngine::new();
    let assumptions = FlexibleAssumptions::new(&mort_set, annual_cr)
        .with_lapse(&lapse_table)
        .with_max_months(months);
    let proj = engine.project_ul(&product, &assumptions, 15_000.0).unwrap();

    let gpu_policy = GpuPolicyInput {
        account_value: 15_000.0,
        face_amount: 120_000.0,
        premium_monthly: 400.0,
        attained_age_months: 38 * 12,
        remaining_months: (121 - 38) * 12,
        policy_month: 0,
        weight: 1.0,
        ..Default::default()
    };
    let credited_rates = vec![monthly_cr as f32; months as usize];
    let params = PairProjectionParams {
        mortality_table: &mort_gpu,
        aux: AuxTableRefs {
            lapse_table: &lapse_gpu,
            banded_coi_table: &banded_gpu,
            ..Default::default()
        },
        ..Default::default()
    };

    let kernel_f64 = project_pair_ncf_f64(&gpu_policy, &credited_rates, &params);
    let kernel_f32 = project_pair_ncf_f32_shader_mirror(&gpu_policy, &credited_rates, &params);
    assert_monthly_ncf_parity(
        "MultiplyBaseRate banded COI",
        &kernel_f64.ncf,
        &proj.periods,
        1e-2,
        1e-3,
    );
    let f32_rel = ((kernel_f32.gross_benefits as f64) - kernel_f64.gross_benefits).abs()
        / kernel_f64.gross_benefits.max(1.0);
    assert!(
        f32_rel < 1e-4,
        "banded COI f32 mirror rel_err={f32_rel:.2e} exceeded 1e-4"
    );
}

/// Engine-vs-kernel parity for `PremiumFunding` enhanced NLG (`gul_lifetime` /
/// `ulsg_reserve_demo` mechanics): schedule pass vs fail, permanent vs catch-up
/// eligibility, `PremiumDate` vs `Monthly` test frequency, and guarantee expiry.
#[test]
fn premium_funding_nlg_parity() {
    use actuarial_math::common::rate_table::RateTableBuilder;
    use flexible_engine::nlg::{NlgType, NoLapseGuaranteeSpec};
    use flexible_engine::product_config::NlgTestFrequency;

    let months = 48u32;
    let annual_q = 0.005;
    let annual_w = 0.10;
    let annual_cr = 0.04;
    let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;

    let (mort_set, mort_gpu) = flat_mortality(annual_q);
    let (lapse_table, lapse_gpu) = flat_lapse(annual_w, 10);

    // Cumulative required funding threshold by year: $200 in yr 1, $2,600 in yr 2, etc.
    let mut nlg_rates = Vec::with_capacity(66 * 50);
    for _age in 20..=85 {
        for yr in 1..=50 {
            let threshold = 200.0 + 2_400.0 * (yr - 1) as f64;
            nlg_rates.push(threshold);
        }
    }
    let nlg_schedule = RateTableBuilder::new("pf_nlg_test")
        .add_dimension("issue_age", 20, 85)
        .add_dimension("policy_year", 1, 50)
        .build(nlg_rates)
        .unwrap();
    let nlg_schedule_gpu: Vec<f32> = (1..=50)
        .map(|yr| 200.0 + 2_400.0 * (yr - 1) as f32)
        .collect();

    let engine = FlexibleProductEngine::new();
    let assumptions = FlexibleAssumptions::new(&mort_set, annual_cr)
        .with_lapse(&lapse_table)
        .with_nlg_schedule(&nlg_schedule)
        .with_max_months(months);

    for (label, test_freq, catch_up, guarantee_months, annual_prem, start_av) in [
        // Adequately funded: $3,000/yr passes $2,400*yr threshold, protects negative AV
        (
            "funded_protected",
            NlgTestFrequency::PremiumDate,
            false,
            None,
            3_000.0,
            50.0,
        ),
        // Underfunded: $1,800/yr fails threshold on PremiumDate -> NLG shuts off & policy lapses
        (
            "underfunded_lapses",
            NlgTestFrequency::PremiumDate,
            false,
            None,
            1_800.0,
            2_000.0,
        ),
        // Guarantee expires at month 24 -> policy resumes regular lapses in months 25..48
        (
            "expiry_24m",
            NlgTestFrequency::Monthly,
            true,
            Some(24),
            3_000.0,
            5_000.0,
        ),
    ] {
        let mut product = UniversalLifeProduct::new("PF_NLG", 45, 250_000.0, annual_prem);
        product.maturity_age = 121;
        product.guaranteed_rate_monthly = 0.0;
        product.expense_charges = ExpenseCharges {
            premium_load_percent: 0.0,
            per_policy_monthly: 0.0,
            per_unit_monthly: 0.0,
        };
        let rate_m = 1.03_f64.powf(1.0 / 12.0) - 1.0;
        product.nlg = Some(NoLapseGuaranteeSpec {
            nlg_type: NlgType::PremiumFunding,
            enabled: true,
            shadow_accounts: Vec::new(),
            guarantee_months,
            test_frequency: test_freq,
            catch_up_allowed: catch_up,
            accumulate_with_interest: true,
            accumulation_rate_monthly: rate_m,
            schedule_table_name: "pf_nlg_test".to_string(),
            cg_buckets: None,
        });
        let prem_idx = product
            .cycle_steps
            .iter()
            .position(|s| *s == CycleStep::ApplyPremium)
            .unwrap();
        product
            .cycle_steps
            .insert(prem_idx + 1, CycleStep::EvaluateNoLapseGuarantee);

        let eng_proj = engine.project_ul(&product, &assumptions, start_av).unwrap();

        let rate_m = rate_m as f32;
        let flags = 1u32
            | (if catch_up { 4 } else { 0 })
            | (if matches!(test_freq, NlgTestFrequency::PremiumDate) {
                8
            } else {
                0
            });
        let gpu_policy = GpuPolicyInput {
            account_value: start_av as f32,
            face_amount: 250_000.0,
            premium_monthly: (annual_prem / 12.0) as f32,
            attained_age_months: 45 * 12,
            remaining_months: (121 - 45) * 12,
            policy_month: 0,
            weight: 1.0,
            has_nlg: 2,
            // PolicyState::from_ul_product seeds nlg_accumulated_value = initial_premium (start_av)
            nlg_accum_value: start_av as f32,
            nlg_accum_rate_monthly: rate_m,
            nlg_guarantee_months: guarantee_months.unwrap_or(0),
            nlg_flags: flags,
            ..Default::default()
        };
        let credited_rates = vec![monthly_cr as f32; months as usize];
        let params = PairProjectionParams {
            mortality_table: &mort_gpu,
            aux: AuxTableRefs {
                lapse_table: &lapse_gpu,
                nlg_schedule_table: &nlg_schedule_gpu,
                ..Default::default()
            },
            ..Default::default()
        };

        let kernel_f64 = project_pair_ncf_f64(&gpu_policy, &credited_rates, &params);
        let kernel_f32 = project_pair_ncf_f32_shader_mirror(&gpu_policy, &credited_rates, &params);
        assert_eq!(kernel_f64.ncf.len(), eng_proj.periods.len(), "{label}");
        assert_monthly_ncf_parity(label, &kernel_f64.ncf, &eng_proj.periods, 1e-2, 1e-3);
        let f32_rel = ((kernel_f32.gross_benefits as f64) - kernel_f64.gross_benefits).abs()
            / kernel_f64.gross_benefits.max(1.0);
        assert!(
            f32_rel < 1e-4,
            "{label}: f32 mirror rel_err={f32_rel:.2e} exceeded 1e-4"
        );
    }
}

/// Engine-vs-kernel parity for `MaintainPolicyLoan` under both `Advance` and
/// `Arrears` conventions: two-pool crediting differential, anniversary
/// capitalization under `Arrears`, target utilization resets, and notice-test
/// overloan surrender before mortality.
#[test]
fn policy_loan_advance_and_arrears_parity() {
    use flexible_engine::loans::PolicyLoanSpec;
    use flexible_engine::product_config::LoanInterestConvention;

    let months = 48u32;
    let annual_q = 0.004;
    let annual_w = 0.05;
    let annual_cr = 0.05;
    let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;
    let loan_int_m = 1.06_f64.powf(1.0 / 12.0) - 1.0;
    let loan_cred_m = 1.035_f64.powf(1.0 / 12.0) - 1.0;

    let (mort_set, mort_gpu) = flat_mortality(annual_q);
    let (lapse_table, lapse_gpu) = flat_lapse(annual_w, 10);
    let engine = FlexibleProductEngine::new();

    for (label, conv, util_rate, start_av, prem) in [
        (
            "arrears_unloaned",
            LoanInterestConvention::Arrears,
            0.0,
            20_000.0,
            2_400.0,
        ),
        (
            "arrears_util_reset",
            LoanInterestConvention::Arrears,
            0.35,
            20_000.0,
            2_400.0,
        ),
        (
            "advance_util_reset",
            LoanInterestConvention::Advance,
            0.35,
            20_000.0,
            2_400.0,
        ),
        (
            "arrears_overloan",
            LoanInterestConvention::Arrears,
            1.05,
            10_000.0,
            0.0,
        ),
        (
            "advance_overloan",
            LoanInterestConvention::Advance,
            1.05,
            10_000.0,
            0.0,
        ),
    ] {
        let mut product = UniversalLifeProduct::new("LOAN_PARITY", 40, 150_000.0, prem);
        product.maturity_age = 121;
        product.guaranteed_rate_monthly = 0.0;
        product.expense_charges = ExpenseCharges {
            premium_load_percent: 0.0,
            per_policy_monthly: 0.0,
            per_unit_monthly: 0.0,
        };
        product.loan_spec = Some(PolicyLoanSpec {
            loan_interest_rate_monthly: loan_int_m,
            loan_credited_rate_monthly: loan_cred_m,
            interest_convention: conv,
            preferred_loan_after_year: 0,
            preferred_interest_rate_monthly: 0.0,
            preferred_credited_rate_monthly: 0.0,
        });
        let credit_idx = product
            .cycle_steps
            .iter()
            .position(|s| *s == CycleStep::CreditInterest)
            .unwrap();
        product
            .cycle_steps
            .insert(credit_idx + 1, CycleStep::MaintainPolicyLoan);

        let assumptions = FlexibleAssumptions::new(&mort_set, annual_cr)
            .with_lapse(&lapse_table)
            .with_loan_utilization_rate(util_rate)
            .with_max_months(months);
        let eng_proj = engine.project_ul(&product, &assumptions, start_av).unwrap();

        let gpu_policy = GpuPolicyInput {
            account_value: start_av as f32,
            face_amount: 150_000.0,
            premium_monthly: (prem / 12.0) as f32,
            attained_age_months: 40 * 12,
            remaining_months: (121 - 40) * 12,
            policy_month: 0,
            weight: 1.0,
            loan_balance: 0.0,
            loan_accrued_interest: 0.0,
            loaned_av: 0.0,
            loan_rate_monthly: loan_int_m as f32,
            loan_credited_rate_monthly: loan_cred_m as f32,
            loan_mode: match conv {
                LoanInterestConvention::Advance => 1,
                LoanInterestConvention::Arrears => 2,
            },
            loan_utilization_rate: util_rate as f32,
            ..Default::default()
        };
        let credited_rates = vec![monthly_cr as f32; months as usize];
        let params = PairProjectionParams {
            mortality_table: &mort_gpu,
            aux: AuxTableRefs {
                lapse_table: &lapse_gpu,
                ..Default::default()
            },
            ..Default::default()
        };

        let kernel_f64 = project_pair_ncf_f64(&gpu_policy, &credited_rates, &params);
        let kernel_f32 = project_pair_ncf_f32_shader_mirror(&gpu_policy, &credited_rates, &params);
        assert_eq!(kernel_f64.ncf.len(), eng_proj.periods.len(), "{label}");
        for (m, (&k_ncf, p)) in kernel_f64
            .ncf
            .iter()
            .zip(eng_proj.periods.iter())
            .enumerate()
        {
            let e_ncf = p.premium + p.loan_repaid
                - (p.death_claims - p.loan_released_at_death)
                - (p.surrender_benefits - p.loan_released_at_surrender)
                - (p.maturity_benefit - p.loan_released_at_maturity)
                - p.loan_loss
                - p.loan_advanced;
            let diff = (k_ncf - e_ncf).abs();
            let tol = 1e-2_f64.max(1e-3 * e_ncf.abs());
            assert!(
                diff <= tol,
                "{label} month {m}: kernel NCF ({k_ncf:.6}) vs engine NCF ({e_ncf:.6}), diff={diff:.6}"
            );
        }
        let f32_rel = ((kernel_f32.gross_benefits as f64) - kernel_f64.gross_benefits).abs()
            / kernel_f64.gross_benefits.max(1.0);
        assert!(
            f32_rel < 1e-4,
            "{label}: f32 mirror rel_err={f32_rel:.2e} exceeded 1e-4"
        );
    }
}

/// Engine-vs-kernel parity for in-force loaned policies starting mid-year
/// (`policy_month = 7`, crossing anniversary capitalization at `dur_month == 12`)
/// with non-zero initial `loan_balance`, `loaned_av`, and `accrued_interest`
/// across both `Advance` and `Arrears` conventions and passive/repay/advance paths.
#[test]
fn policy_loan_in_force_with_accrued_interest_parity() {
    use flexible_engine::loans::{LoanState, PolicyLoanSpec};
    use flexible_engine::product_config::LoanInterestConvention;

    let months = 36u32;
    let annual_q = 0.004;
    let annual_w = 0.05;
    let annual_cr = 0.05;
    let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;
    let loan_int_m = 1.06_f64.powf(1.0 / 12.0) - 1.0;
    let loan_cred_m = 1.035_f64.powf(1.0 / 12.0) - 1.0;

    let (mort_set, mort_gpu) = flat_mortality(annual_q);
    let (lapse_table, lapse_gpu) = flat_lapse(annual_w, 10);
    let engine = FlexibleProductEngine::new();

    for (label, conv, util_rate, start_av, loan_bal, accrued_int) in [
        (
            "inforce_arrears_passive",
            LoanInterestConvention::Arrears,
            0.0,
            24_000.0,
            6_000.0,
            180.0,
        ),
        (
            "inforce_arrears_repay",
            LoanInterestConvention::Arrears,
            0.15,
            24_000.0,
            6_000.0,
            180.0,
        ),
        (
            "inforce_arrears_advance_more",
            LoanInterestConvention::Arrears,
            0.45,
            24_000.0,
            6_000.0,
            180.0,
        ),
        (
            "inforce_advance_passive",
            LoanInterestConvention::Advance,
            0.0,
            24_000.0,
            6_000.0,
            0.0,
        ),
        (
            "inforce_advance_repay",
            LoanInterestConvention::Advance,
            0.15,
            24_000.0,
            6_000.0,
            0.0,
        ),
    ] {
        let mut product = UniversalLifeProduct::new("INFORCE_LOAN_PARITY", 40, 150_000.0, 2_400.0);
        product.maturity_age = 121;
        product.guaranteed_rate_monthly = 0.0;
        product.expense_charges = ExpenseCharges {
            premium_load_percent: 0.0,
            per_policy_monthly: 0.0,
            per_unit_monthly: 0.0,
        };
        product.loan_spec = Some(PolicyLoanSpec {
            loan_interest_rate_monthly: loan_int_m,
            loan_credited_rate_monthly: loan_cred_m,
            interest_convention: conv,
            preferred_loan_after_year: 0,
            preferred_interest_rate_monthly: 0.0,
            preferred_credited_rate_monthly: 0.0,
        });
        let credit_idx = product
            .cycle_steps
            .iter()
            .position(|s| *s == CycleStep::CreditInterest)
            .unwrap();
        product
            .cycle_steps
            .insert(credit_idx + 1, CycleStep::MaintainPolicyLoan);

        let mut state = flexible_engine::PolicyState::from_ul_product(&product, start_av);
        state.policy_month = 7;
        state.attained_age_months = 40 * 12 + 6;
        state.loan_state = Some(LoanState {
            loan_balance: loan_bal,
            loaned_av: loan_bal,
            accrued_interest: accrued_int,
            overloan: false,
        });

        let assumptions = FlexibleAssumptions::new(&mort_set, annual_cr)
            .with_lapse(&lapse_table)
            .with_loan_utilization_rate(util_rate)
            .with_max_months(months);
        let (eng_periods, _) = engine
            .project_reprojected_path_to(&state, &product, &assumptions, 200.0, 1, months, None)
            .unwrap();

        let gpu_policy = GpuPolicyInput {
            account_value: start_av as f32,
            face_amount: 150_000.0,
            premium_monthly: 200.0,
            attained_age_months: 40 * 12 + 6,
            remaining_months: (121 - 40) * 12 - 6,
            policy_month: state.policy_month.saturating_sub(1),
            weight: 1.0,
            loan_balance: loan_bal as f32,
            loan_accrued_interest: accrued_int as f32,
            loaned_av: loan_bal as f32,
            loan_rate_monthly: loan_int_m as f32,
            loan_credited_rate_monthly: loan_cred_m as f32,
            loan_mode: match conv {
                LoanInterestConvention::Advance => 1,
                LoanInterestConvention::Arrears => 2,
            },
            loan_utilization_rate: util_rate as f32,
            ..Default::default()
        };
        let credited_rates = vec![monthly_cr as f32; months as usize];
        let params = PairProjectionParams {
            mortality_table: &mort_gpu,
            aux: AuxTableRefs {
                lapse_table: &lapse_gpu,
                ..Default::default()
            },
            ..Default::default()
        };

        let kernel_f64 = project_pair_ncf_f64(&gpu_policy, &credited_rates, &params);
        let kernel_f32 = project_pair_ncf_f32_shader_mirror(&gpu_policy, &credited_rates, &params);
        assert_eq!(kernel_f64.ncf.len(), eng_periods.len(), "{label}");
        for (m, (&k_ncf, p)) in kernel_f64.ncf.iter().zip(eng_periods.iter()).enumerate() {
            let e_ncf = p.premium + p.loan_repaid
                - (p.death_claims - p.loan_released_at_death)
                - (p.surrender_benefits - p.loan_released_at_surrender)
                - (p.maturity_benefit - p.loan_released_at_maturity)
                - p.loan_loss
                - p.loan_advanced;
            let diff = (k_ncf - e_ncf).abs();
            let tol = 1e-2_f64.max(1e-3 * e_ncf.abs());
            assert!(
                diff <= tol,
                "{label} month {m}: kernel NCF ({k_ncf:.6}) vs engine NCF ({e_ncf:.6}), diff={diff:.6}"
            );
        }
        let f32_rel = ((kernel_f32.gross_benefits as f64) - kernel_f64.gross_benefits).abs()
            / kernel_f64.gross_benefits.max(1.0);
        assert!(
            f32_rel < 1e-4,
            "{label}: f32 mirror rel_err={f32_rel:.2e} exceeded 1e-4"
        );
    }
}

/// Helper verifying all 4 mandatory fidelity invariants for one [`MechanicId`]:
/// 1. Month-by-month `f64` canonical kernel (`&UlPolicyInputF64`) vs `FlexibleProductEngine` parity,
/// 2. `f32` shader mirror (`&GpuPolicyInput`) vs `f64` canonical kernel precision bound,
/// 3. Mechanic-binding sensitivity (`active` vs `baseline` genuinely changes cash flows or survival),
/// 4. Month-by-month `f32`/`f64` finiteness soundness and static `UlFinitenessContract` validation.
#[allow(clippy::too_many_arguments)]
fn assert_mechanic_fidelity_invariants(
    mechanic: MechanicId,
    baseline_input: &UlPolicyInputF64,
    active_input: &UlPolicyInputF64,
    credited_rates: &[f32],
    baseline_params: &PairProjectionParams<'_>,
    active_params: &PairProjectionParams<'_>,
    engine_periods: &[flexible_engine::MonthlyPeriod],
    max_months: u32,
) {
    let kernel_f64 = project_pair_ncf_f64(active_input, credited_rates, active_params);
    assert!(
        kernel_f64.ncf.len() <= max_months as usize,
        "{mechanic:?}: emitted {} months exceeding max_months={max_months}",
        kernel_f64.ncf.len()
    );
    let baseline_f64 = project_pair_ncf_f64(baseline_input, credited_rates, baseline_params);
    let active_gpu = active_input.to_gpu_f32();
    let kernel_f32 = project_pair_ncf_f32_shader_mirror(&active_gpu, credited_rates, active_params);

    // 1. Month-by-month f64 canonical kernel vs FlexibleProductEngine parity.
    assert_eq!(
        kernel_f64.ncf.len(),
        engine_periods.len(),
        "{mechanic:?}: month count mismatch (kernel={}, engine={})",
        kernel_f64.ncf.len(),
        engine_periods.len()
    );
    for (m, (&k_ncf, p)) in kernel_f64.ncf.iter().zip(engine_periods.iter()).enumerate() {
        let e_ncf = p.premium + p.loan_repaid
            - (p.death_claims - p.loan_released_at_death)
            - (p.surrender_benefits - p.loan_released_at_surrender)
            - (p.maturity_benefit - p.loan_released_at_maturity)
            - p.loan_loss
            - p.loan_advanced;
        let diff = (k_ncf - e_ncf).abs();
        let tol = 1e-2_f64.max(1e-3 * e_ncf.abs());
        assert!(
            diff <= tol,
            "{mechanic:?} month {m}: kernel f64 NCF ({k_ncf:.6}) vs engine NCF ({e_ncf:.6}), \
             diff={diff:.6} > tol={tol:.6}"
        );
    }

    // 2. f32 shader mirror vs f64 canonical precision bound.
    let f32_ben_rel = ((kernel_f32.gross_benefits as f64) - kernel_f64.gross_benefits).abs()
        / kernel_f64.gross_benefits.max(1.0);
    assert!(
        f32_ben_rel < 1e-4,
        "{mechanic:?}: f32 mirror gross_benefits rel_err={f32_ben_rel:.2e} exceeded 1e-4"
    );
    assert_eq!(kernel_f32.ncf.len(), kernel_f64.ncf.len());
    let f64_l1: f64 = kernel_f64.ncf.iter().map(|v| v.abs()).sum();
    let f32_l1_diff: f64 = kernel_f32
        .ncf
        .iter()
        .zip(kernel_f64.ncf.iter())
        .map(|(&a, &b)| (a as f64 - b).abs())
        .sum();
    assert!(
        f32_l1_diff / f64_l1.max(1.0) < 1e-3,
        "{mechanic:?}: f32 mirror L1 NCF drift {:.2e} exceeded 1e-3",
        f32_l1_diff / f64_l1.max(1.0)
    );

    // 3. Mechanic-binding sensitivity (active must differ from baseline).
    let len_differs = kernel_f64.ncf.len() != baseline_f64.ncf.len();
    let max_ncf_delta = kernel_f64
        .ncf
        .iter()
        .zip(baseline_f64.ncf.iter())
        .map(|(&a, &b)| (a - b).abs())
        .fold(0.0_f64, f64::max);
    assert!(
        len_differs || max_ncf_delta > 1e-3,
        "{mechanic:?}: test fixture is not binding (baseline and active NCF are identical)"
    );

    // 4. Month-by-month f32 & f64 finiteness soundness: every emitted cash flow
    //    must stay finite (no NaN/Inf) and the mechanic's IR finiteness contract
    //    must pass static validation.
    let mech_spec = actuarial_math::gpu::mechanics::ul_mechanics()
        .into_iter()
        .find(|m| m.id == mechanic)
        .unwrap_or_else(|| panic!("{mechanic:?} missing from ul_mechanics()"));
    actuarial_math::gpu::validate_mechanic_finiteness(&mech_spec)
        .unwrap_or_else(|e| panic!("{mechanic:?} finiteness contract invalid: {e}"));
    assert!(
        kernel_f64.ncf.iter().all(|v| v.is_finite()),
        "{mechanic:?}: non-finite f64 NCF emitted"
    );
    assert!(
        kernel_f32.ncf.iter().all(|v| v.is_finite()),
        "{mechanic:?}: non-finite f32 NCF emitted"
    );
}

/// Phase 3 Fidelity Coverage Gate: queries [`KernelRegistry`] for every
/// mechanic registered on `KernelId::UlStandard` and exhaustively enforces
/// canonical `f64` parity, `f32` mirror precision, binding sensitivity,
/// allow-list coupling (`required_gpu_mechanics`), and overflow soundness.
///
/// Adding any new [`MechanicId`] fails to compile this exhaustive match until
/// its full 4-part fidelity + overflow soundness proof is added.
#[test]
fn every_registered_ul_mechanic_has_parity_and_overflow_coverage() {
    use flexible_engine::PolicyOverrides;
    use flexible_engine::charges::{BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec};
    use flexible_engine::nlg::{BasicNoLapseGuaranteeSpec, ShadowAccountState};
    use flexible_engine::product_config::NlgTestFrequency;

    let desc = KernelRegistry::get(KernelId::UlStandard);
    let engine = FlexibleProductEngine::new();
    let months = 36u32;
    let annual_cr = 0.045;
    let monthly_cr = (1.0_f64 + annual_cr).powf(1.0 / 12.0) - 1.0;
    let rates = vec![monthly_cr as f32; months as usize];
    let (mort_set, mort_gpu) = flat_mortality(0.004);
    let (lapse_table, lapse_gpu) = flat_lapse(0.05, 10);

    let zero_exp = ExpenseCharges {
        premium_load_percent: 0.0,
        per_policy_monthly: 0.0,
        per_unit_monthly: 0.0,
    };

    let mut covered = std::collections::HashSet::new();
    for &mechanic in desc.supported_mechanics {
        assert!(
            covered.insert(mechanic),
            "duplicate MechanicId::{mechanic:?} in KernelRegistry"
        );
        match mechanic {
            MechanicId::CoreAccountValue => {
                let mut prod = UniversalLifeProduct::new("COV_CORE", 40, 100_000.0, 2_400.0)
                    .with_corridor_factor(1.0)
                    .with_guaranteed_rate(0.0);
                prod.expense_charges = zero_exp.clone();
                assert_eq!(prod.gpu_kernel_unsupported_reason(), None);
                assert!(prod.required_gpu_mechanics().unwrap().contains(&mechanic));

                let assump = FlexibleAssumptions::new(&mort_set, annual_cr)
                    .with_lapse(&lapse_table)
                    .with_max_months(months);
                let proj = engine.project_ul(&prod, &assump, 15_000.0).unwrap();
                let active = UlPolicyInputF64 {
                    account_value: 15_000.0,
                    face_amount: 100_000.0,
                    premium_monthly: 200.0,
                    attained_age_months: 40 * 12,
                    remaining_months: (121 - 40) * 12,
                    policy_month: 0,
                    weight: 1.0,
                    ..Default::default()
                };
                let baseline = UlPolicyInputF64 {
                    account_value: 1_000.0,
                    ..active
                };
                let params = PairProjectionParams {
                    mortality_table: &mort_gpu,
                    aux: AuxTableRefs {
                        lapse_table: &lapse_gpu,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                assert_mechanic_fidelity_invariants(
                    mechanic,
                    &baseline,
                    &active,
                    &rates,
                    &params,
                    &params,
                    &proj.periods,
                    months,
                );
            }
            MechanicId::ModalPremium => {
                let mut prod = UniversalLifeProduct::new("COV_MODAL", 40, 100_000.0, 2_400.0)
                    .with_premium_mode(1)
                    .with_corridor_factor(1.0)
                    .with_guaranteed_rate(0.0);
                prod.expense_charges = zero_exp.clone();
                assert_eq!(prod.gpu_kernel_unsupported_reason(), None);
                assert!(prod.required_gpu_mechanics().unwrap().contains(&mechanic));

                let assump = FlexibleAssumptions::new(&mort_set, annual_cr)
                    .with_lapse(&lapse_table)
                    .with_max_months(months);
                let proj = engine.project_ul(&prod, &assump, 10_000.0).unwrap();
                let active = UlPolicyInputF64 {
                    account_value: 10_000.0,
                    face_amount: 100_000.0,
                    premium_monthly: 2_400.0,
                    premium_interval_months: 12,
                    attained_age_months: 40 * 12,
                    remaining_months: (121 - 40) * 12,
                    policy_month: 0,
                    weight: 1.0,
                    ..Default::default()
                };
                let baseline = UlPolicyInputF64 {
                    premium_monthly: 200.0,
                    premium_interval_months: 1,
                    ..active
                };
                let params = PairProjectionParams {
                    mortality_table: &mort_gpu,
                    aux: AuxTableRefs {
                        lapse_table: &lapse_gpu,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                assert_mechanic_fidelity_invariants(
                    mechanic,
                    &baseline,
                    &active,
                    &rates,
                    &params,
                    &params,
                    &proj.periods,
                    months,
                );
            }
            MechanicId::SurrenderCharge => {
                let mut prod = UniversalLifeProduct::new("COV_SC", 40, 100_000.0, 2_400.0)
                    .with_corridor_factor(1.0)
                    .with_guaranteed_rate(0.0)
                    .with_surrender_schedule(SurrenderChargeSchedule::percentage(vec![
                        0.10, 0.08, 0.06,
                    ]));
                prod.expense_charges = zero_exp.clone();
                assert_eq!(prod.gpu_kernel_unsupported_reason(), None);
                assert!(prod.required_gpu_mechanics().unwrap().contains(&mechanic));

                let assump = FlexibleAssumptions::new(&mort_set, annual_cr)
                    .with_lapse(&lapse_table)
                    .with_max_months(months);
                let proj = engine.project_ul(&prod, &assump, 20_000.0).unwrap();
                let mut sc_tbl = Vec::new();
                for rate in [0.10_f32, 0.08, 0.06] {
                    sc_tbl.extend(std::iter::repeat_n(rate, 12));
                }
                let active = UlPolicyInputF64 {
                    account_value: 20_000.0,
                    face_amount: 100_000.0,
                    premium_monthly: 200.0,
                    attained_age_months: 40 * 12,
                    remaining_months: (121 - 40) * 12,
                    policy_month: 0,
                    weight: 1.0,
                    ..Default::default()
                };
                let base_params = PairProjectionParams {
                    mortality_table: &mort_gpu,
                    aux: AuxTableRefs {
                        lapse_table: &lapse_gpu,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let active_params = PairProjectionParams {
                    aux: AuxTableRefs {
                        surrender_charge_table: &sc_tbl,
                        ..base_params.aux
                    },
                    ..base_params
                };
                assert_mechanic_fidelity_invariants(
                    mechanic,
                    &active,
                    &active,
                    &rates,
                    &base_params,
                    &active_params,
                    &proj.periods,
                    months,
                );
            }
            MechanicId::BasicNlgMmp => {
                let mut prod = UniversalLifeProduct::new("COV_BNLG", 50, 200_000.0, 1_800.0)
                    .with_corridor_factor(1.0)
                    .with_guaranteed_rate(0.0);
                prod.expense_charges = zero_exp.clone();
                prod.charges = vec![
                    Charge::new("heavy_admin", 200.0)
                        .with_frequency(ChargeFrequency::Monthly)
                        .with_basis(ChargeBasis::Flat),
                ];
                prod.basic_nlg = Some(BasicNoLapseGuaranteeSpec {
                    period_months: 60,
                    rate_table_name: None,
                });
                assert_eq!(prod.gpu_kernel_unsupported_reason(), None);
                assert!(prod.required_gpu_mechanics().unwrap().contains(&mechanic));

                let assump = FlexibleAssumptions::new(&mort_set, annual_cr).with_max_months(months);
                let overrides = PolicyOverrides {
                    face_amount: 200_000.0,
                    annual_premium: 1_800.0,
                    premium_mode: Some(12),
                    minimum_monthly_premium: Some(150.0),
                };
                let proj = engine
                    .project_ul_with_overrides(&prod, &overrides, &assump, 50.0)
                    .unwrap();
                let active = UlPolicyInputF64 {
                    account_value: 50.0,
                    face_amount: 200_000.0,
                    premium_monthly: 150.0,
                    attained_age_months: 50 * 12,
                    remaining_months: (121 - 50) * 12,
                    policy_month: 0,
                    weight: 1.0,
                    expense_per_policy_monthly: 200.0,
                    basic_nlg_period_months: 60,
                    basic_nlg_mmp: 150.0,
                    ..Default::default()
                };
                let baseline = UlPolicyInputF64 {
                    basic_nlg_period_months: 0,
                    basic_nlg_mmp: 0.0,
                    ..active
                };
                let params = PairProjectionParams {
                    mortality_table: &mort_gpu,
                    ..Default::default()
                };
                assert_mechanic_fidelity_invariants(
                    mechanic,
                    &baseline,
                    &active,
                    &rates,
                    &params,
                    &params,
                    &proj.periods,
                    months,
                );
            }
            MechanicId::ShadowAccountNlg => {
                let mut prod = UniversalLifeProduct::new("COV_SHNLG", 45, 100_000.0, 2_400.0)
                    .with_corridor_factor(1.0)
                    .with_guaranteed_rate(0.0);
                prod.expense_charges = zero_exp.clone();
                prod.nlg = Some(NoLapseGuaranteeSpec {
                    enabled: true,
                    nlg_type: NlgType::ShadowAccount,
                    catch_up_allowed: false,
                    test_frequency: NlgTestFrequency::Monthly,
                    accumulate_with_interest: false,
                    accumulation_rate_monthly: 0.0,
                    schedule_table_name: String::new(),
                    shadow_accounts: vec![ShadowAccountSpec {
                        name: "primary".to_string(),
                        charges: Vec::new(),
                        coi_table_name: String::new(),
                        coi_rate_convention: prod.coi_rate_convention,
                        credited_rate_schedule: vec![annual_cr],
                        grace_period_months: 0,
                    }],
                    cg_buckets: None,
                    guarantee_months: None,
                });
                assert_eq!(prod.gpu_kernel_unsupported_reason(), None);
                assert!(prod.required_gpu_mechanics().unwrap().contains(&mechanic));

                let mut state = flexible_engine::PolicyState::from_ul_product(&prod, 20_000.0);
                state.nlg_active = true;
                state.shadow_account_states = vec![ShadowAccountState {
                    account_value: 25_000.0,
                    consecutive_negative_months: 0,
                    passing: true,
                }];
                let assump = FlexibleAssumptions::new(&mort_set, annual_cr)
                    .with_lapse(&lapse_table)
                    .with_max_months(months);
                let (eng_periods, _) = engine
                    .project_reprojected_path_to(&state, &prod, &assump, 200.0, 1, months, None)
                    .unwrap();
                let active = UlPolicyInputF64 {
                    account_value: 20_000.0,
                    face_amount: 100_000.0,
                    premium_monthly: 200.0,
                    attained_age_months: 45 * 12,
                    remaining_months: (121 - 45) * 12,
                    policy_month: 0,
                    weight: 1.0,
                    has_nlg: 1,
                    shadow_av: 25_000.0,
                    shadow_rate_monthly: monthly_cr,
                    ..Default::default()
                };
                let baseline = UlPolicyInputF64 {
                    has_nlg: 0,
                    shadow_av: 0.0,
                    ..active
                };
                let params = PairProjectionParams {
                    mortality_table: &mort_gpu,
                    aux: AuxTableRefs {
                        lapse_table: &lapse_gpu,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                assert_mechanic_fidelity_invariants(
                    mechanic,
                    &baseline,
                    &active,
                    &rates,
                    &params,
                    &params,
                    &eng_periods,
                    months,
                );
            }
            MechanicId::PremiumFundingNlg => {
                let mut prod = UniversalLifeProduct::new("COV_PFNLG", 45, 100_000.0, 2_400.0)
                    .with_corridor_factor(1.0)
                    .with_guaranteed_rate(0.0);
                prod.expense_charges = zero_exp.clone();
                prod.cycle_steps = vec![
                    CycleStep::ApplyLapse,
                    CycleStep::ApplyPremium,
                    CycleStep::EvaluateNoLapseGuarantee,
                    CycleStep::DeductExpenseCharges,
                    CycleStep::CalculateDeathBenefit,
                    CycleStep::CalculateNAAR,
                    CycleStep::DeductCOI,
                    CycleStep::CreditInterest,
                    CycleStep::ApplyMortality,
                    CycleStep::RecordEndOfPeriod,
                ];
                prod.nlg = Some(NoLapseGuaranteeSpec {
                    enabled: true,
                    nlg_type: NlgType::PremiumFunding,
                    catch_up_allowed: false,
                    test_frequency: NlgTestFrequency::Monthly,
                    accumulate_with_interest: true,
                    accumulation_rate_monthly: 0.002,
                    schedule_table_name: "nlg_req".to_string(),
                    shadow_accounts: Vec::new(),
                    cg_buckets: None,
                    guarantee_months: Some(240),
                });
                assert_eq!(prod.gpu_kernel_unsupported_reason(), None);
                assert!(prod.required_gpu_mechanics().unwrap().contains(&mechanic));

                let mut sched_vals = Vec::with_capacity(66 * 50);
                for _age in 20..=85 {
                    for yr in 1..=50 {
                        sched_vals.push(150.0 + 1_800.0 * (yr - 1) as f64);
                    }
                }
                let sched_rt = RateTableBuilder::new("nlg_req")
                    .add_dimension("issue_age", 20, 85)
                    .add_dimension("policy_year", 1, 50)
                    .build(sched_vals)
                    .unwrap();
                let sched_gpu: Vec<f32> = (1..=50)
                    .map(|yr| 150.0 + 1_800.0 * (yr - 1) as f32)
                    .collect();
                let assump = FlexibleAssumptions::new(&mort_set, annual_cr)
                    .with_lapse(&lapse_table)
                    .with_nlg_schedule(&sched_rt)
                    .with_max_months(months);
                let proj = engine.project_ul(&prod, &assump, 15_000.0).unwrap();
                let active = UlPolicyInputF64 {
                    account_value: 15_000.0,
                    face_amount: 100_000.0,
                    premium_monthly: 200.0,
                    attained_age_months: 45 * 12,
                    remaining_months: (121 - 45) * 12,
                    policy_month: 0,
                    weight: 1.0,
                    has_nlg: 2,
                    nlg_accum_rate_monthly: 0.002,
                    nlg_guarantee_months: 240,
                    nlg_flags: 1,
                    ..Default::default()
                };
                let baseline = UlPolicyInputF64 {
                    has_nlg: 0,
                    nlg_flags: 0,
                    ..active
                };
                let params = PairProjectionParams {
                    mortality_table: &mort_gpu,
                    aux: AuxTableRefs {
                        lapse_table: &lapse_gpu,
                        nlg_schedule_table: &sched_gpu,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                assert_mechanic_fidelity_invariants(
                    mechanic,
                    &baseline,
                    &active,
                    &rates,
                    &params,
                    &params,
                    &proj.periods,
                    months,
                );
            }
            MechanicId::StructuredExpenses => {
                let prod = UniversalLifeProduct::new("COV_EXP", 40, 100_000.0, 2_400.0)
                    .with_corridor_factor(1.0)
                    .with_guaranteed_rate(0.0)
                    .with_expense_charges(ExpenseCharges {
                        premium_load_percent: 0.06,
                        per_policy_monthly: 12.0,
                        per_unit_monthly: 0.15,
                    });
                assert_eq!(prod.gpu_kernel_unsupported_reason(), None);
                assert!(prod.required_gpu_mechanics().unwrap().contains(&mechanic));

                let assump = FlexibleAssumptions::new(&mort_set, annual_cr)
                    .with_lapse(&lapse_table)
                    .with_max_months(months);
                let proj = engine.project_ul(&prod, &assump, 0.0).unwrap();
                let active = UlPolicyInputF64 {
                    account_value: 0.0,
                    face_amount: 100_000.0,
                    premium_monthly: 200.0,
                    attained_age_months: 40 * 12,
                    remaining_months: (121 - 40) * 12,
                    policy_month: 0,
                    weight: 1.0,
                    expense_per_policy_monthly: 12.0,
                    expense_per_unit_monthly: 0.15,
                    premium_load_pct: 0.06,
                    ..Default::default()
                };
                let baseline = UlPolicyInputF64 {
                    expense_per_policy_monthly: 0.0,
                    expense_per_unit_monthly: 0.0,
                    premium_load_pct: 0.0,
                    ..active
                };
                let params = PairProjectionParams {
                    mortality_table: &mort_gpu,
                    aux: AuxTableRefs {
                        lapse_table: &lapse_gpu,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                assert_mechanic_fidelity_invariants(
                    mechanic,
                    &baseline,
                    &active,
                    &rates,
                    &params,
                    &params,
                    &proj.periods,
                    months,
                );
            }
            MechanicId::DeathBenefitCorridor => {
                let mut prod = UniversalLifeProduct::new("COV_DB", 40, 100_000.0, 2_400.0)
                    .with_db_option(DeathBenefitOption::IncreasingB)
                    .with_corridor_factor(2.5)
                    .with_guaranteed_rate(0.0);
                prod.expense_charges = zero_exp.clone();
                assert_eq!(prod.gpu_kernel_unsupported_reason(), None);
                assert!(prod.required_gpu_mechanics().unwrap().contains(&mechanic));

                let assump = FlexibleAssumptions::new(&mort_set, annual_cr).with_max_months(months);
                let proj = engine.project_ul(&prod, &assump, 60_000.0).unwrap();
                let active = UlPolicyInputF64 {
                    account_value: 60_000.0,
                    face_amount: 100_000.0,
                    premium_monthly: 200.0,
                    attained_age_months: 40 * 12,
                    remaining_months: (121 - 40) * 12,
                    policy_month: 0,
                    weight: 1.0,
                    db_option: 1,
                    ..Default::default()
                };
                let baseline = UlPolicyInputF64 {
                    db_option: 0,
                    ..active
                };
                let params = PairProjectionParams {
                    mortality_table: &mort_gpu,
                    corridor_factor: 2.5,
                    ..Default::default()
                };
                assert_mechanic_fidelity_invariants(
                    mechanic,
                    &baseline,
                    &active,
                    &rates,
                    &params,
                    &params,
                    &proj.periods,
                    months,
                );
            }
            MechanicId::BandedCoi => {
                let mut prod = UniversalLifeProduct::new("COV_BCOI", 40, 300_000.0, 3_600.0)
                    .with_corridor_factor(1.0)
                    .with_guaranteed_rate(0.0);
                prod.expense_charges = zero_exp.clone();
                prod.banded_coi = Some(BandedCoiSpec {
                    bands: vec![
                        BandedCoiBand {
                            upper_naar: Some(100_000.0),
                            rate_multiplier: 1.0,
                            rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
                        },
                        BandedCoiBand {
                            upper_naar: None,
                            rate_multiplier: 0.65,
                            rate_basis: BandedCoiRateBasis::MultiplyBaseRate,
                        },
                    ],
                });
                assert_eq!(prod.gpu_kernel_unsupported_reason(), None);
                assert!(prod.required_gpu_mechanics().unwrap().contains(&mechanic));

                let assump = FlexibleAssumptions::new(&mort_set, annual_cr)
                    .with_lapse(&lapse_table)
                    .with_max_months(months);
                let proj = engine.project_ul(&prod, &assump, 20_000.0).unwrap();
                let banded_tbl = [100_000.0_f32, 1.0, 0.0, 0.65];
                let active = UlPolicyInputF64 {
                    account_value: 20_000.0,
                    face_amount: 300_000.0,
                    premium_monthly: 300.0,
                    attained_age_months: 40 * 12,
                    remaining_months: (121 - 40) * 12,
                    policy_month: 0,
                    weight: 1.0,
                    ..Default::default()
                };
                let base_params = PairProjectionParams {
                    mortality_table: &mort_gpu,
                    aux: AuxTableRefs {
                        lapse_table: &lapse_gpu,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let active_params = PairProjectionParams {
                    aux: AuxTableRefs {
                        banded_coi_table: &banded_tbl,
                        ..base_params.aux
                    },
                    ..base_params
                };
                assert_mechanic_fidelity_invariants(
                    mechanic,
                    &active,
                    &active,
                    &rates,
                    &base_params,
                    &active_params,
                    &proj.periods,
                    months,
                );
            }
            MechanicId::CreditingFloorSpread => {
                let floor_annual = 0.04;
                let floor_monthly = (1.0_f64 + floor_annual).powf(1.0 / 12.0) - 1.0;
                let low_raw_monthly = (1.01_f64).powf(1.0 / 12.0) - 1.0;
                let low_rates = vec![low_raw_monthly as f32; months as usize];

                let mut prod = UniversalLifeProduct::new("COV_CRED", 40, 100_000.0, 2_400.0)
                    .with_corridor_factor(1.0)
                    .with_guaranteed_rate(floor_annual);
                prod.expense_charges = zero_exp.clone();
                assert_eq!(prod.gpu_kernel_unsupported_reason(), None);
                assert!(prod.required_gpu_mechanics().unwrap().contains(&mechanic));

                let assump = FlexibleAssumptions::new(&mort_set, floor_annual)
                    .with_lapse(&lapse_table)
                    .with_max_months(months);
                let proj = engine.project_ul(&prod, &assump, 25_000.0).unwrap();
                let active = UlPolicyInputF64 {
                    account_value: 25_000.0,
                    face_amount: 100_000.0,
                    premium_monthly: 200.0,
                    attained_age_months: 40 * 12,
                    remaining_months: (121 - 40) * 12,
                    policy_month: 0,
                    weight: 1.0,
                    guaranteed_rate_monthly: floor_monthly,
                    crediting_spread_monthly: 0.0005,
                    ..Default::default()
                };
                let baseline = UlPolicyInputF64 {
                    guaranteed_rate_monthly: 0.0,
                    crediting_spread_monthly: 0.0,
                    ..active
                };
                let params = PairProjectionParams {
                    mortality_table: &mort_gpu,
                    aux: AuxTableRefs {
                        lapse_table: &lapse_gpu,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                assert_mechanic_fidelity_invariants(
                    mechanic,
                    &baseline,
                    &active,
                    &low_rates,
                    &params,
                    &params,
                    &proj.periods,
                    months,
                );
            }
            MechanicId::PolicyLoans => {
                let loan_int_m = (1.06_f64).powf(1.0 / 12.0) - 1.0;
                let loan_cred_m = (1.04_f64).powf(1.0 / 12.0) - 1.0;
                let mut prod = UniversalLifeProduct::new("COV_LOAN", 40, 150_000.0, 2_400.0)
                    .with_corridor_factor(1.0)
                    .with_guaranteed_rate(0.0);
                prod.expense_charges = zero_exp.clone();
                prod.cycle_steps = vec![
                    CycleStep::ApplyLapse,
                    CycleStep::ApplyPremium,
                    CycleStep::DeductExpenseCharges,
                    CycleStep::CalculateDeathBenefit,
                    CycleStep::CalculateNAAR,
                    CycleStep::DeductCOI,
                    CycleStep::CreditInterest,
                    CycleStep::MaintainPolicyLoan,
                    CycleStep::ApplyMortality,
                    CycleStep::RecordEndOfPeriod,
                ];
                prod.loan_spec = Some(PolicyLoanSpec {
                    loan_interest_rate_monthly: loan_int_m,
                    loan_credited_rate_monthly: loan_cred_m,
                    interest_convention: LoanInterestConvention::Arrears,
                    preferred_loan_after_year: 0,
                    preferred_interest_rate_monthly: 0.0,
                    preferred_credited_rate_monthly: 0.0,
                });
                assert_eq!(prod.gpu_kernel_unsupported_reason(), None);
                assert!(prod.required_gpu_mechanics().unwrap().contains(&mechanic));

                let assump = FlexibleAssumptions::new(&mort_set, annual_cr)
                    .with_lapse(&lapse_table)
                    .with_loan_utilization_rate(0.35)
                    .with_max_months(months);
                let proj = engine.project_ul(&prod, &assump, 20_000.0).unwrap();
                let active = UlPolicyInputF64 {
                    account_value: 20_000.0,
                    face_amount: 150_000.0,
                    premium_monthly: 200.0,
                    attained_age_months: 40 * 12,
                    remaining_months: (121 - 40) * 12,
                    policy_month: 0,
                    weight: 1.0,
                    loan_rate_monthly: loan_int_m,
                    loan_credited_rate_monthly: loan_cred_m,
                    loan_mode: 2,
                    loan_utilization_rate: 0.35,
                    ..Default::default()
                };
                let baseline = UlPolicyInputF64 {
                    loan_mode: 0,
                    loan_utilization_rate: 0.0,
                    ..active
                };
                let params = PairProjectionParams {
                    mortality_table: &mort_gpu,
                    aux: AuxTableRefs {
                        lapse_table: &lapse_gpu,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                assert_mechanic_fidelity_invariants(
                    mechanic,
                    &baseline,
                    &active,
                    &rates,
                    &params,
                    &params,
                    &proj.periods,
                    months,
                );
            }
            MechanicId::PreferredLoans => {
                // Cross `preferred_loan_after_year = 2` over 48 months (standard tier in
                // policy years 1-2, preferred tier in policy years 3-4) under both
                // `Arrears` and `Advance` conventions, with `preferred_credited_rate`
                // above the scenario credited rate to exercise `preferred_loan_rate_floor`.
                let pref_months = 48u32;
                let pref_rates = vec![monthly_cr as f32; pref_months as usize];
                let std_int_m = (1.06_f64).powf(1.0 / 12.0) - 1.0;
                let std_cred_m = (1.035_f64).powf(1.0 / 12.0) - 1.0;
                let pref_int_m = (1.04_f64).powf(1.0 / 12.0) - 1.0;
                let pref_cred_m = (1.055_f64).powf(1.0 / 12.0) - 1.0;

                for (conv, loan_mode) in [
                    (LoanInterestConvention::Arrears, 2u32),
                    (LoanInterestConvention::Advance, 1u32),
                ] {
                    let mut prod =
                        UniversalLifeProduct::new("COV_PREF_LOAN", 40, 150_000.0, 2_400.0)
                            .with_corridor_factor(1.0)
                            .with_guaranteed_rate(0.0);
                    prod.expense_charges = zero_exp.clone();
                    prod.cycle_steps = vec![
                        CycleStep::ApplyLapse,
                        CycleStep::ApplyPremium,
                        CycleStep::DeductExpenseCharges,
                        CycleStep::CalculateDeathBenefit,
                        CycleStep::CalculateNAAR,
                        CycleStep::DeductCOI,
                        CycleStep::CreditInterest,
                        CycleStep::MaintainPolicyLoan,
                        CycleStep::ApplyMortality,
                        CycleStep::RecordEndOfPeriod,
                    ];
                    prod.loan_spec = Some(PolicyLoanSpec {
                        loan_interest_rate_monthly: std_int_m,
                        loan_credited_rate_monthly: std_cred_m,
                        interest_convention: conv,
                        preferred_loan_after_year: 2,
                        preferred_interest_rate_monthly: pref_int_m,
                        preferred_credited_rate_monthly: pref_cred_m,
                    });
                    assert_eq!(prod.gpu_kernel_unsupported_reason(), None);
                    let req = prod.required_gpu_mechanics().unwrap();
                    assert!(req.contains(&MechanicId::PolicyLoans));
                    assert!(req.contains(&mechanic));

                    let assump = FlexibleAssumptions::new(&mort_set, annual_cr)
                        .with_lapse(&lapse_table)
                        .with_loan_utilization_rate(0.40)
                        .with_max_months(pref_months);
                    let proj = engine.project_ul(&prod, &assump, 25_000.0).unwrap();
                    let active = UlPolicyInputF64 {
                        account_value: 25_000.0,
                        face_amount: 150_000.0,
                        premium_monthly: 200.0,
                        attained_age_months: 40 * 12,
                        remaining_months: (121 - 40) * 12,
                        policy_month: 0,
                        weight: 1.0,
                        loan_rate_monthly: std_int_m,
                        loan_credited_rate_monthly: std_cred_m,
                        loan_mode,
                        loan_utilization_rate: 0.40,
                        preferred_loan_after_year: 2,
                        preferred_loan_rate_monthly: pref_int_m,
                        preferred_loan_credited_rate_monthly: pref_cred_m,
                        ..Default::default()
                    };
                    let baseline = UlPolicyInputF64 {
                        preferred_loan_after_year: 0,
                        preferred_loan_rate_monthly: 0.0,
                        preferred_loan_credited_rate_monthly: 0.0,
                        ..active
                    };
                    let params = PairProjectionParams {
                        mortality_table: &mort_gpu,
                        aux: AuxTableRefs {
                            lapse_table: &lapse_gpu,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    assert_mechanic_fidelity_invariants(
                        mechanic,
                        &baseline,
                        &active,
                        &pref_rates,
                        &params,
                        &params,
                        &proj.periods,
                        pref_months,
                    );
                }
            }
            MechanicId::MortalityAndMaturity => {
                // Short remaining horizon hitting maturity endowment at age 121.
                let mat_months = 24u32;
                let mat_rates = vec![monthly_cr as f32; mat_months as usize];
                let mut prod = UniversalLifeProduct::new("COV_MAT", 119, 100_000.0, 1_200.0)
                    .with_corridor_factor(1.0)
                    .with_guaranteed_rate(0.0)
                    .with_maturity_age(121);
                prod.expense_charges = zero_exp.clone();
                assert_eq!(prod.gpu_kernel_unsupported_reason(), None);
                assert!(prod.required_gpu_mechanics().unwrap().contains(&mechanic));

                let (mat_mort_set, mat_mort_gpu) = {
                    let table = MortalityTable::new(vec![0.05; 105 * 50], 20, 124, 50, 0);
                    let set = MortalityAssumptionSet::new(
                        PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
                    );
                    let q_m = (1.0 - (1.0 - 0.05_f64).powf(1.0 / 12.0)) as f32;
                    (set, vec![q_m; 1440])
                };
                let assump =
                    FlexibleAssumptions::new(&mat_mort_set, annual_cr).with_max_months(mat_months);
                let proj = engine.project_ul(&prod, &assump, 40_000.0).unwrap();
                let active = UlPolicyInputF64 {
                    account_value: 40_000.0,
                    face_amount: 100_000.0,
                    premium_monthly: 100.0,
                    attained_age_months: 119 * 12,
                    remaining_months: mat_months,
                    policy_month: 0,
                    weight: 1.0,
                    ..Default::default()
                };
                let baseline = UlPolicyInputF64 {
                    remaining_months: mat_months + 12,
                    ..active
                };
                let params = PairProjectionParams {
                    mortality_table: &mat_mort_gpu,
                    ..Default::default()
                };
                assert_mechanic_fidelity_invariants(
                    mechanic,
                    &baseline,
                    &active,
                    &mat_rates,
                    &params,
                    &params,
                    &proj.periods,
                    mat_months,
                );
            }
            MechanicId::VaSeparateAccount
            | MechanicId::VaGmdb
            | MechanicId::VaFiniteGmwb
            | MechanicId::VaLifetimeGlwb
            | MechanicId::VaGmab
            | MechanicId::VaGmmb
            | MechanicId::VaGmib
            | MechanicId::RilaIndexLinked
            | MechanicId::RilaAg54Interim
            | MechanicId::RilaRopDeath
            | MechanicId::RilaMgsvFloor
            | MechanicId::IulFixedHolding
            | MechanicId::IulIndexedSegment
            | MechanicId::IulChargeDeduction
            | MechanicId::IulDeathAndLapse => {
                unreachable!(
                    "non-UL mechanic {mechanic:?} must not appear in KernelId::UlStandard"
                );
            }
        }
    }
    assert_eq!(
        covered.len(),
        MechanicId::ALL_UL.len(),
        "every MechanicId::ALL_UL must be registered and covered"
    );
}

#[test]
fn iul_allow_list_rejects_shipped_iul_accumulation_and_accepts_modeled_subset() {
    use actuarial_math::gpu::MechanicId;
    use flexible_engine::fund_bucket::{
        ChargeDeductionStrategy, EligibleValueMethod, IndexSegmentConfig,
    };
    use flexible_engine::loans::PolicyLoanSpec;
    use flexible_engine::product_config::{PolicyInputs, ProductConfigFile};
    use flexible_engine::types::DeathBenefitOption;
    use std::collections::HashMap;

    // 1. Clean-room IUL product carrying a 12-year surrender schedule,
    //    duration-varying premium/unit load schedules, and an Annual policy fee
    //    must be rejected by KernelId::Iul.
    const SYNTHETIC_IUL_TOML: &str = r#"
cycle_steps = [
    "EnforceTaxLimits",
    "ApplyPremium",
    "DeductExpenseCharges",
    "CreditInterest",
    "CalculateDeathBenefit",
    "CalculateNAAR",
    "DeductCOI",
    "ApplyMortality",
    "ApplyLapse",
    "CalculateSurrenderValue",
    "RecordEndOfPeriod",
]

corridor_factors_table = "corridor_factors"

[product]
product_id = "IUL_2025_Accumulation"
product_code = "UL_BASIC"
coi_rate_convention = "UnearnedCompound"
guaranteed_interest_rate = 0.0

[constraints]
issue_age = [20, 70]
face_amount = [100_000.0, 20_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 1

[indexed_crediting]
holding_rate = 0.025
buy_in_delay_months = 1
charge_deduction = "pro_rata"
index_map = { SP500 = "equity" }

[[indexed_crediting.strategies]]
name = "sp500_cap"
index = "SP500"
term_months = 12
cap = 0.085
participation = 1.0
floor = 0.0
allocation = 0.60

[[indexed_crediting.strategies]]
name = "sp500_par75"
index = "SP500"
term_months = 24
cap = 1.0e9
participation = 0.75
floor = 0.0
allocation = 0.40

[[charges]]
name = "policy_fee"
amount = 150.0
frequency = "Annual"
basis = "Flat"

[[charges]]
name = "premium_load"
amount = 0.06
guaranteed_amount = 0.08
frequency = "PerPremium"
basis = "PercentOfPremium"
schedule = [0.10, 0.08, 0.06]
guaranteed_schedule = [0.12, 0.10, 0.08]

[[charges]]
name = "unit_load"
amount = 0.30
guaranteed_amount = 0.45
frequency = "Monthly"
basis = "PerThousand"
schedule = [0.40, 0.35, 0.30]
guaranteed_schedule = [0.55, 0.50, 0.45]

[surrender_schedule]
is_percentage = true
charges = [0.12, 0.11, 0.10, 0.09, 0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01]

[[rate_table_mappings]]
role = "coi"
table = "coi"

[[valuation_bases]]
name = "statutory"
method = "ul_crvm_model_reg"
assumption_set = "ul_standard_statutory_2025Q1"
"#;
    let mut cfg = ProductConfigFile::from_toml(SYNTHETIC_IUL_TOML)
        .expect("load synthetic IUL accumulation product");
    let method_lib = flexible_engine::valuation_method::ValuationMethodLibrary::from_directory(
        "../data/valuation-methods",
    )
    .expect("load valuation method library");
    cfg.hydrate_with_library(&method_lib)
        .expect("hydrate iul_accumulation with valuation method library");
    let shipped = cfg
        .build(PolicyInputs {
            issue_age: 45,
            face_amount: 500_000.0,
            target_premium: 12_000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::from([
                ("Gender".into(), "M".into()),
                ("Risk_Class".into(), "NS".into()),
            ]),
        })
        .expect("build iul_accumulation product");
    // 1. Shipped data/products/iul_accumulation.toml carries a 12-year surrender
    //    schedule (vs 8 GPU slots), duration-varying premium/unit load schedules,
    //    and an Annual policy fee — KernelId::Iul MUST reject it so it routes to
    //    FullEngine instead of silently truncating/freezing those features.
    assert!(
        shipped.iul_gpu_kernel_unsupported_reason().is_some(),
        "shipped iul_accumulation.toml must be rejected by KernelId::Iul gate"
    );

    // Build a clean GPU-eligible baseline by normalizing the 3 unmodeled features
    // (<= 8-year surrender schedule, constant monthly/per-premium charges, uniform corridor).
    let mut gpu_eligible = shipped.clone();
    gpu_eligible.surrender_schedule = SurrenderChargeSchedule::percentage(
        shipped
            .surrender_schedule
            .charges
            .iter()
            .take(8)
            .copied()
            .collect(),
    );
    for charge in &mut gpu_eligible.charges {
        charge.schedule = None;
        charge.guaranteed_schedule = None;
        if matches!(charge.frequency, ChargeFrequency::Annual) {
            charge.frequency = ChargeFrequency::Monthly;
            charge.amount /= 12.0;
            charge.guaranteed_amount /= 12.0;
        }
    }
    gpu_eligible.corridor_factors = std::sync::Arc::from(vec![1.50; 122]);
    assert_eq!(
        gpu_eligible.iul_gpu_kernel_unsupported_reason(),
        None,
        "constant-charge <=8yr-SC uniform-corridor IUL must be supported by KernelId::Iul"
    );
    assert_eq!(
        gpu_eligible.iul_required_gpu_mechanics().unwrap(),
        MechanicId::ALL_IUL.to_vec()
    );

    // 1a. Surrender schedule > 8 years with non-zero charge is rejected; trailing zeros accepted.
    let mut long_sc = gpu_eligible.clone();
    long_sc.surrender_schedule = SurrenderChargeSchedule::percentage(vec![
        0.10, 0.09, 0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02,
    ]);
    assert!(
        long_sc
            .iul_gpu_kernel_unsupported_reason()
            .unwrap()
            .contains("8-year")
    );
    let mut padded_zero_sc = gpu_eligible.clone();
    padded_zero_sc.surrender_schedule = SurrenderChargeSchedule::percentage(vec![
        0.10, 0.09, 0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.0, 0.0,
    ]);
    assert_eq!(padded_zero_sc.iul_gpu_kernel_unsupported_reason(), None);

    // 1b. Duration-varying schedule / guaranteed_schedule (len > 1) rejected.
    let mut graded_sched = gpu_eligible.clone();
    graded_sched.charges[0].schedule = Some(vec![0.10, 0.08, 0.06]);
    assert!(
        graded_sched
            .iul_gpu_kernel_unsupported_reason()
            .unwrap()
            .contains("duration-varying")
    );
    let mut graded_guar = gpu_eligible.clone();
    graded_guar.charges[0].guaranteed_schedule = Some(vec![0.12, 0.10]);
    assert!(
        graded_guar
            .iul_gpu_kernel_unsupported_reason()
            .unwrap()
            .contains("duration-varying")
    );

    // 1c. Annual-frequency structured charge rejected.
    let mut annual_fee = gpu_eligible.clone();
    annual_fee.charges[0].frequency = ChargeFrequency::Annual;
    assert!(
        annual_fee
            .iul_gpu_kernel_unsupported_reason()
            .unwrap()
            .contains("annual-frequency")
    );

    // 1d. Age-varying corridor_factors table rejected.
    let mut graded_corridor = gpu_eligible.clone();
    let mut cf = vec![2.50; 122];
    cf[70] = 1.15;
    graded_corridor.corridor_factors = std::sync::Arc::from(cf);
    assert!(
        graded_corridor
            .iul_gpu_kernel_unsupported_reason()
            .unwrap()
            .contains("corridor_factors")
    );

    // 2. Plain fixed UL (no [indexed_crediting]) must be rejected on KernelId::Iul.
    let plain_ul = UniversalLifeProduct::new("PLAIN_UL", 45, 500_000.0, 5_000.0);
    assert!(plain_ul.iul_gpu_kernel_unsupported_reason().is_some());

    // 3. buy_in_delay_months > 1 rejected.
    let mut bad_delay = gpu_eligible.clone();
    bad_delay
        .indexed_crediting
        .as_mut()
        .unwrap()
        .buy_in_delay_months = 2;
    assert!(bad_delay.iul_gpu_kernel_unsupported_reason().is_some());

    // 4. Unsupported ChargeDeductionStrategy (Ordered, Fifo, Lifo) rejected.
    for strat in [
        ChargeDeductionStrategy::Ordered,
        ChargeDeductionStrategy::Fifo,
        ChargeDeductionStrategy::Lifo,
    ] {
        let mut bad_strat = gpu_eligible.clone();
        bad_strat
            .indexed_crediting
            .as_mut()
            .unwrap()
            .charge_strategy = strat;
        assert!(bad_strat.iul_gpu_kernel_unsupported_reason().is_some());
    }

    // 5. > 2 strategies rejected.
    let mut three_strats = gpu_eligible.clone();
    let ic = three_strats.indexed_crediting.as_mut().unwrap();
    ic.strategies[0].1 = 0.40;
    ic.strategies[1].1 = 0.40;
    ic.strategies.push((
        IndexSegmentConfig {
            term_months: 12,
            cap: 0.10,
            par_rate: 1.0,
            floor: 0.0,
            index_id: "SP500".into(),
            buy_in_delay_months: 1,
            eligible_value_method: EligibleValueMethod::DepositAmount,
        },
        0.20,
    ));
    assert!(three_strats.iul_gpu_kernel_unsupported_reason().is_some());

    // 6. Loans & Option C rejected on KernelId::Iul.
    let mut with_loan = gpu_eligible.clone();
    with_loan.loan_spec = Some(PolicyLoanSpec {
        loan_interest_rate_monthly: 0.005,
        loan_credited_rate_monthly: 0.003,
        interest_convention: flexible_engine::product_config::LoanInterestConvention::Arrears,
        preferred_loan_after_year: 0,
        preferred_interest_rate_monthly: 0.0,
        preferred_credited_rate_monthly: 0.0,
    });
    assert!(with_loan.iul_gpu_kernel_unsupported_reason().is_some());

    let mut opt_c = gpu_eligible.clone();
    opt_c.db_option = DeathBenefitOption::ReturnOfPremiumC;
    assert!(opt_c.iul_gpu_kernel_unsupported_reason().is_some());

    // 7. F9 / E7: Non-equity or unmapped index_id/index_map rejected on KernelId::Iul.
    let mut non_equity_mapped = gpu_eligible.clone();
    non_equity_mapped
        .indexed_crediting
        .as_mut()
        .unwrap()
        .index_map
        .insert("SP500".into(), "FixedIncome".into());
    assert!(
        non_equity_mapped
            .iul_gpu_kernel_unsupported_reason()
            .is_some_and(|r| r.contains("index")),
        "non-equity index_map must be rejected by KernelId::Iul gate"
    );

    let mut unmapped_index = gpu_eligible;
    let ic = unmapped_index.indexed_crediting.as_mut().unwrap();
    ic.index_map.clear();
    ic.strategies[0].0.index_id = "CUSTOM_BOND_IDX".into();
    assert!(
        unmapped_index
            .iul_gpu_kernel_unsupported_reason()
            .is_some_and(|r| r.contains("index")),
        "unmapped non-equity index_id must be rejected by KernelId::Iul gate"
    );
}

#[test]
fn iul_ir_f64_matches_flexible_product_engine_ladder_to_high_precision() {
    use actuarial_math::gpu::{
        IUL_FLAG_CHARGE_PRO_RATA, IUL_FLAG_CREDIT_BEFORE_COI, IUL_FLAG_MATURES_AT_HORIZON,
        IulPolicyF64, run_iul_ncf_cpu_f64,
    };
    use flexible_engine::fund_bucket::{
        ChargeDeductionStrategy, EligibleValueMethod, IndexAssumptions, IndexSegmentConfig,
    };
    use flexible_engine::product::IndexedCrediting;
    use std::collections::HashMap;
    use std::sync::Arc;

    let months = 36u32;
    let annual_q = 0.004_f64;
    let annual_w = 0.03_f64;
    let holding_annual = 0.025_f64;
    let holding_m = (1.0 + holding_annual).powf(1.0 / 12.0) - 1.0;

    // Deterministic oscillating monthly index returns covering both cap and floor regimes.
    let eq_path: Vec<f64> = (0..months as usize)
        .map(|m| {
            if (12..18).contains(&m) {
                -0.025
            } else {
                0.012 + 0.005 * ((m as f64) * 0.5).sin()
            }
        })
        .collect();

    let (mort_set, mort_gpu) = flat_mortality(annual_q);
    let (lapse_table, lapse_gpu) = flat_lapse(annual_w, 10);
    let mort_f64: Vec<f64> = mort_gpu.iter().map(|&v| v as f64).collect();
    let lapse_f64: Vec<f64> = lapse_gpu.iter().map(|&v| v as f64).collect();
    let engine = FlexibleProductEngine::new();

    for (label, charge_strategy, accum_cycle) in [
        ("ProRata_AccumCycle", ChargeDeductionStrategy::ProRata, true),
        (
            "FixedFirst_StdCycle",
            ChargeDeductionStrategy::FixedFirst,
            false,
        ),
    ] {
        let mut product = UniversalLifeProduct::new("IUL_ENGINE_PARITY", 40, 250_000.0, 6_000.0)
            .with_corridor_factor(1.50)
            .with_guaranteed_rate(0.0)
            .with_maturity_age(43) // 36 months exact maturity
            .with_premium_mode(1)
            .with_expense_charges(ExpenseCharges {
                per_policy_monthly: 10.0,
                premium_load_percent: 0.05,
                per_unit_monthly: 0.20,
            })
            .with_surrender_schedule(SurrenderChargeSchedule::percentage(vec![
                0.10, 0.09, 0.08, 0.07,
            ]));
        product.indexed_crediting = Some(IndexedCrediting {
            holding_rate_annual: holding_annual,
            buy_in_delay_months: 1,
            charge_strategy: charge_strategy.clone(),
            strategies: vec![
                (
                    IndexSegmentConfig {
                        term_months: 12,
                        cap: 0.085,
                        par_rate: 1.0,
                        floor: 0.0,
                        index_id: "SP500".into(),
                        buy_in_delay_months: 1,
                        eligible_value_method: EligibleValueMethod::DepositAmount,
                    },
                    0.60,
                ),
                (
                    IndexSegmentConfig {
                        term_months: 24,
                        cap: 1e9,
                        par_rate: 0.75,
                        floor: 0.0,
                        index_id: "SP500".into(),
                        buy_in_delay_months: 1,
                        eligible_value_method: EligibleValueMethod::DepositAmount,
                    },
                    0.40,
                ),
            ],
            index_map: HashMap::from([("SP500".into(), "equity".into())]),
        });
        if accum_cycle {
            product.cycle_steps = vec![
                CycleStep::ApplyPremium,
                CycleStep::DeductExpenseCharges,
                CycleStep::CreditInterest,
                CycleStep::CalculateDeathBenefit,
                CycleStep::CalculateNAAR,
                CycleStep::DeductCOI,
                CycleStep::ApplyMortality,
                CycleStep::ApplyLapse,
                CycleStep::CalculateSurrenderValue,
                CycleStep::RecordEndOfPeriod,
            ];
        }
        assert_eq!(product.iul_gpu_kernel_unsupported_reason(), None, "{label}");

        let index_assump = IndexAssumptions {
            returns_by_index: HashMap::new(),
            monthly_by_index: HashMap::from([("SP500".to_string(), Arc::new(eq_path.clone()))]),
        };
        let assumptions = FlexibleAssumptions::new(&mort_set, holding_annual)
            .with_lapse(&lapse_table)
            .with_max_months(months)
            .with_index_assumptions(index_assump);
        let proj = engine.project_ul(&product, &assumptions, 0.0).unwrap();

        let mut flags = IUL_FLAG_MATURES_AT_HORIZON;
        if matches!(charge_strategy, ChargeDeductionStrategy::ProRata) {
            flags |= IUL_FLAG_CHARGE_PRO_RATA;
        }
        if accum_cycle {
            flags |= IUL_FLAG_CREDIT_BEFORE_COI;
        }
        let iul_pol = IulPolicyF64 {
            holding_av: 0.0,
            face_amount: 250_000.0,
            premium_monthly: 6_000.0,
            weight: 1.0,
            holding_rate_monthly: holding_m,
            guaranteed_rate_monthly: 0.0,
            expense_av_monthly: 0.0,
            expense_per_policy_monthly: 10.0,
            expense_per_unit_monthly: 0.20,
            premium_load_pct: 0.05,
            corridor_factor: 1.50,
            coi_discount_rate_monthly: 0.0,
            strat0_cap: 0.085,
            strat0_par: 1.0,
            strat0_floor: 0.0,
            strat0_alloc: 0.60,
            strat1_cap: 1e9,
            strat1_par: 0.75,
            strat1_floor: 0.0,
            strat1_alloc: 0.40,
            sc: [0.10, 0.09, 0.08, 0.07, 0.0, 0.0, 0.0, 0.0],
            attained_age_months: 40 * 12,
            remaining_months: months,
            policy_month: 1,
            premium_interval_months: 12,
            strat0_term_months: 12,
            strat1_term_months: 24,
            buy_in_delay_months: 1,
            flags,
        };
        let ir_agg = run_iul_ncf_cpu_f64(
            &[iul_pol],
            &eq_path,
            &mort_f64,
            &lapse_f64,
            &mort_f64,
            1,
            months as usize,
        );

        assert_eq!(proj.periods.len(), months as usize, "{label}");
        for (m, p) in proj.periods.iter().enumerate() {
            let eng_ncf = p.premium - p.death_claims - p.surrender_benefits - p.maturity_benefit;
            let ir_ncf = ir_agg.get(m, 0);
            let diff = (ir_ncf - eng_ncf).abs();
            let tol = 1e-2_f64.max(1e-4 * eng_ncf.abs());
            assert!(
                diff <= tol,
                "{label} month {}: ir_ncf={ir_ncf:.6} vs eng_ncf={eng_ncf:.6} (diff={diff:.6})",
                m + 1,
            );
        }
    }
}
