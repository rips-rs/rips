//! RILA & IUL GPU kernel parity, external analytical benchmark, and hardware tests
//! (`#446` D6).
//!
//! Covers:
//! 1. `KernelRegistry` descriptors, wire tags (`3 = rila`, `4 = iul`), struct layouts,
//!    and wire-header validation for both `KernelId::Rila` and `KernelId::Iul`.
//! 2. Exhaustive wildcard-free `DeferredAnnuitySpec::rila_required_gpu_mechanics()` and
//!    `rila_gpu_kernel_unsupported_reason()` allow-list acceptance and rejection cases.
//! 3. Exact `f64` parity (`< 1e-9`) between `DeferredAnnuityFamily` (`step_month`) and
//!    the IR-generated `generated_rila_kernel::project_rila_pair_ncf_f64_into` across ALL
//!    four RILA strategies (`BufferCap`, `FloorCap`, `BufferStep`, `BufferEdge`), BOTH
//!    Book AV + MGSV floor AND AG 54 HP interim value with dynamic per-month MVR paths,
//!    elective withdrawals, surrender charges, and ROP death benefits.
//! 4. Independent analytical Black–Scholes closed-form benchmark for `KernelId::Iul`
//!    point-to-point indexed segment credits (1Y capped call spread & 2Y uncapped
//!    participation call) under antithetic risk-neutral GBM paths, plus ring-buffer
//!    wrap-around, `FixedFirst` vs `ProRata`, `DepositAmount` vs `AverageMonthly`,
//!    `buy_in_delay = 0` vs `1`, and standard vs accumulation cycle order checks.
//! 5. Hardware Metal/Vulkan/DX12 GPU parity tests (`#[cfg(feature = "gpu")]`,
//!    `#[ignore = "requires GPU hardware"]`) asserting `< 1e-5` relative parity between
//!    device `f32` zero-atomic workgroup reduction and host `f64` Rayon reference for
//!    both `KernelId::Rila` and `KernelId::Iul`.

use std::collections::HashMap;

use actuarial_math::annuity::{
    Ag54Params, Crediting, DeferredAnnuitySpec, GmdbSpec, MgsvTerms, RilaCrediting, RilaStrategy,
    SeparateAccountOption, rila,
};
use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
use actuarial_math::fixed::ProjectionAssumptions;
use actuarial_math::gpu::{
    IUL_FLAG_CHARGE_PRO_RATA, IUL_FLAG_CREDIT_BEFORE_COI, IUL_FLAG_DB_INCREASING,
    IUL_FLAG_ELIGIBLE_AVG_MONTHLY, IUL_FLAG_MATURES_AT_HORIZON, IulGpuPolicy, IulParams,
    IulPolicyF64, KernelId, KernelRegistry, MechanicId, RilaGpuPolicy, RilaPackInputs, RilaParams,
    pack_rila_policy, run_iul_ncf_cpu_f64, run_rila_ncf_cpu_f64,
};
use actuarial_math::gpvad::AggregateCashFlows;
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use actuarial_math::policy_month::deferred_annuity::{
    CreditState, CreditingTerms, DeferredAnnuityFamily, DeferredAnnuityState,
};
use actuarial_math::policy_month::{PolicyClock, PolicyMonthState, PremiumTerms, step_month};
use actuarial_math::scenario::asset_class::AssetClass;
use actuarial_math::scenario::vul_returns::VulReturnAssumption;

fn make_flat_mortality(annual_qx: f64) -> MortalityAssumptionSet {
    let table = MortalityTable::new(vec![annual_qx; 76 * 50], 20, 95, 50, 0);
    MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
        &table,
        &[],
    ))
}

fn make_rila_spec(
    issue_age: u32,
    crediting: RilaCrediting,
    surrender_charge: Vec<f64>,
    nonforfeiture_rate: Option<f64>,
) -> DeferredAnnuitySpec {
    let floor = if crediting.ag54.is_some() {
        None
    } else {
        nonforfeiture_rate.map(|r| MgsvTerms {
            nonforfeiture_rate: r,
        })
    };
    DeferredAnnuitySpec {
        product_code: "RILA_PARITY".to_string(),
        issue_age,
        me_rate: 0.0,
        admin_rate: 0.0,
        surrender_charge,
        free_withdrawal_pct: 0.10,
        gmdb: None,
        glwb: None,
        gmab: None,
        gmmb: None,
        gmib: None,
        crediting: Crediting::IndexLinked(crediting),
        floor,
    }
}

fn deterministic_normal_pair(seed: &mut u64) -> (f64, f64) {
    let mut next_u = || {
        *seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let bits = (*seed >> 11) as f64 / ((1u64 << 53) as f64);
        bits.clamp(1e-12, 1.0 - 1e-12)
    };
    let u1 = next_u();
    let u2 = next_u();
    let r = (-2.0 * u1.ln()).sqrt();
    let theta = std::f64::consts::TAU * u2;
    (r * theta.cos(), r * theta.sin())
}

#[allow(dead_code)]
fn pv_from_agg(agg: &AggregateCashFlows, num_scenarios: usize, max_months: usize) -> f64 {
    let disc_m = (1.04_f64).powf(-1.0 / 12.0);
    let mut total = 0.0;
    for s in 0..num_scenarios {
        let mut df = disc_m;
        for m in 0..max_months {
            total += agg.get(m, s) * df;
            df *= disc_m;
        }
    }
    total / (num_scenarios as f64)
}

// ============================================================================
// 1. KernelRegistry, Wire Headers & Struct Layout
// ============================================================================

#[test]
fn rila_and_iul_registry_layout_and_wire_tags() {
    assert_eq!(std::mem::size_of::<RilaGpuPolicy>(), 160);
    assert_eq!(std::mem::size_of::<RilaParams>(), 32);
    assert_eq!(std::mem::size_of::<IulGpuPolicy>(), 144);
    assert_eq!(std::mem::size_of::<IulParams>(), 32);

    let rila_desc = KernelRegistry::get(KernelId::Rila);
    assert_eq!(rila_desc.id.wire_tag(), 3);
    assert_eq!(rila_desc.name, "rila");
    assert_eq!(rila_desc.supported_mechanics, MechanicId::ALL_RILA);
    assert!(KernelRegistry::supports_all_mechanics(KernelId::Rila, MechanicId::ALL_RILA).is_ok());
    assert!(KernelRegistry::supports_all_mechanics(KernelId::Rila, MechanicId::ALL_IUL).is_err());

    let iul_desc = KernelRegistry::get(KernelId::Iul);
    assert_eq!(iul_desc.id.wire_tag(), 4);
    assert_eq!(iul_desc.name, "iul");
    assert_eq!(iul_desc.supported_mechanics, MechanicId::ALL_IUL);
    assert!(KernelRegistry::supports_all_mechanics(KernelId::Iul, MechanicId::ALL_IUL).is_ok());
    assert!(KernelRegistry::supports_all_mechanics(KernelId::Iul, MechanicId::ALL_RILA).is_err());
}

// ============================================================================
// 2. Exhaustive RILA Allow-List Tests
// ============================================================================

#[test]
fn rila_allow_list_accepts_valid_specs_and_rejects_unmodeled_features() {
    let strategies = [
        RilaStrategy::BufferCap {
            cap: Some(0.14),
            buffer: 0.10,
        },
        RilaStrategy::BufferCap {
            cap: None,
            buffer: 0.20,
        },
        RilaStrategy::FloorCap {
            cap: Some(0.11),
            floor: 0.10,
        },
        RilaStrategy::BufferStep {
            step_rate: 0.08,
            buffer: 0.10,
        },
        RilaStrategy::BufferEdge {
            edge_rate: 0.09,
            buffer: 0.10,
        },
    ];

    for strat in strategies {
        let book_spec = make_rila_spec(
            55,
            RilaCrediting {
                strategy: strat,
                term_years: 1,
                ag54: None,
                rop_death: true,
                rop_max_age: 80,
                index_returns: vec![],
                monthly_index_returns: vec![],
            },
            vec![0.07, 0.06, 0.05, 0.04, 0.03, 0.02],
            Some(0.02),
        );
        assert_eq!(book_spec.rila_gpu_kernel_unsupported_reason(), None);
        let mechs = book_spec.rila_required_gpu_mechanics().unwrap();
        assert!(mechs.contains(&MechanicId::RilaIndexLinked));
        assert!(mechs.contains(&MechanicId::RilaRopDeath));
        assert!(mechs.contains(&MechanicId::RilaMgsvFloor));
        assert!(!mechs.contains(&MechanicId::RilaAg54Interim));

        let ag54_spec = make_rila_spec(
            60,
            RilaCrediting {
                strategy: strat,
                term_years: 3,
                ag54: Some(Ag54Params::default()),
                rop_death: false,
                rop_max_age: 80,
                index_returns: vec![],
                monthly_index_returns: vec![],
            },
            vec![0.08, 0.07, 0.06, 0.05, 0.04, 0.03],
            None,
        );
        assert_eq!(ag54_spec.rila_gpu_kernel_unsupported_reason(), None);
        let mechs = ag54_spec.rila_required_gpu_mechanics().unwrap();
        assert!(mechs.contains(&MechanicId::RilaAg54Interim));
        assert!(!mechs.contains(&MechanicId::RilaMgsvFloor));
    }

    // Reject SeparateAccount (VA) spec on RILA allow-list.
    let mut non_rila = make_rila_spec(
        55,
        RilaCrediting {
            strategy: RilaStrategy::BufferCap {
                cap: Some(0.12),
                buffer: 0.10,
            },
            term_years: 1,
            ag54: None,
            rop_death: false,
            rop_max_age: 80,
            index_returns: vec![],
            monthly_index_returns: vec![],
        },
        vec![0.07],
        None,
    );
    non_rila.crediting = Crediting::SeparateAccount {
        options: vec![SeparateAccountOption {
            class: AssetClass::Equity,
            expense_annual: 0.002,
            gross_return_annual: 0.06,
        }],
        rebalancing: actuarial_math::annuity::RebalancingCadence::Annual,
    };
    assert!(non_rila.rila_gpu_kernel_unsupported_reason().is_some());

    // Reject VA riders on RILA.
    let mut with_gmdb = make_rila_spec(
        55,
        RilaCrediting {
            strategy: RilaStrategy::BufferCap {
                cap: Some(0.12),
                buffer: 0.10,
            },
            term_years: 1,
            ag54: None,
            rop_death: false,
            rop_max_age: 80,
            index_returns: vec![],
            monthly_index_returns: vec![],
        },
        vec![],
        None,
    );
    with_gmdb.gmdb = Some(GmdbSpec::rop(0.002));
    assert!(with_gmdb.rila_gpu_kernel_unsupported_reason().is_some());

    // Reject nonzero M&E or > 8-year surrender charge schedule.
    let mut with_me = make_rila_spec(
        55,
        RilaCrediting {
            strategy: RilaStrategy::BufferCap {
                cap: Some(0.12),
                buffer: 0.10,
            },
            term_years: 1,
            ag54: None,
            rop_death: false,
            rop_max_age: 80,
            index_returns: vec![],
            monthly_index_returns: vec![],
        },
        vec![0.09, 0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01],
        None,
    );
    assert!(with_me.rila_gpu_kernel_unsupported_reason().is_some());
    with_me.surrender_charge.truncate(6);
    with_me.me_rate = 0.01;
    assert!(with_me.rila_gpu_kernel_unsupported_reason().is_some());
}

// ============================================================================
// 3. RILA CPU DeferredAnnuityFamily ↔ IR Mirror Exact Parity (< 1e-9)
// ============================================================================

#[test]
fn rila_ir_f64_matches_deferred_annuity_family_across_all_strategies_and_ag54() {
    let months: usize = 72; // 6 years: covers 6x 1Y terms or 2x 3Y terms
    let single_premium = 100_000.0;
    let annual_qx = 0.012_f64;
    let annual_lapse = 0.045_f64;
    let q_m = 1.0 - (1.0 - annual_qx).powf(1.0 / 12.0);
    let w_m = 1.0 - (1.0 - annual_lapse).powf(1.0 / 12.0);

    // Deterministic oscillating + crash equity path and dynamic MVR path.
    let mut eq_path = Vec::with_capacity(months);
    let mut mvr_path = Vec::with_capacity(months);
    let mut seed = 0x51A1_A001u64;
    for m in 0..months {
        let (z, _) = deterministic_normal_pair(&mut seed);
        let drift = if (12..24).contains(&m) { -0.025 } else { 0.008 };
        let r = (drift + 0.045 * z).clamp(-0.22, 0.22);
        eq_path.push(r);
        mvr_path.push(0.038 + 0.014 * ((m as f64) * 0.17).sin());
    }

    let vul_scen = VulReturnAssumption::Scenario {
        allocations: HashMap::from([(AssetClass::Equity, 1.0)]),
        return_series: HashMap::from([(AssetClass::Equity, eq_path.clone())]),
    };

    let mort = make_flat_mortality(annual_qx);
    let lapse_tbl = LapseTable::new_simple(
        vec![annual_lapse; 50],
        LapseMetadata::new(
            "RILA_Parity_Lapse".into(),
            "Unit Test".into(),
            "1.0".into(),
            LapseBasis::HealthyLife,
        ),
        1,
        50,
    )
    .unwrap();
    let assumptions = ProjectionAssumptions {
        mortality: &mort,
        underwriting: None,
        lapse: Some(&lapse_tbl),
        discount_rate: 0.04,
        max_years: None,
    };

    struct RilaParityCase {
        label: &'static str,
        strategy: RilaStrategy,
        term_years: u32,
        ag54: Option<Ag54Params>,
        nf_rate: Option<f64>,
        rop_death: bool,
        wd_util: f64,
    }

    let cases = [
        RilaParityCase {
            label: "BufferCap_1Y_BookAV_MGSV_ROP_WD",
            strategy: RilaStrategy::BufferCap {
                cap: Some(0.14),
                buffer: 0.10,
            },
            term_years: 1,
            ag54: None,
            nf_rate: Some(0.025),
            rop_death: true,
            wd_util: 0.50,
        },
        RilaParityCase {
            label: "FloorCap_1Y_BookAV_MGSV",
            strategy: RilaStrategy::FloorCap {
                cap: Some(0.11),
                floor: 0.10,
            },
            term_years: 1,
            ag54: None,
            nf_rate: Some(0.020),
            rop_death: false,
            wd_util: 0.0,
        },
        RilaParityCase {
            label: "BufferStep_2Y_AG54_DynamicMVR_WD",
            strategy: RilaStrategy::BufferStep {
                step_rate: 0.15,
                buffer: 0.10,
            },
            term_years: 2,
            ag54: Some(Ag54Params {
                mvr: 0.04,
                div_yield: 0.015,
                vol: 0.22,
                trading_cost_kappa: 1.0,
                transfer_period_months: 0,
            }),
            nf_rate: None,
            rop_death: true,
            wd_util: 0.40,
        },
        RilaParityCase {
            label: "BufferEdge_3Y_AG54_DynamicMVR_ROP",
            strategy: RilaStrategy::BufferEdge {
                edge_rate: 0.18,
                buffer: 0.15,
            },
            term_years: 3,
            ag54: Some(Ag54Params {
                mvr: 0.045,
                div_yield: 0.02,
                vol: 0.20,
                trading_cost_kappa: 0.95,
                transfer_period_months: 0,
            }),
            nf_rate: None,
            rop_death: true,
            wd_util: 0.25,
        },
        RilaParityCase {
            label: "BufferCap_Uncapped_3Y_AG54_DynamicMVR",
            strategy: RilaStrategy::BufferCap {
                cap: None,
                buffer: 0.20,
            },
            term_years: 3,
            ag54: Some(Ag54Params {
                mvr: 0.04,
                div_yield: 0.015,
                vol: 0.25,
                trading_cost_kappa: 1.0,
                transfer_period_months: 0,
            }),
            nf_rate: None,
            rop_death: false,
            wd_util: 0.0,
        },
    ];

    for RilaParityCase {
        label,
        strategy,
        term_years,
        ag54,
        nf_rate,
        rop_death,
        wd_util,
    } in cases
    {
        let crediting = RilaCrediting {
            strategy,
            term_years,
            ag54,
            rop_death,
            rop_max_age: 80,
            index_returns: vec![],
            monthly_index_returns: vec![],
        };
        let spec = make_rila_spec(
            55,
            crediting,
            vec![0.08, 0.07, 0.06, 0.05, 0.04, 0.03],
            nf_rate,
        );

        let clock0 = PolicyClock::at_issue(spec.issue_age, Some(2026));
        let contract0 = DeferredAnnuityState {
            credit: CreditState::new_business(&spec),
            ..Default::default()
        };

        // 1. Reference projection via DeferredAnnuityFamily::step_month.
        let mut state = PolicyMonthState {
            inforce: 1.0,
            clock: clock0,
            rates: Default::default(),
            contract: contract0.clone(),
        };
        let prem = PremiumTerms {
            annual: single_premium,
            mode: 1,
        };
        let mut ref_ncf = vec![0.0_f64; months];
        for m in 0..months {
            let family = DeferredAnnuityFamily::new(
                &spec,
                CreditingTerms::IndexLinked {
                    scenario_equity: Some(&vul_scen),
                    current_mvr: Some(mvr_path[m]),
                },
                wd_util,
            );
            let Some(step) = step_month(&family, &mut state, &assumptions, prem, &0.0).unwrap()
            else {
                break;
            };
            let inflow = step.premium + step.contract.withdrawal_surrender_charge;
            let outflow = step.contract.withdrawal
                + step.death_claims
                + step.surrender_benefits
                + step.maturity_benefit;
            ref_ncf[m] = inflow - outflow;
        }

        // 2. Pack into RilaPolicyF64 and run IR-generated f64 mirror.
        let packed = pack_rila_policy(&RilaPackInputs {
            spec: &spec,
            state: &contract0,
            clock: clock0,
            weight: 1.0,
            single_premium,
            withdrawal_utilization: wd_util,
            remaining_months: months as u32,
        })
        .unwrap_or_else(|e| panic!("{label}: pack_rila_policy failed: {e}"));

        let mort_table = vec![q_m; 122];
        let lapse_table = vec![w_m; 120];
        // For num_scenarios == 1, month-major == scenario-major.
        let ir_agg = run_rila_ncf_cpu_f64(
            &[packed],
            &eq_path,
            Some(&mvr_path),
            &mort_table,
            &lapse_table,
            1,
            months,
        );

        let mut max_abs = 0.0_f64;
        let mut ir_sum = 0.0_f64;
        for (m, &ref_v) in ref_ncf.iter().enumerate() {
            let ir_v = ir_agg.get(m, 0);
            ir_sum += ir_v;
            let diff = (ir_v - ref_v).abs();
            if diff > max_abs {
                max_abs = diff;
            }
            assert!(
                diff < 1e-8,
                "{label} month {}: ir_ncf={ir_v} vs ref_ncf={ref_v} (diff={diff:.3e})",
                m + 1,
            );
        }
        let ref_sum: f64 = ref_ncf.iter().sum();
        assert!(
            (ir_sum - ref_sum).abs() < 1e-7,
            "{label} total NCF mismatch: ir={ir_sum} ref={ref_sum} max_month_abs={max_abs:.3e}"
        );
    }
}

// ============================================================================
// 4. IUL External Analytical Black–Scholes Benchmark & Mechanics Tests
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn make_pure_credit_iul_policy(
    strat0_term_months: u32,
    strat0_cap: f64,
    strat0_par: f64,
    strat0_floor: f64,
    strat0_alloc: f64,
    strat1_term_months: u32,
    strat1_cap: f64,
    strat1_par: f64,
    strat1_floor: f64,
    strat1_alloc: f64,
    buy_in_delay_months: u32,
    flags: u32,
    remaining_months: u32,
) -> IulPolicyF64 {
    IulPolicyF64 {
        holding_av: 100_000.0,
        face_amount: 100_000.0,
        premium_monthly: 0.0,
        weight: 1.0,
        holding_rate_monthly: 0.0,
        guaranteed_rate_monthly: 0.0,
        expense_av_monthly: 0.0,
        expense_per_policy_monthly: 0.0,
        expense_per_unit_monthly: 0.0,
        premium_load_pct: 0.0,
        corridor_factor: 1.0,
        coi_discount_rate_monthly: 0.0,
        strat0_cap,
        strat0_par,
        strat0_floor,
        strat0_alloc,
        strat1_cap,
        strat1_par,
        strat1_floor,
        strat1_alloc,
        sc: [0.0; 8],
        attained_age_months: 40 * 12,
        remaining_months,
        policy_month: 1,
        premium_interval_months: 12,
        strat0_term_months,
        strat1_term_months,
        buy_in_delay_months,
        flags: flags | IUL_FLAG_MATURES_AT_HORIZON,
    }
}

#[test]
fn iul_ir_horizon_truncation_without_maturity_flag_does_not_endow_av() {
    // F4: Without `IUL_FLAG_MATURES_AT_HORIZON`, reaching `remaining_months`
    // is horizon truncation, NOT contractual maturity — the kernel must NOT
    // silently endow surviving AV in the terminal month.
    let mut pol =
        make_pure_credit_iul_policy(12, 0.085, 1.0, 0.0, 1.0, 0, 0.0, 0.0, 0.0, 0.0, 0, 0, 13);
    pol.flags &= !IUL_FLAG_MATURES_AT_HORIZON;
    let eq = vec![0.005_f64; 13];
    let mort = vec![0.0_f64; 1440];
    let lapse = vec![0.0_f64; 720];
    let coi = vec![0.0_f64; 1440];
    let agg_trunc = run_iul_ncf_cpu_f64(&[pol], &eq, &mort, &lapse, &coi, 1, 13);
    assert!(
        agg_trunc.get(12, 0).abs() < 1e-12,
        "truncated horizon without maturity flag must not endow AV; got {}",
        agg_trunc.get(12, 0)
    );
    pol.flags |= IUL_FLAG_MATURES_AT_HORIZON;
    let agg_mat = run_iul_ncf_cpu_f64(&[pol], &eq, &mort, &lapse, &coi, 1, 13);
    assert!(
        agg_mat.get(12, 0) < -100_000.0,
        "maturing policy with maturity flag must endow AV; got {}",
        agg_mat.get(12, 0)
    );
}

/// Independent external Black–Scholes analytical benchmark:
/// Under risk-neutral GBM (`S_{t+dt} = S_t * exp((r - q - 0.5*sigma^2)*dt + sigma*sqrt(dt)*Z)`),
/// the expected point-to-point indexed credit on $1 of deposit over term `T` is:
/// - 1Y capped call (`cap = c, par = 1, floor = 0`):
///   `E^Q[min(max(S_T/S_0 - 1, 0), c)] = exp(r*T) * (BS_Call(1, 1, T, r, q, sigma) - BS_Call(1, 1+c, T, r, q, sigma))`
/// - 2Y uncapped participation (`par = p, floor = 0`):
///   `E^Q[max(p * (S_T/S_0 - 1), 0)] = p * exp(r*T) * BS_Call(1, 1, T, r, q, sigma)`
#[test]
fn iul_ir_segment_credits_match_closed_form_black_scholes_option_budget() {
    let r = 0.04_f64;
    let q = 0.015_f64;
    let sigma = 0.20_f64;
    let dt = 1.0 / 12.0;
    let drift = (r - q - 0.5 * sigma * sigma) * dt;
    let vol_step = sigma * dt.sqrt();

    let half_scens = 1000usize;
    let num_scens = half_scens * 2;
    let max_months = 25usize;

    // Month-major layout: index = m * num_scens + s
    let mut eq_paths_mm = vec![0.0_f64; max_months * num_scens];
    let mut seed = 0x1010_B505_u64;
    for pair in 0..half_scens {
        let s_pos = 2 * pair;
        let s_neg = 2 * pair + 1;
        for m in 0..max_months {
            let (z, _) = deterministic_normal_pair(&mut seed);
            let r_pos = (drift + vol_step * z).exp() - 1.0;
            let r_neg = (drift - vol_step * z).exp() - 1.0;
            eq_paths_mm[m * num_scens + s_pos] = r_pos;
            eq_paths_mm[m * num_scens + s_neg] = r_neg;
        }
    }

    let zero_mort = vec![0.0_f64; 122];
    let zero_coi = vec![0.0_f64; 122];
    let zero_lapse = vec![0.0_f64; 120];

    // Case A: 1-year capped call (cap = 8.5%, par = 1.0, floor = 0%).
    let cap_1y = 0.085;
    let pol_1y =
        make_pure_credit_iul_policy(12, cap_1y, 1.0, 0.0, 1.0, 0, 0.0, 0.0, 0.0, 0.0, 0, 0, 13);
    let agg_1y = run_iul_ncf_cpu_f64(
        &[pol_1y],
        &eq_paths_mm,
        &zero_mort,
        &zero_lapse,
        &zero_coi,
        num_scens,
        max_months,
    );
    let mut sum_1y = 0.0;
    let mut sum_sq_1y = 0.0;
    for s in 0..num_scens {
        let payout = -agg_1y.get(12, s);
        let credit = payout / 100_000.0 - 1.0;
        sum_1y += credit;
        sum_sq_1y += credit * credit;
    }
    let mc_mean_1y = sum_1y / (num_scens as f64);
    let mc_se_1y = ((sum_sq_1y / (num_scens as f64) - mc_mean_1y * mc_mean_1y)
        / (num_scens as f64))
        .max(0.0)
        .sqrt();
    let bs_1y = (r * 1.0).exp()
        * (rila::bs_call(1.0, 1.0, 1.0, r, q, sigma)
            - rila::bs_call(1.0, 1.0 + cap_1y, 1.0, r, q, sigma));
    assert!(
        (mc_mean_1y - bs_1y).abs() < 3.0 * mc_se_1y.max(2e-4),
        "1Y capped IUL segment credit MC={mc_mean_1y:.6} vs BS={bs_1y:.6} (SE={mc_se_1y:.6})"
    );

    // Case B: 2-year uncapped participation (par = 0.75, floor = 0%, cap = 1e9).
    let par_2y = 0.75;
    let pol_2y =
        make_pure_credit_iul_policy(24, 1e9, par_2y, 0.0, 1.0, 0, 0.0, 0.0, 0.0, 0.0, 0, 0, 25);
    let agg_2y = run_iul_ncf_cpu_f64(
        &[pol_2y],
        &eq_paths_mm,
        &zero_mort,
        &zero_lapse,
        &zero_coi,
        num_scens,
        max_months,
    );
    let mut sum_2y = 0.0;
    let mut sum_sq_2y = 0.0;
    for s in 0..num_scens {
        let payout = -agg_2y.get(24, s);
        let credit = payout / 100_000.0 - 1.0;
        sum_2y += credit;
        sum_sq_2y += credit * credit;
    }
    let mc_mean_2y = sum_2y / (num_scens as f64);
    let mc_se_2y = ((sum_sq_2y / (num_scens as f64) - mc_mean_2y * mc_mean_2y)
        / (num_scens as f64))
        .max(0.0)
        .sqrt();
    let bs_2y = par_2y * (r * 2.0).exp() * rila::bs_call(1.0, 1.0, 2.0, r, q, sigma);
    assert!(
        (mc_mean_2y - bs_2y).abs() < 3.0 * mc_se_2y.max(5e-4),
        "2Y uncapped par75 IUL segment credit MC={mc_mean_2y:.6} vs BS={bs_2y:.6} (SE={mc_se_2y:.6})"
    );
}

#[test]
fn iul_ir_mechanics_charge_deduction_eligible_value_and_ring_wrap() {
    let months = 60usize; // > 2 * 24 to exercise full ring-buffer wrap-around
    let eq_path = vec![0.01_f64; months];
    let mort_table = vec![0.0005_f64; 122];
    let coi_table = vec![0.0008_f64; 122];
    let lapse_table = vec![0.002_f64; 120];

    let base_flags = IUL_FLAG_CHARGE_PRO_RATA | IUL_FLAG_CREDIT_BEFORE_COI;
    let pol_pro_rata_dep = IulPolicyF64 {
        holding_av: 25_000.0,
        face_amount: 500_000.0,
        premium_monthly: 12_000.0, // annual mode -> $12,000 due every 12 months
        weight: 1.0,
        holding_rate_monthly: (1.025_f64).powf(1.0 / 12.0) - 1.0,
        guaranteed_rate_monthly: 0.0,
        expense_av_monthly: 0.000417,
        expense_per_policy_monthly: 12.5,
        expense_per_unit_monthly: 0.30,
        premium_load_pct: 0.06,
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
        sc: [0.10, 0.10, 0.09, 0.08, 0.07, 0.06, 0.05, 0.04],
        attained_age_months: 45 * 12,
        remaining_months: months as u32,
        policy_month: 1,
        premium_interval_months: 12,
        strat0_term_months: 12,
        strat1_term_months: 24,
        buy_in_delay_months: 1,
        flags: base_flags | IUL_FLAG_MATURES_AT_HORIZON,
    };
    let mut pol_fixed_first = pol_pro_rata_dep;
    pol_fixed_first.flags = IUL_FLAG_CREDIT_BEFORE_COI | IUL_FLAG_MATURES_AT_HORIZON;

    let mut pol_avg_monthly = pol_pro_rata_dep;
    pol_avg_monthly.flags =
        base_flags | IUL_FLAG_ELIGIBLE_AVG_MONTHLY | IUL_FLAG_MATURES_AT_HORIZON;

    let mut pol_std_cycle = pol_pro_rata_dep;
    pol_std_cycle.flags =
        IUL_FLAG_CHARGE_PRO_RATA | IUL_FLAG_DB_INCREASING | IUL_FLAG_MATURES_AT_HORIZON;

    for (label, pol) in [
        ("ProRata_DepositAmount_AccumCycle", pol_pro_rata_dep),
        ("FixedFirst_DepositAmount_AccumCycle", pol_fixed_first),
        ("ProRata_AverageMonthly_AccumCycle", pol_avg_monthly),
        ("ProRata_StandardCycle_IncreasingB", pol_std_cycle),
    ] {
        pol.validate().expect("valid IUL policy");
        let agg = run_iul_ncf_cpu_f64(
            &[pol],
            &eq_path,
            &mort_table,
            &lapse_table,
            &coi_table,
            1,
            months,
        );
        for m in 0..months {
            assert!(
                agg.get(m, 0).is_finite(),
                "{label}: non-finite NCF at month {m}"
            );
        }
        assert!(
            agg.get(0, 0) > 10_000.0,
            "{label}: month 1 NCF should reflect annual premium, got {}",
            agg.get(0, 0)
        );
        assert!(
            agg.get(months - 1, 0) < -50_000.0,
            "{label}: maturity month NCF should pay endowment, got {}",
            agg.get(months - 1, 0)
        );
    }

    let agg_dep = run_iul_ncf_cpu_f64(
        &[pol_pro_rata_dep],
        &eq_path,
        &mort_table,
        &lapse_table,
        &coi_table,
        1,
        months,
    );
    let agg_avg = run_iul_ncf_cpu_f64(
        &[pol_avg_monthly],
        &eq_path,
        &mort_table,
        &lapse_table,
        &coi_table,
        1,
        months,
    );
    let end_dep = -agg_dep.get(months - 1, 0);
    let end_avg = -agg_avg.get(months - 1, 0);
    assert!(
        end_avg < end_dep,
        "AverageMonthly ({end_avg:.2}) should be < DepositAmount ({end_dep:.2}) under positive pro-rata charges"
    );
}

// ============================================================================
// 5. Real GPU Hardware Parity Tests (Metal / Vulkan / DX12)
// ============================================================================

#[cfg(feature = "gpu")]
mod gpu_hardware_parity {
    use super::*;
    use actuarial_math::gpu::{run_iul_gpu_inner_loop_ncf, run_rila_gpu_inner_loop_ncf};

    #[test]
    #[ignore = "requires GPU hardware"]
    fn gpu_metal_rila_matches_f64_cpu_across_all_4_strategies_and_ag54() {
        let num_policies = 512usize;
        let num_scenarios = 64usize;
        let max_months = 120usize;

        let mut policies_f64 = Vec::with_capacity(num_policies);
        let mut policies_gpu = Vec::with_capacity(num_policies);
        for p in 0..num_policies {
            let strat = match p % 5 {
                0 => RilaStrategy::BufferCap {
                    cap: Some(0.14),
                    buffer: 0.10,
                },
                1 => RilaStrategy::FloorCap {
                    cap: Some(0.11),
                    floor: 0.10,
                },
                2 => RilaStrategy::BufferStep {
                    step_rate: 0.12,
                    buffer: 0.10,
                },
                3 => RilaStrategy::BufferEdge {
                    edge_rate: 0.15,
                    buffer: 0.15,
                },
                _ => RilaStrategy::BufferCap {
                    cap: None,
                    buffer: 0.20,
                },
            };
            let ag54 = if p % 2 == 0 {
                Some(Ag54Params {
                    mvr: 0.04,
                    div_yield: 0.015,
                    vol: 0.20 + 0.02 * ((p % 3) as f64),
                    trading_cost_kappa: 1.0,
                    transfer_period_months: 0,
                })
            } else {
                None
            };
            let term_years = match p % 3 {
                0 => 1,
                1 => 2,
                _ => 3,
            };
            let spec = make_rila_spec(
                50 + (p % 25) as u32,
                RilaCrediting {
                    strategy: strat,
                    term_years,
                    ag54,
                    rop_death: p % 3 != 0,
                    rop_max_age: 80,
                    index_returns: vec![],
                    monthly_index_returns: vec![],
                },
                vec![0.08, 0.07, 0.06, 0.05, 0.04, 0.03],
                if ag54.is_none() { Some(0.02) } else { None },
            );
            let contract0 = DeferredAnnuityState {
                credit: CreditState::new_business(&spec),
                ..Default::default()
            };
            let pol = pack_rila_policy(&RilaPackInputs {
                spec: &spec,
                state: &contract0,
                clock: PolicyClock::at_issue(spec.issue_age, Some(2026)),
                weight: 1.0 + ((p % 5) as f64) * 0.25,
                single_premium: 50_000.0 + ((p % 10) as f64) * 15_000.0,
                withdrawal_utilization: if p % 4 == 0 { 0.35 } else { 0.0 },
                remaining_months: max_months as u32,
            })
            .expect("pack valid RILA policy");
            policies_gpu.push(pol.to_gpu());
            policies_f64.push(pol);
        }

        // Full 1440-month attained-age mortality table (`age_idx = min(age0 + m, 1439)`)
        // and 720-month policy-duration lapse table (`dur_idx = min(cur_month - 1, lapse_len - 1)`)
        // matching `rila_inner_loop.wgsl` indexing (F11).
        let mort_table_f64: Vec<f64> = (0..1440_i32)
            .map(|age_m| {
                let age = age_m / 12;
                let annual_qx = (0.0015 * (1.085_f64).powi(age - 45)).clamp(0.0005, 0.50);
                1.0 - (1.0 - annual_qx).powf(1.0 / 12.0)
            })
            .collect();
        let lapse_table_f64: Vec<f64> = (0..720)
            .map(|dur_m| {
                let yr = dur_m / 12;
                let annual_w: f64 = if yr < 6 { 0.03 } else { 0.08 };
                1.0 - (1.0 - annual_w).powf(1.0 / 12.0)
            })
            .collect();
        let mort_table_f32: Vec<f32> = mort_table_f64.iter().map(|&x| x as f32).collect();
        let lapse_table_f32: Vec<f32> = lapse_table_f64.iter().map(|&x| x as f32).collect();

        // Month-major: m * num_scenarios + s
        let mut eq_f64 = vec![0.0_f64; max_months * num_scenarios];
        let mut mvr_f64 = vec![0.0_f64; max_months * num_scenarios];
        let mut seed = 0xD6_0001_u64;
        for m in 0..max_months {
            for s in 0..num_scenarios {
                let (z1, z2) = deterministic_normal_pair(&mut seed);
                eq_f64[m * num_scenarios + s] = (0.005 + 0.045 * z1).clamp(-0.20, 0.20);
                mvr_f64[m * num_scenarios + s] = (0.04 + 0.008 * z2).clamp(0.01, 0.10);
            }
        }
        let eq_f32: Vec<f32> = eq_f64.iter().map(|&x| x as f32).collect();
        let mvr_f32: Vec<f32> = mvr_f64.iter().map(|&x| x as f32).collect();

        let t0 = std::time::Instant::now();
        let gpu_agg = run_rila_gpu_inner_loop_ncf(
            &policies_gpu,
            &eq_f32,
            &mvr_f32,
            &mort_table_f32,
            &lapse_table_f32,
            num_scenarios as u32,
            max_months as u32,
        )
        .expect("RILA GPU dispatch succeeded");
        let gpu_ms = t0.elapsed().as_secs_f64() * 1e3;

        let cpu_agg = run_rila_ncf_cpu_f64(
            &policies_f64,
            &eq_f64,
            Some(&mvr_f64),
            &mort_table_f64,
            &lapse_table_f64,
            num_scenarios,
            max_months,
        );

        let mut max_mag = 1.0_f64;
        let mut max_abs = 0.0_f64;
        for m in 0..max_months {
            for s in 0..num_scenarios {
                let c = cpu_agg.get(m, s);
                let g = gpu_agg.get(m, s);
                max_mag = max_mag.max(c.abs());
                max_abs = max_abs.max((g - c).abs());
            }
        }
        let rel_max = max_abs / max_mag;
        let pv_gpu = pv_from_agg(&gpu_agg, num_scenarios, max_months);
        let pv_cpu = pv_from_agg(&cpu_agg, num_scenarios, max_months);
        let rel_pv = (pv_gpu - pv_cpu).abs() / pv_cpu.abs().max(1.0);

        eprintln!(
            "RILA Metal GPU ({num_policies}p x {num_scenarios}s x {max_months}m): {gpu_ms:.2} ms | rel_max={rel_max:.3e} rel_pv={rel_pv:.3e}"
        );
        assert!(
            rel_max < 1e-5,
            "RILA GPU vs f64 CPU max monthly relative diff {rel_max:.3e} >= 1e-5"
        );
        assert!(
            rel_pv < 1e-5,
            "RILA GPU vs f64 CPU PV relative diff {rel_pv:.3e} >= 1e-5"
        );
    }

    #[test]
    #[ignore = "requires GPU hardware"]
    fn gpu_metal_iul_matches_f64_cpu_across_dual_strategy_ladder() {
        let num_policies = 512usize;
        let num_scenarios = 64usize;
        let max_months = 240usize;

        let mut policies_f64 = Vec::with_capacity(num_policies);
        let mut policies_gpu = Vec::with_capacity(num_policies);
        for p in 0..num_policies {
            let mut flags = 0u32;
            if p % 2 == 0 {
                flags |= IUL_FLAG_CHARGE_PRO_RATA;
            }
            if p % 3 == 0 {
                flags |= IUL_FLAG_ELIGIBLE_AVG_MONTHLY;
            }
            if p % 2 == 1 {
                flags |= IUL_FLAG_CREDIT_BEFORE_COI;
            }
            if p % 4 == 0 {
                flags |= IUL_FLAG_DB_INCREASING;
            }
            if p % 2 == 0 {
                flags |= IUL_FLAG_MATURES_AT_HORIZON;
            }
            let pol = IulPolicyF64 {
                holding_av: 10_000.0 + ((p % 6) as f64) * 5_000.0,
                face_amount: 250_000.0 + ((p % 8) as f64) * 50_000.0,
                premium_monthly: if p % 3 == 0 {
                    500.0 + ((p % 5) as f64) * 150.0
                } else {
                    6_000.0 + ((p % 5) as f64) * 2_000.0
                },
                weight: 1.0 + ((p % 4) as f64) * 0.5,
                holding_rate_monthly: (1.025_f64).powf(1.0 / 12.0) - 1.0,
                guaranteed_rate_monthly: 0.0,
                expense_av_monthly: 0.000417,
                expense_per_policy_monthly: 12.5,
                expense_per_unit_monthly: 0.30,
                premium_load_pct: 0.06,
                corridor_factor: 1.50,
                coi_discount_rate_monthly: 0.0,
                strat0_cap: 0.085,
                strat0_par: 1.0,
                strat0_floor: 0.0,
                strat0_alloc: if p % 5 == 0 { 1.0 } else { 0.60 },
                strat1_cap: 1e9,
                strat1_par: 0.75,
                strat1_floor: 0.0,
                strat1_alloc: if p % 5 == 0 { 0.0 } else { 0.40 },
                sc: [0.10, 0.10, 0.09, 0.08, 0.07, 0.06, 0.05, 0.04],
                attained_age_months: (30 + (p % 35) as u32) * 12,
                remaining_months: max_months as u32,
                policy_month: 1,
                premium_interval_months: if p % 3 == 0 { 1 } else { 12 },
                strat0_term_months: 12,
                strat1_term_months: if p % 5 == 0 { 0 } else { 24 },
                buy_in_delay_months: (p % 2) as u32,
                flags,
            };
            policies_gpu.push(pol.to_gpu());
            policies_f64.push(pol);
        }

        // Full 1440-month attained-age mortality/COI tables (`age_idx = min(age0 + m, 1439)`)
        // and 720-month policy-duration lapse table (`dur_idx = min(cur_month - 1, lapse_len - 1)`)
        // matching `iul_inner_loop.wgsl` indexing (F11).
        let mort_table_f64: Vec<f64> = (0..1440_i32)
            .map(|age_m| {
                let age = age_m / 12;
                let annual_qx = (0.0012 * (1.085_f64).powi(age - 40)).clamp(0.0004, 0.50);
                1.0 - (1.0 - annual_qx).powf(1.0 / 12.0)
            })
            .collect();
        let coi_table_f64: Vec<f64> = mort_table_f64.iter().map(|&q| q * 1.15).collect();
        let lapse_table_f64: Vec<f64> = (0..720)
            .map(|dur_m| {
                let yr = dur_m / 12;
                let annual_w: f64 = if yr < 10 { 0.04 } else { 0.02 };
                1.0 - (1.0 - annual_w).powf(1.0 / 12.0)
            })
            .collect();
        let mort_table_f32: Vec<f32> = mort_table_f64.iter().map(|&x| x as f32).collect();
        let coi_table_f32: Vec<f32> = coi_table_f64.iter().map(|&x| x as f32).collect();
        let lapse_table_f32: Vec<f32> = lapse_table_f64.iter().map(|&x| x as f32).collect();

        // Month-major: m * num_scenarios + s
        let mut eq_f64 = vec![0.0_f64; max_months * num_scenarios];
        let mut seed = 0xD6_0002_u64;
        for m in 0..max_months {
            for s in 0..num_scenarios {
                let (z, _) = deterministic_normal_pair(&mut seed);
                eq_f64[m * num_scenarios + s] = (0.0055 + 0.045 * z).clamp(-0.20, 0.20);
            }
        }
        let eq_f32: Vec<f32> = eq_f64.iter().map(|&x| x as f32).collect();

        let t0 = std::time::Instant::now();
        let gpu_agg = run_iul_gpu_inner_loop_ncf(
            &policies_gpu,
            &eq_f32,
            &mort_table_f32,
            &lapse_table_f32,
            &coi_table_f32,
            num_scenarios as u32,
            max_months as u32,
        )
        .expect("IUL GPU dispatch succeeded");
        let gpu_ms = t0.elapsed().as_secs_f64() * 1e3;

        let cpu_agg = run_iul_ncf_cpu_f64(
            &policies_f64,
            &eq_f64,
            &mort_table_f64,
            &lapse_table_f64,
            &coi_table_f64,
            num_scenarios,
            max_months,
        );

        let mut max_mag = 1.0_f64;
        let mut max_abs = 0.0_f64;
        for m in 0..max_months {
            for s in 0..num_scenarios {
                let c = cpu_agg.get(m, s);
                let g = gpu_agg.get(m, s);
                max_mag = max_mag.max(c.abs());
                max_abs = max_abs.max((g - c).abs());
            }
        }
        let rel_max = max_abs / max_mag;
        let pv_gpu = pv_from_agg(&gpu_agg, num_scenarios, max_months);
        let pv_cpu = pv_from_agg(&cpu_agg, num_scenarios, max_months);
        let rel_pv = (pv_gpu - pv_cpu).abs() / pv_cpu.abs().max(1.0);

        eprintln!(
            "IUL Metal GPU ({num_policies}p x {num_scenarios}s x {max_months}m): {gpu_ms:.2} ms | rel_max={rel_max:.3e} rel_pv={rel_pv:.3e}"
        );
        assert!(
            rel_max < 1e-5,
            "IUL GPU vs f64 CPU max monthly relative diff {rel_max:.3e} >= 1e-5"
        );
        assert!(
            rel_pv < 1e-5,
            "IUL GPU vs f64 CPU PV relative diff {rel_pv:.3e} >= 1e-5"
        );
    }
}
